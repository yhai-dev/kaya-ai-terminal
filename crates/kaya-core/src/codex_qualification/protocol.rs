//! 有界私有 stdio 协议的类型闭集。
//!
//! 所有 wire 形状逐字取自正式 schema
//! `tests/fixtures/codex-app-server/v0.169.0/schema/` 与
//! `tests/fixtures/codex-app-server/v0.169.0/protocol-map.json`（hash
//! `da44dfb381bcec4e7684c883d89785aacf6a5fba24bcc77657d494aa6aea1e58`）。
//! 不接收调用者任意 method 字符串：未映射方法不存在对应构造路径。
//! envelope 遵循正式 `JSONRPCMessage`：`RequestId` 为 string|int64，
//! request 为 `{id, method, params}`，response 为 `{id, result}`，
//! error 为 `{id, error:{code,message}}`，无 `jsonrpc` 成员。

use std::time::Duration;

use serde_json::{json, Value};

use super::launch::{FIXTURE_PROVIDER, SIDECAR_WIRE_MODEL};
use super::ProbeError;

/// 正式 schema 中允许的固定 function tool 闭集；后续 fixture 落定时在此钉死。
pub(crate) const FUNCTION_TOOLS: &[&str] = &["kaya_probe_function"];
/// 原生 shell 入口标记：`item/tool/call` 的 tool/namespace 命中即拒绝。
const SHELL_TOOL_MARKERS: &[&str] = &["shell", "exec", "exec_command", "run_shell"];
const SHELL_NAMESPACE: &str = "shell";
/// shell 方法前缀（含 `command/exec*` 与 `thread/shellCommand`）始终拒绝。
const SHELL_METHOD_PREFIXES: &[&str] = &["command/exec", "thread/shellCommand"];

pub(crate) const SERVER_TOOL_CALL_METHOD: &str = "item/tool/call";
pub(crate) const TURN_COMPLETED_METHOD: &str = "turn/completed";
/// P0 真实链路与 live 闭集 server notification（与冻结 `protocol-map.json`
/// 双向锁定）：9 条投影通知（7 条核心生命周期 + `error` +
/// `thread/tokenUsage/updated`）与 10 条零内容验形忽略通知
/// （`remoteControl/status/changed`、`warning`、`account/rateLimits/updated`、
/// `thread/readState/changed`、`thread/goal/cleared`、`deprecationNotice`、
/// `thread/settings/updated` 与 3 条 `item/reasoning/*`）均严格按冻结 schema
/// 验形；`configWarning`、`guardianWarning`、shell/MCP 与一切未知通知保持
/// fail-closed。
pub(crate) const THREAD_STARTED_METHOD: &str = "thread/started";
pub(crate) const TURN_STARTED_METHOD: &str = "turn/started";
pub(crate) const ITEM_STARTED_METHOD: &str = "item/started";
pub(crate) const ITEM_COMPLETED_METHOD: &str = "item/completed";
pub(crate) const AGENT_MESSAGE_DELTA_METHOD: &str = "item/agentMessage/delta";
/// `thread/status/changed`（正式 schema oneOf/2）：真实 artifact 在 turn
/// 活跃/回闲时确定性发出（每回合观察到两次）。严格校验后投影
/// thread 身份与状态 type。
pub(crate) const THREAD_STATUS_CHANGED_METHOD: &str = "thread/status/changed";
/// `warning`（正式 schema oneOf/66）：真实 artifact 对未收录模型元数据等
/// 环境事项发出的用户警告（如 `Model metadata for ... not found`）。
/// 严格校验形状后忽略，不生成事件、不记录 message 内容。`configWarning` /
/// `guardianWarning` 与未知通知仍保持拒绝。
pub(crate) const WARNING_METHOD: &str = "warning";
/// `account/rateLimits/updated`（正式 schema oneOf/50）：真实 artifact 在
/// 回合交互后确定性发出的费率限制簿记更新，probe 无消费价值 —— 严格
/// 校验形状（required `rateLimits` 对象）后忽略，不记录内容。
pub(crate) const ACCOUNT_RATE_LIMITS_UPDATED_METHOD: &str = "account/rateLimits/updated";
/// Task 5E：`thread/settings/updated`（正式 schema oneOf）。真实 artifact 在
/// 会话建立/设置同步后会发出；probe 不消费设置值，严格校验 required
/// 顶层/嵌套字段类型后忽略（不生成事件、不保留、不打印任何配置值）。
pub(crate) const THREAD_SETTINGS_UPDATED_METHOD: &str = "thread/settings/updated";
/// `ApprovalsReviewer` 闭集（正式 schema 枚举）。
const APPROVALS_REVIEWERS: &[&str] = &["user", "auto_review", "guardian_subagent"];
/// `ModeKind` 闭集（正式 schema 枚举）。
const COLLABORATION_MODES: &[&str] = &["plan", "default"];
/// `AskForApproval` 字符串形态闭集（object 形态另校验 granular）。
const ASK_FOR_APPROVAL_VALUES: &[&str] = &["untrusted", "on-request", "never"];
/// `MultiAgentMode` 字符串形态闭集（正式 schema 枚举）。
const MULTI_AGENT_MODES: &[&str] = &["explicitRequestOnly", "proactive"];
/// `SandboxPolicy.type` 闭集（正式 schema oneOf 全部分支）。
const SANDBOX_POLICY_TYPES: &[&str] = &[
    "dangerFullAccess",
    "readOnly",
    "externalSandbox",
    "workspaceWrite",
];
/// `Turn.status` 闭集（正式 schema 枚举）。
const TURN_STATUSES: &[&str] = &["completed", "interrupted", "failed", "inProgress"];
/// `Thread.status.type` 闭集（正式 schema ThreadStatus oneOf）。
const THREAD_STATUS_TYPES: &[&str] = &["notLoaded", "idle", "systemError", "active"];
/// `Thread.source` 字符串形态闭集（SessionSource；object 形态另校验）。
const SESSION_SOURCES: &[&str] = &["cli", "vscode", "exec", "appServer", "unknown"];
/// `ThreadItem.type` 闭集（正式 schema ThreadItem oneOf 全部分支的 type 枚举）。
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
/// 正式 map 唯一「严格校验后忽略」的 server notification（理由
/// `ignored_remote_control_status`）：Task 1 protocol-map 登记为 allowed，
/// 这里按正式 schema 校验形状后丢弃，不生成事件、不记录字段内容。
pub(crate) const REMOTE_CONTROL_STATUS_METHOD: &str = "remoteControl/status/changed";
/// `RemoteControlStatusChangedNotification.status` 闭集（正式 schema 枚举）。
const REMOTE_CONTROL_STATUSES: &[&str] = &["disabled", "connecting", "connected", "errored"];

/// `remoteControl/status/changed` params 严格形状校验：required
/// `installationId`/`serverName`/`status` 均为字符串，`status` 落在闭集，
/// `environmentId` 可缺省/null/字符串。只校验类型与枚举，不保留、不打印
/// 任何字段内容；任何不符按 malformed_frame 拒绝（与其它畸形帧一致）。
pub(crate) fn validate_remote_control_status(params: &Value) -> Result<(), ProbeError> {
    let object = params.as_object().ok_or(ProbeError::MalformedFrame)?;
    let required_string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(|_| ())
            .ok_or(ProbeError::MalformedFrame)
    };
    required_string("installationId")?;
    required_string("serverName")?;
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    if !REMOTE_CONTROL_STATUSES.contains(&status) {
        return Err(ProbeError::MalformedFrame);
    }
    match object.get("environmentId") {
        None | Some(Value::Null) => {}
        Some(value) if value.is_string() => {}
        Some(_) => return Err(ProbeError::MalformedFrame),
    }
    Ok(())
}

/// `thread/settings/updated` params 严格形状校验（Task 5E）：required
/// `threadId` 字符串 + `threadSettings` 对象，并核对正式 schema 的 required
/// 设置字段与闭集枚举。只校验类型/枚举，不保留、不打印任何配置值；不符
/// 按 malformed_frame 拒绝。校验通过后由 transport 固定忽略。
pub(crate) fn validate_thread_settings_updated(params: &Value) -> Result<(), ProbeError> {
    let object = params.as_object().ok_or(ProbeError::MalformedFrame)?;
    if object.get("threadId").and_then(Value::as_str).is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    let settings = object
        .get("threadSettings")
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)?;
    let required_string = |key: &str| {
        settings
            .get(key)
            .and_then(Value::as_str)
            .ok_or(ProbeError::MalformedFrame)
    };
    match settings.get("approvalPolicy") {
        Some(Value::String(value)) if ASK_FOR_APPROVAL_VALUES.contains(&value.as_str()) => {}
        Some(Value::Object(object)) if object.len() == 1 => {
            let granular = object
                .get("granular")
                .and_then(Value::as_object)
                .ok_or(ProbeError::MalformedFrame)?;
            for key in ["mcp_elicitations", "rules", "sandbox_approval"] {
                if granular.get(key).and_then(Value::as_bool).is_none() {
                    return Err(ProbeError::MalformedFrame);
                }
            }
            for key in ["request_permissions", "skill_approval"] {
                match granular.get(key) {
                    None => {}
                    Some(value) if value.is_boolean() => {}
                    Some(_) => return Err(ProbeError::MalformedFrame),
                }
            }
            // 冻结 schema 在 granular 层没有 additionalProperties:false；
            // 未知扩展键允许出现（内容不保存、不打印）。
        }
        _ => return Err(ProbeError::MalformedFrame),
    }
    let reviewer = required_string("approvalsReviewer")?;
    if !APPROVALS_REVIEWERS.contains(&reviewer) {
        return Err(ProbeError::MalformedFrame);
    }
    let collaboration = settings
        .get("collaborationMode")
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)?;
    let mode = collaboration
        .get("mode")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    if !COLLABORATION_MODES.contains(&mode) {
        return Err(ProbeError::MalformedFrame);
    }
    let collaboration_settings = collaboration
        .get("settings")
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)?;
    if collaboration_settings
        .get("model")
        .and_then(Value::as_str)
        .is_none()
    {
        return Err(ProbeError::MalformedFrame);
    }
    for key in ["developer_instructions", "reasoning_effort"] {
        match collaboration_settings.get(key) {
            None | Some(Value::Null) => {}
            Some(value) if value.is_string() => {}
            Some(_) => return Err(ProbeError::MalformedFrame),
        }
    }
    required_string("cwd")?;
    required_string("model")?;
    required_string("modelProvider")?;
    let sandbox = settings
        .get("sandboxPolicy")
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)?;
    let sandbox_type = sandbox
        .get("type")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    if !SANDBOX_POLICY_TYPES.contains(&sandbox_type) {
        return Err(ProbeError::MalformedFrame);
    }
    for key in ["effort", "summary", "personality", "serviceTier"] {
        match settings.get(key) {
            None | Some(Value::Null) => {}
            Some(value) if value.is_string() => {}
            Some(_) => return Err(ProbeError::MalformedFrame),
        }
    }
    match settings.get("environments") {
        None | Some(Value::Null) => {}
        Some(Value::Array(_)) => {}
        Some(_) => return Err(ProbeError::MalformedFrame),
    }
    if let Some(ids) = settings.get("disabledPluginIds") {
        let ids = ids.as_array().ok_or(ProbeError::MalformedFrame)?;
        if ids.iter().any(|value| !value.is_string()) {
            return Err(ProbeError::MalformedFrame);
        }
    }
    match settings.get("multiAgentMode") {
        None => {}
        Some(Value::String(value)) if MULTI_AGENT_MODES.contains(&value.as_str()) => {}
        Some(Value::Object(object))
            if object.len() == 1 && object.get("custom").and_then(Value::as_str).is_some() => {}
        Some(_) => return Err(ProbeError::MalformedFrame),
    }
    Ok(())
}

/// `warning` params 严格形状校验（正式 WarningNotification）：required
/// `message` 字符串，`threadId` 可缺省/null/字符串。只校验类型，不保留、
/// 不打印 message 内容；任何不符按 malformed_frame 拒绝。
pub(crate) fn validate_warning(params: &Value) -> Result<(), ProbeError> {
    let object = params.as_object().ok_or(ProbeError::MalformedFrame)?;
    if object.get("message").and_then(Value::as_str).is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    match object.get("threadId") {
        None | Some(Value::Null) => {}
        Some(value) if value.is_string() => {}
        Some(_) => return Err(ProbeError::MalformedFrame),
    }
    Ok(())
}

/// `account/rateLimits/updated` params 严格形状校验（正式
/// AccountRateLimitsUpdatedNotification）：required `rateLimits` 对象。
/// 嵌套内容不保留、不打印。
pub(crate) fn validate_account_rate_limits_updated(params: &Value) -> Result<(), ProbeError> {
    match params.get("rateLimits") {
        Some(value) if value.is_object() => Ok(()),
        _ => Err(ProbeError::MalformedFrame),
    }
}

/// Task 4C R1：持久线程（磁盘 rollout）路径上的簿记通知。真实 artifact 在
/// 非 ephemeral 线程的 turn 完成 / resume 后会发这些通知；它们不携带模型
/// 输出，严格校验形状后忽略（不保留、不打印任何字段内容）。
pub(crate) const THREAD_READ_STATE_CHANGED_METHOD: &str = "thread/readState/changed";
pub(crate) const THREAD_GOAL_CLEARED_METHOD: &str = "thread/goal/cleared";
pub(crate) const DEPRECATION_NOTICE_METHOD: &str = "deprecationNotice";

/// `thread/readState/changed`：required `threadId` 字符串、`readState` 对象。
pub(crate) fn validate_thread_read_state_changed(params: &Value) -> Result<(), ProbeError> {
    let object = params.as_object().ok_or(ProbeError::MalformedFrame)?;
    if object.get("threadId").and_then(Value::as_str).is_none()
        || object.get("readState").and_then(Value::as_object).is_none()
    {
        return Err(ProbeError::MalformedFrame);
    }
    Ok(())
}

/// `thread/goal/cleared`：required `threadId` 字符串。
pub(crate) fn validate_thread_goal_cleared(params: &Value) -> Result<(), ProbeError> {
    params
        .get("threadId")
        .and_then(Value::as_str)
        .map(|_| ())
        .ok_or(ProbeError::MalformedFrame)
}

/// `deprecationNotice`：required `summary` 字符串；`details` 可缺省/null/
/// 字符串。只校验类型，不保留内容。
pub(crate) fn validate_deprecation_notice(params: &Value) -> Result<(), ProbeError> {
    let object = params.as_object().ok_or(ProbeError::MalformedFrame)?;
    if object.get("summary").and_then(Value::as_str).is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    match object.get("details") {
        None | Some(Value::Null) => {}
        Some(Value::String(_)) => {}
        Some(_) => return Err(ProbeError::MalformedFrame),
    }
    Ok(())
}

/// `thread/tokenUsage/updated`：真实 artifact 在每个回合确定性发出的
/// token 用量簿记（total/last）。严格校验形状后只投影 `last` 的
/// input/output 计数（数值；无正文、无账户信息）。
pub(crate) const TOKEN_USAGE_METHOD: &str = "thread/tokenUsage/updated";

/// 严格形状校验 + 数值投影：required threadId/turnId，required
/// tokenUsage.last 的 inputTokens/outputTokens 为非负安全整数。
pub(crate) fn validate_token_usage(
    params: &Value,
) -> Result<(String, String, u64, u64), ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let turn_id = required_str(params, "turnId")?.to_string();
    let usage = required_object(params, "tokenUsage")?;
    let last = usage
        .get("last")
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)?;
    let count = |key: &str| {
        last.get(key)
            .and_then(Value::as_u64)
            .ok_or(ProbeError::MalformedFrame)
    };
    let input_tokens = count("inputTokens")?;
    let output_tokens = count("outputTokens")?;
    Ok((thread_id, turn_id, input_tokens, output_tokens))
}

/// 回合错误的零内容闭集投影（来自冻结 schema 的 `TurnError.codexErrorInfo`）。
///
/// 只保留错误类别枚举，绝不保留 `message`、`additionalDetails` 或其它自由文本；
/// 用于区分真正的「无 HTTP 响应的底层连接失败」与本地/配置/HTTP 状态等一般失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnErrorKind {
    /// `httpConnectionFailed` 或 `responseStreamConnectionFailed` 且无 `httpStatusCode`，
    /// 同时 `error.message` 或 `error.additionalDetails` 携带边界受检的 OS 拒绝标记
    /// （如 `Operation not permitted` / `Permission denied` / `os error 1)` / `os error 13)` / `EPERM` / `EACCES`）。
    TransportConnectOsDenied,
    /// `httpConnectionFailed` 或 `responseStreamConnectionFailed` 且无 `httpStatusCode`（一般连接失败，未携带 OS 拒绝标记）。
    TransportConnectNoHttp,
    /// 任一携带非空 `httpStatusCode` 的传输错误（保留具体 HTTP 状态码，说明已触达服务端并收到 HTTP 状态码）。
    TransportHttpStatus(u16),
    /// `responseStreamDisconnected` 且无 `httpStatusCode`。
    TransportDisconnected,
    /// `responseTooManyFailedAttempts` 且无 `httpStatusCode`。
    TooManyFailedAttempts,
    /// 显式鉴权失败（`codexErrorInfo == "unauthorized"`）。
    Unauthorized,
    /// 本地、配置、沙箱或策略类错误（未证明网络传输被内核拦截）。
    LocalOrConfig,
    /// 其它合法但未归入上述分支的 `codexErrorInfo` 变体。
    Other,
    /// `error` 缺失/为 `null`，或 `codexErrorInfo` 缺失/为 `null`。
    Absent,
}

fn validate_optional_http_status_code(
    object: &serde_json::Map<String, Value>,
) -> Result<Option<u16>, ProbeError> {
    match object.get("httpStatusCode") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(code) if code <= u16::MAX as u64 => Ok(Some(code as u16)),
            _ => Err(ProbeError::MalformedFrame),
        },
    }
}

fn project_codex_error_info(value: Option<&Value>) -> Result<TurnErrorKind, ProbeError> {
    match value {
        None | Some(Value::Null) => Ok(TurnErrorKind::Absent),
        Some(Value::String(tag)) => match tag.as_str() {
            "unauthorized" => Ok(TurnErrorKind::Unauthorized),
            "modelNotFound"
            | "badRequest"
            | "sandboxError"
            | "contextWindowExceeded"
            | "sessionBudgetExceeded"
            | "usageLimitExceeded"
            | "threadRollbackFailed"
            | "inferenceHookDenied" => Ok(TurnErrorKind::LocalOrConfig),
            _ => Ok(TurnErrorKind::Other),
        },
        Some(Value::Object(map)) => {
            if map.len() == 1 {
                if let Some(inner) = map
                    .get("httpConnectionFailed")
                    .or_else(|| map.get("responseStreamConnectionFailed"))
                {
                    let inner = inner.as_object().ok_or(ProbeError::MalformedFrame)?;
                    return Ok(match validate_optional_http_status_code(inner)? {
                        Some(code) => TurnErrorKind::TransportHttpStatus(code),
                        None => TurnErrorKind::TransportConnectNoHttp,
                    });
                }
                if let Some(inner) = map.get("responseStreamDisconnected") {
                    let inner = inner.as_object().ok_or(ProbeError::MalformedFrame)?;
                    return Ok(match validate_optional_http_status_code(inner)? {
                        Some(code) => TurnErrorKind::TransportHttpStatus(code),
                        None => TurnErrorKind::TransportDisconnected,
                    });
                }
                if let Some(inner) = map.get("responseTooManyFailedAttempts") {
                    let inner = inner.as_object().ok_or(ProbeError::MalformedFrame)?;
                    return Ok(match validate_optional_http_status_code(inner)? {
                        Some(code) => TurnErrorKind::TransportHttpStatus(code),
                        None => TurnErrorKind::TooManyFailedAttempts,
                    });
                }
                if let Some(inner) = map.get("activeTurnNotSteerable") {
                    let inner = inner.as_object().ok_or(ProbeError::MalformedFrame)?;
                    if inner.get("turnKind").and_then(Value::as_str).is_none() {
                        return Err(ProbeError::MalformedFrame);
                    }
                    return Ok(TurnErrorKind::LocalOrConfig);
                }
            }
            Ok(TurnErrorKind::Other)
        }
        Some(_) => Err(ProbeError::MalformedFrame),
    }
}

fn is_ascii_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// ASCII 边界受检子串匹配（调用方传入全小写 `needle_lower`）：
/// 首尾若为标识符字符则要求相邻字节非标识符字符（避免 `os error 10`、`os error 130`、
/// `epermanent`、`reaccess` 等误报）；纯 ASCII needle 保证 `start + 1` 恒为 UTF-8 字符边界。
fn contains_bounded_ascii_ci(haystack_lower: &str, needle_lower: &str) -> bool {
    let h_bytes = haystack_lower.as_bytes();
    let n_bytes = needle_lower.as_bytes();
    if n_bytes.is_empty() || h_bytes.len() < n_bytes.len() {
        return false;
    }
    let check_left = n_bytes.first().is_some_and(|b| is_ascii_ident_byte(*b));
    let check_right = n_bytes.last().is_some_and(|b| is_ascii_ident_byte(*b));
    let mut offset = 0usize;
    while let Some(rel) = haystack_lower[offset..].find(needle_lower) {
        let start = offset + rel;
        let end = start + n_bytes.len();
        let left_ok = !check_left || start == 0 || !is_ascii_ident_byte(h_bytes[start - 1]);
        let right_ok = !check_right || end == h_bytes.len() || !is_ascii_ident_byte(h_bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// 判断错误文本是否携带显式 OS 拒绝标记（零内容留存：仅用于分类后立即丢弃原文）。
fn has_os_denial_marker(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "operation not permitted",
        "permission denied",
        "os error 1)",
        "os error 13)",
        "eperm",
        "eacces",
    ];
    let lower = text.to_ascii_lowercase();
    MARKERS
        .iter()
        .any(|marker| contains_bounded_ascii_ci(&lower, marker))
}

fn validate_turn_error_object(
    error: &serde_json::Map<String, Value>,
) -> Result<TurnErrorKind, ProbeError> {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    let additional = match error.get("additionalDetails") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => return Err(ProbeError::MalformedFrame),
    };
    let kind = project_codex_error_info(error.get("codexErrorInfo"))?;
    if kind == TurnErrorKind::TransportConnectNoHttp
        && (has_os_denial_marker(message) || additional.is_some_and(has_os_denial_marker))
    {
        return Ok(TurnErrorKind::TransportConnectOsDenied);
    }
    Ok(kind)
}

/// `error`（正式 v2 ErrorNotification）：真实 artifact 在回合失败/可重试
/// 错误时确定性发出。严格校验 required `threadId`/`turnId`/`willRetry`/
/// `error.message` 与可选 `additionalDetails`/`codexErrorInfo` 后只投影身份、
/// `willRetry` 与零内容闭集 `TurnErrorKind`（绝不保留正文/细节）；任何畸形
/// 按 malformed_frame 拒绝。
pub(crate) const TURN_ERROR_METHOD: &str = "error";

pub(crate) fn validate_turn_error(
    params: &Value,
) -> Result<(String, String, bool, TurnErrorKind), ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let turn_id = required_str(params, "turnId")?.to_string();
    let will_retry = required_bool(params, "willRetry")?;
    let error = params
        .get("error")
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)?;
    let error_kind = validate_turn_error_object(error)?;
    Ok((thread_id, turn_id, will_retry, error_kind))
}

/// 正式 schema `RequestId`：string 或 int64。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RequestId {
    Int(i64),
    Str(String),
}

impl RequestId {
    pub(crate) fn to_wire(&self) -> Value {
        match self {
            Self::Int(n) => json!(n),
            Self::Str(s) => json!(s),
        }
    }

    pub(crate) fn from_wire(value: &Value) -> Result<Self, ProbeError> {
        match value {
            Value::Number(n) => n.as_i64().map(Self::Int).ok_or(ProbeError::MalformedFrame),
            Value::String(s) => Ok(Self::Str(s.clone())),
            _ => Err(ProbeError::MalformedFrame),
        }
    }
}

/// protocol-map 中 allow 的 client request 闭集。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientMethod {
    Initialize,
    ThreadStart,
    ThreadResume,
    TurnStart,
    TurnInterrupt,
    ThreadCompactStart,
    ThreadMemoryRead,
    ConfigRead,
    ModelProviderList,
}

impl ClientMethod {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::ThreadStart => "thread/start",
            Self::ThreadResume => "thread/resume",
            Self::TurnStart => "turn/start",
            Self::TurnInterrupt => "turn/interrupt",
            Self::ThreadCompactStart => "thread/compact/start",
            Self::ThreadMemoryRead => "thread/memory/read",
            Self::ConfigRead => "config/read",
            Self::ModelProviderList => "modelProvider/list",
        }
    }

    /// initialize 10s、turn/interrupt 5s、其它 request 30s。
    pub(crate) fn deadline(self) -> Duration {
        match self {
            Self::Initialize => Duration::from_secs(10),
            Self::TurnInterrupt => Duration::from_secs(5),
            _ => Duration::from_secs(30),
        }
    }
}

/// client request：闭集方法 + epoch + 必要 thread/turn 关联。
#[derive(Clone, Debug)]
pub(crate) struct RpcRequest {
    pub(crate) epoch: u64,
    pub(crate) id: RequestId,
    pub(crate) method: ClientMethod,
    pub(crate) params: Value,
}

impl RpcRequest {
    /// `initialize` params 要求 `clientInfo{name, version}`。
    pub(crate) fn initialize(
        epoch: u64,
        id: RequestId,
        client_name: &str,
        client_version: &str,
    ) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::Initialize,
            params: json!({"clientInfo": {"name": client_name, "version": client_version}}),
        }
    }

    /// Task 4 真实 capability 链路的 `initialize`：正式 schema 的
    /// `capabilities.experimentalApi = true` 是 `thread/start.dynamicTools`
    /// 的硬性前置（真实 artifact 原样报错：
    /// `thread/start.dynamicTools requires experimentalApi capability`）。
    /// 只用于真实 consumer 闭环；握手核验路径（Task 2）仍用无 capability
    /// 的 `initialize`，wire 逐字不变。
    pub(crate) fn initialize_with_experimental_api(
        epoch: u64,
        id: RequestId,
        client_name: &str,
        client_version: &str,
    ) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::Initialize,
            params: json!({
                "clientInfo": {"name": client_name, "version": client_version},
                "capabilities": {"experimentalApi": true}
            }),
        }
    }

    pub(crate) fn thread_start(epoch: u64, id: RequestId, cwd: Option<&str>) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadStart,
            params: json!({"cwd": cwd}),
        }
    }

    /// Task 4 真实 capability 链路的固定 `thread/start` 参数：钉死
    /// model/provider、禁止 fallback、ephemeral，且只挂一个
    /// `kaya_probe_function` 动态 function 工具（inputSchema 逐字取自简报）。
    /// 模型名取 `SIDECAR_WIRE_MODEL`（`kaya/<别名>`）：真实 artifact 的
    /// API 请求模型来自本参数，而网关既有别名闸拒绝一切非 `kaya/` 形态
    /// （裸 `qualification-model` 实测固定 `unmanaged_model` 拒绝）——
    /// 出网关后由既有路径重写成路由模型，合成上游看到的仍是钉死模型。
    pub(crate) fn thread_start_with_tools(epoch: u64, id: RequestId, cwd: &str) -> Self {
        Self::thread_start_with_tools_model(epoch, id, cwd, SIDECAR_WIRE_MODEL)
    }

    /// 与 [`Self::thread_start_with_tools`] 同一 wire 形状，但 wire 模型由
    /// 调用方按公开路由投影显式给出（Task 4A：real-binary 的公开 DeepSeek
    /// 别名）；默认入口仍逐字使用 `SIDECAR_WIRE_MODEL`。
    pub(crate) fn thread_start_with_tools_model(
        epoch: u64,
        id: RequestId,
        cwd: &str,
        model: &str,
    ) -> Self {
        Self::thread_start_with_tools_model_persistent(epoch, id, cwd, model, true)
    }

    /// Task 4C R1：同形状，但 `ephemeral` 由调用方给出。真实 artifact 的
    /// `thread/resume` 需要磁盘 rollout（ephemeral 线程没有 rollout，实测
    /// 直接 `no rollout found`）；long-history 用例必须用非 ephemeral 线程。
    pub(crate) fn thread_start_with_tools_model_persistent(
        epoch: u64,
        id: RequestId,
        cwd: &str,
        model: &str,
        ephemeral: bool,
    ) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadStart,
            params: json!({
                "cwd": cwd,
                "model": model,
                "modelProvider": FIXTURE_PROVIDER,
                "allowProviderModelFallback": false,
                "ephemeral": ephemeral,
                "dynamicTools": [{
                    "type": "function",
                    "name": "kaya_probe_function",
                    "description": "P0 fixture echo",
                    "inputSchema": {"type": "object", "properties": {"word": {"type": "string"}}, "required": ["word"]}
                }]
            }),
        }
    }

    /// Task 1 路由亲和矩阵的固定 `thread/start`：钉死 wire 模型与调用方
    /// 给定的受控 provider 名，禁止 fallback、ephemeral，不带 dynamicTools
    /// （纯回合线程）。provider 名只取自受控配置闭集（`FIXTURE_PROVIDER`
    /// 或测试钉死的第二 provider），调用方无法注入任意 URL；wire 模型由
    /// 调用方按公开路由投影给出（Task 4A）。
    pub(crate) fn thread_start_pinned_provider(
        epoch: u64,
        id: RequestId,
        cwd: &str,
        model_provider: &str,
        model: &str,
    ) -> Self {
        Self::thread_start_pinned_provider_ephemeral(epoch, id, cwd, model_provider, model, true)
    }

    /// Task 4C R1：同形状，`ephemeral` 由调用方给出。真实 artifact 的
    /// `thread/resume` 需要磁盘 rollout；cancel 线程必须非 ephemeral 才能被
    /// 另一个进程恢复。
    pub(crate) fn thread_start_pinned_provider_ephemeral(
        epoch: u64,
        id: RequestId,
        cwd: &str,
        model_provider: &str,
        model: &str,
        ephemeral: bool,
    ) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadStart,
            params: json!({
                "cwd": cwd,
                "model": model,
                "modelProvider": model_provider,
                "allowProviderModelFallback": false,
                "ephemeral": ephemeral
            }),
        }
    }

    /// `thread/resume` 要求 `threadId`。
    pub(crate) fn thread_resume(epoch: u64, id: RequestId, thread_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadResume,
            params: json!({"threadId": thread_id}),
        }
    }

    /// `turn/start` 要求 `input`（UserInput 闭集，text 形态）与 `threadId`。
    pub(crate) fn turn_start(epoch: u64, id: RequestId, thread_id: &str, input_text: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::TurnStart,
            params: json!({
                "threadId": thread_id,
                "input": [{"type": "text", "text": input_text}],
            }),
        }
    }

    /// Task 5B：`TurnStartParams` 的可选顶层 `effort`（冻结 schema 的
    /// `ReasoningEffort`）。仅授权 live 的 ToolRoundtrip / ReasoningSameRoute
    /// 使用；其他 case 与 synthetic/real_binary 的 wire 逐字不变。
    pub(crate) fn turn_start_with_effort(
        epoch: u64,
        id: RequestId,
        thread_id: &str,
        input_text: &str,
        effort: Option<&str>,
    ) -> Self {
        let mut request = Self::turn_start(epoch, id, thread_id, input_text);
        if let Some(effort) = effort {
            request.params["effort"] = json!(effort);
        }
        request
    }

    /// `turn/interrupt` 要求 `threadId` 与 `turnId`。
    pub(crate) fn turn_interrupt(
        epoch: u64,
        id: RequestId,
        thread_id: &str,
        turn_id: &str,
    ) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::TurnInterrupt,
            params: json!({"threadId": thread_id, "turnId": turn_id}),
        }
    }

    pub(crate) fn thread_compact_start(epoch: u64, id: RequestId, thread_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadCompactStart,
            params: json!({"threadId": thread_id}),
        }
    }

    pub(crate) fn thread_memory_read(epoch: u64, id: RequestId, thread_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadMemoryRead,
            params: json!({"threadId": thread_id}),
        }
    }

    /// `config/read`：只取生效配置（`cwd: null`、`includeLayers: false`），
    /// 不读项目层、不回传 layers/origins 内容。
    pub(crate) fn config_read(epoch: u64, id: RequestId) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ConfigRead,
            params: json!({"cwd": null, "includeLayers": false}),
        }
    }

    /// `modelProvider/list`：无参数；只用于核验所选 provider 的安全投影。
    pub(crate) fn model_provider_list(epoch: u64, id: RequestId) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ModelProviderList,
            params: json!({}),
        }
    }

    pub(crate) fn to_wire(&self) -> Value {
        json!({
            "id": self.id.to_wire(),
            "method": self.method.as_str(),
            "params": self.params,
        })
    }
}

/// client notification：正式 map 中仅 `initialized` allow。
#[derive(Clone, Copy, Debug)]
pub(crate) struct RpcNotification {
    pub(crate) epoch: u64,
}

impl RpcNotification {
    pub(crate) fn initialized(epoch: u64) -> Self {
        Self { epoch }
    }

    pub(crate) fn to_wire(self) -> Value {
        json!({"method": "initialized"})
    }
}

/// 固定工具结果：`DynamicToolCallResponse` 形状，contentItems 只接受 inputText。
#[derive(Clone, Debug)]
pub(crate) struct ToolCallResult {
    pub(crate) success: bool,
    pub(crate) content_items: Vec<String>,
}

impl ToolCallResult {
    pub(crate) fn text(success: bool, text: impl Into<String>) -> Self {
        Self {
            success,
            content_items: vec![text.into()],
        }
    }

    pub(crate) fn to_wire(&self) -> Value {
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

/// client 对 server `item/tool/call` 的一次性应答。
#[derive(Clone, Debug)]
pub(crate) struct RpcResponse {
    pub(crate) epoch: u64,
    pub(crate) request_id: RequestId,
    pub(crate) result: ToolCallResult,
}

impl RpcResponse {
    pub(crate) fn tool_call(epoch: u64, request_id: RequestId, result: ToolCallResult) -> Self {
        Self {
            epoch,
            request_id,
            result,
        }
    }

    pub(crate) fn to_wire(&self) -> Value {
        json!({
            "id": self.request_id.to_wire(),
            "result": self.result.to_wire(),
        })
    }
}

/// server `item/tool/call` 的请求面（`DynamicToolCallParams` 形状）。
/// `namespace` 只在分类期参与 shell 闸判定（`classify_server_request`），
/// 事件投影不携带（字节预算按原始帧计量），故不入结构体。
#[derive(Clone, Debug)]
pub(crate) struct ToolCallRequest {
    pub(crate) id: RequestId,
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
    pub(crate) call_id: String,
    pub(crate) tool: String,
    pub(crate) arguments: Value,
}

/// 有界内存正文（Task 4）：`item/agentMessage/delta` 的 delta 只在本进程
/// 内用于拼接并匹配固定 synthetic answer；`Debug`/证据/日志绝不携带内容，
/// 只显示长度。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct EventText(pub(crate) String);

impl std::fmt::Debug for EventText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("EventText").field(&self.0.len()).finish()
    }
}

/// `thread/started` 投影身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThreadIdentity {
    pub(crate) thread_id: String,
}

/// `turn/started` / `turn/completed` 投影身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnIdentity {
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
}

/// `item/started` / `item/completed` 投影身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ItemIdentity {
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
    pub(crate) item_id: String,
    pub(crate) item_type: String,
}

/// 事件闭集：合法 tool call、真实链路通知投影、`turn/completed`，
/// 以及被拒 server request 的固定码。
#[derive(Clone, Debug)]
pub(crate) enum RpcEvent {
    ToolCall(ToolCallRequest),
    /// thread/started：只投影 thread id。
    ThreadStarted {
        thread_id: String,
    },
    /// thread/status/changed：投影 thread 身份与 ThreadStatus type。
    ThreadStatusChanged {
        thread_id: String,
        status: &'static str,
    },
    /// turn/started：投影 thread/turn 身份。
    TurnStarted {
        thread_id: String,
        turn_id: String,
    },
    /// item/started：投影 item 身份（id + 正式 type 闭集成员）。
    ItemStarted {
        item: ItemIdentity,
    },
    /// item/completed：投影 item 身份。
    ItemCompleted {
        item: ItemIdentity,
    },
    /// item/agentMessage/delta：正文只在有界内存（EventText），Debug 脱敏。
    AgentMessageDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: EventText,
    },
    /// turn/completed：投影 thread/turn 身份、完成状态（正式 TurnStatus 闭集）与零内容错误类别。
    TurnCompleted {
        thread_id: String,
        turn_id: String,
        status: &'static str,
        error_kind: TurnErrorKind,
    },
    /// `thread/tokenUsage/updated`：只投影本回合 `last` 的 input/output
    /// 计数（数值），不保留任何其它字段。
    TokenUsage {
        thread_id: String,
        turn_id: String,
        input_tokens: u64,
        output_tokens: u64,
    },
    /// `error`：回合失败/可重试错误的受控投影（身份、`willRetry` 与零内容错误类别，无正文）。
    TurnError {
        thread_id: String,
        turn_id: String,
        will_retry: bool,
        error_kind: TurnErrorKind,
    },
    /// 入站 server request 被拒（未知方法 / shell / 未知工具）；只携带固定码，不含原文。
    RequestDenied {
        code: ProbeError,
    },
}

/// 入站 server request 的闭集分类结果。
pub(crate) enum ServerRequestClass {
    ToolCall(ToolCallRequest),
    Denied(ProbeError),
}

fn is_shell_tool(tool: &str, namespace: &Option<String>) -> bool {
    let normalized = tool.trim().to_ascii_lowercase();
    if SHELL_TOOL_MARKERS.contains(&normalized.as_str()) {
        return true;
    }
    matches!(namespace, Some(ns) if ns.trim().eq_ignore_ascii_case(SHELL_NAMESPACE))
}

/// 按正式映射分类入站 server request。
///
/// 策略拒绝（未知方法 / shell / 未知工具）返回 `Ok(Denied(..))`，只发布固定码；
/// 形状残缺（缺 required 字段、错误类型）返回 `Err(MalformedFrame)`，按协议错误
/// 终结连接；不存原文。
pub(crate) fn classify_server_request(
    method: &str,
    params: &Value,
) -> Result<ServerRequestClass, ProbeError> {
    if SHELL_METHOD_PREFIXES
        .iter()
        .any(|prefix| method == *prefix || method.starts_with(prefix))
    {
        return Ok(ServerRequestClass::Denied(ProbeError::ShellDenied));
    }
    if method != SERVER_TOOL_CALL_METHOD {
        return Ok(ServerRequestClass::Denied(ProbeError::UnknownMethod));
    }
    let Some(obj) = params.as_object() else {
        return Err(ProbeError::MalformedFrame);
    };
    let required_string = |key: &str| obj.get(key).and_then(Value::as_str);
    let (Some(call_id), Some(thread_id), Some(tool), Some(turn_id)) = (
        required_string("callId"),
        required_string("threadId"),
        required_string("tool"),
        required_string("turnId"),
    ) else {
        // 缺 required 字段是协议形状错误，不是可忽略请求。
        return Err(ProbeError::MalformedFrame);
    };
    if !obj.contains_key("arguments") {
        return Err(ProbeError::MalformedFrame);
    }
    let namespace = match obj.get("namespace") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        _ => return Err(ProbeError::MalformedFrame),
    };
    if is_shell_tool(tool, &namespace) {
        return Ok(ServerRequestClass::Denied(ProbeError::ShellDenied));
    }
    if !FUNCTION_TOOLS.contains(&tool) {
        return Ok(ServerRequestClass::Denied(ProbeError::ToolNotAllowlisted));
    }
    Ok(ServerRequestClass::ToolCall(ToolCallRequest {
        id: RequestId::Int(0), // 由 transport 用 envelope id 填充
        thread_id: thread_id.to_string(),
        turn_id: turn_id.to_string(),
        call_id: call_id.to_string(),
        tool: tool.to_string(),
        arguments: obj.get("arguments").cloned().unwrap_or(Value::Null),
    }))
}

// ─── Task 4 真实链路通知的严格 schema 校验 ──────────────────────────────────
//
// 每个 validator 只校验正式 schema 的 required 字段存在性与类型（及枚举
// 闭集），随后投影身份；绝不保留、不打印 params 的其余内容。任何不符按
// `malformed_frame` 终结连接，与其它畸形帧一致。

fn required_object<'v>(
    value: &'v Value,
    key: &str,
) -> Result<&'v serde_json::Map<String, Value>, ProbeError> {
    value
        .get(key)
        .and_then(Value::as_object)
        .ok_or(ProbeError::MalformedFrame)
}

fn required_str<'v>(value: &'v Value, key: &str) -> Result<&'v str, ProbeError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)
}

fn required_i64(value: &Value, key: &str) -> Result<i64, ProbeError> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or(ProbeError::MalformedFrame)
}

fn required_bool(value: &Value, key: &str) -> Result<bool, ProbeError> {
    value
        .get(key)
        .and_then(Value::as_bool)
        .ok_or(ProbeError::MalformedFrame)
}

fn required_array<'v>(value: &'v Value, key: &str) -> Result<&'v Vec<Value>, ProbeError> {
    value
        .get(key)
        .and_then(Value::as_array)
        .ok_or(ProbeError::MalformedFrame)
}

/// ThreadItem 共同 required 投影：`id` 字符串 + `type` 落在正式闭集。
fn validate_item_shell(item: &Value) -> Result<(String, String), ProbeError> {
    let id = required_str(item, "id")?.to_string();
    let item_type = required_str(item, "type")?;
    if !THREAD_ITEM_TYPES.contains(&item_type) {
        return Err(ProbeError::MalformedFrame);
    }
    Ok((id, item_type.to_string()))
}

/// thread/started：正式 Thread 的 13 个 required 字段逐一校验类型与枚举。
pub(crate) fn validate_thread_started(params: &Value) -> Result<ThreadIdentity, ProbeError> {
    let thread = required_object(params, "thread")?;
    let thread = Value::Object(thread.clone());
    required_str(&thread, "cliVersion")?;
    required_i64(&thread, "createdAt")?;
    required_str(&thread, "cwd")?;
    required_bool(&thread, "ephemeral")?;
    let id = required_str(&thread, "id")?.to_string();
    required_str(&thread, "modelProvider")?;
    required_str(&thread, "preview")?;
    match thread.get("projectId") {
        Some(Value::String(_)) | Some(Value::Null) => {}
        _ => return Err(ProbeError::MalformedFrame),
    }
    required_str(&thread, "sessionId")?;
    match thread.get("source") {
        Some(Value::String(source)) if SESSION_SOURCES.contains(&source.as_str()) => {}
        Some(Value::Object(source)) => {
            // SessionSource 的 object 形态：custom{string} / subAgent{object}。
            let Some(kind) = source.keys().next() else {
                return Err(ProbeError::MalformedFrame);
            };
            if !matches!(kind.as_str(), "custom" | "subAgent") {
                return Err(ProbeError::MalformedFrame);
            }
        }
        _ => return Err(ProbeError::MalformedFrame),
    }
    let status = required_object(&thread, "status")?;
    let status_type = status
        .get("type")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    if !THREAD_STATUS_TYPES.contains(&status_type) {
        return Err(ProbeError::MalformedFrame);
    }
    if status_type == "active" && status.get("activeFlags").is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    required_array(&thread, "turns")?;
    required_i64(&thread, "updatedAt")?;
    Ok(ThreadIdentity { thread_id: id })
}

/// turn/started 与 turn/completed 共享的 Turn 投影校验。
fn validate_turn_notification(params: &Value) -> Result<TurnIdentity, ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let turn = required_object(params, "turn")?;
    let turn_id = turn
        .get("id")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?
        .to_string();
    turn.get("items")
        .and_then(Value::as_array)
        .ok_or(ProbeError::MalformedFrame)?;
    let status = turn
        .get("status")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    if !TURN_STATUSES.contains(&status) {
        return Err(ProbeError::MalformedFrame);
    }
    Ok(TurnIdentity { thread_id, turn_id })
}

pub(crate) fn validate_turn_started(params: &Value) -> Result<TurnIdentity, ProbeError> {
    validate_turn_notification(params)
}

pub(crate) fn validate_turn_completed(
    params: &Value,
) -> Result<(TurnIdentity, TurnErrorKind), ProbeError> {
    let identity = validate_turn_notification(params)?;
    let turn = required_object(params, "turn")?;
    let error_kind = match turn.get("error") {
        None | Some(Value::Null) => TurnErrorKind::Absent,
        Some(Value::Object(error)) => validate_turn_error_object(error)?,
        Some(_) => return Err(ProbeError::MalformedFrame),
    };
    Ok((identity, error_kind))
}

/// thread/status/changed：required threadId/status；status 投影为
/// ThreadStatus 分支的 type 成员（正式闭集）。
pub(crate) fn validate_thread_status_changed(
    params: &Value,
) -> Result<(String, &'static str), ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let status = required_object(params, "status")?;
    let status_type = status
        .get("type")
        .and_then(Value::as_str)
        .ok_or(ProbeError::MalformedFrame)?;
    if !THREAD_STATUS_TYPES.contains(&status_type) {
        return Err(ProbeError::MalformedFrame);
    }
    if status_type == "active" && status.get("activeFlags").is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    let status_type: &'static str = match status_type {
        "notLoaded" => "notLoaded",
        "idle" => "idle",
        "systemError" => "systemError",
        _ => "active",
    };
    Ok((thread_id, status_type))
}

/// item/started：required item/startedAtMs/threadId/turnId。
pub(crate) fn validate_item_started(params: &Value) -> Result<ItemIdentity, ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let turn_id = required_str(params, "turnId")?.to_string();
    required_i64(params, "startedAtMs")?;
    let item = required_object(params, "item")?;
    let (item_id, item_type) = validate_item_shell(&Value::Object(item.clone()))?;
    Ok(ItemIdentity {
        thread_id,
        turn_id,
        item_id,
        item_type,
    })
}

/// item/completed：required completedAtMs/item/threadId/turnId；
/// contentTokenCount 只允许 integer/null。
pub(crate) fn validate_item_completed(params: &Value) -> Result<ItemIdentity, ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let turn_id = required_str(params, "turnId")?.to_string();
    required_i64(params, "completedAtMs")?;
    match params.get("contentTokenCount") {
        None | Some(Value::Null) => {}
        Some(value) if value.as_u64().is_some() => {}
        Some(_) => return Err(ProbeError::MalformedFrame),
    }
    let item = required_object(params, "item")?;
    let (item_id, item_type) = validate_item_shell(&Value::Object(item.clone()))?;
    Ok(ItemIdentity {
        thread_id,
        turn_id,
        item_id,
        item_type,
    })
}

/// item/agentMessage/delta：required delta/itemId/threadId/turnId；
/// delta 正文只在有界内存（EventText），不进 Debug/证据/日志。
pub(crate) fn validate_agent_message_delta(
    params: &Value,
) -> Result<(TurnIdentity, String, EventText), ProbeError> {
    let thread_id = required_str(params, "threadId")?.to_string();
    let turn_id = required_str(params, "turnId")?.to_string();
    let item_id = required_str(params, "itemId")?.to_string();
    let delta = required_str(params, "delta")?.to_string();
    Ok((
        TurnIdentity { thread_id, turn_id },
        item_id,
        EventText(delta),
    ))
}

/// Task 5J：reasoning 流式通知（冻结 schema 的三个官方 method）。它们只
/// 携带身份、index 与 delta 文本；严格校验类型后固定忽略（不生成事件、
/// 不保存/打印 delta 或 ID）。真实 reasoning item 证据仍来自
/// item/started/completed 的 `type=reasoning`，不由这些 delta 证明。
pub(crate) const REASONING_SUMMARY_PART_ADDED_METHOD: &str = "item/reasoning/summaryPartAdded";
pub(crate) const REASONING_SUMMARY_TEXT_DELTA_METHOD: &str = "item/reasoning/summaryTextDelta";
pub(crate) const REASONING_TEXT_DELTA_METHOD: &str = "item/reasoning/textDelta";

/// Rust `transport.rs` 投影为 `RpcEvent` 的官方 `ServerNotification` 闭集；
/// 必须与 `tests/fixtures/codex-app-server/v0.169.0/protocol-map.json` 中
/// `allowed=true, reason_code="p0_allowed"` 条目逐项一致（由漂移 tripwire 锁定）。
#[cfg(test)]
pub(crate) const ALLOWED_PROJECTED_SERVER_NOTIFICATIONS: &[&str] = &[
    THREAD_STARTED_METHOD,
    THREAD_STATUS_CHANGED_METHOD,
    TURN_STARTED_METHOD,
    ITEM_STARTED_METHOD,
    ITEM_COMPLETED_METHOD,
    AGENT_MESSAGE_DELTA_METHOD,
    TURN_COMPLETED_METHOD,
    TURN_ERROR_METHOD,
    TOKEN_USAGE_METHOD,
];

/// Rust `transport.rs` 严格验形后零内容忽略的官方 `ServerNotification` 闭集；
/// 必须与 `tests/fixtures/codex-app-server/v0.169.0/protocol-map.json` 中
/// `allowed=true, reason_code="ignored_*"` 条目逐项一致（由漂移 tripwire 锁定）。
#[cfg(test)]
pub(crate) const ALLOWED_IGNORED_SERVER_NOTIFICATIONS: &[&str] = &[
    REMOTE_CONTROL_STATUS_METHOD,
    WARNING_METHOD,
    ACCOUNT_RATE_LIMITS_UPDATED_METHOD,
    THREAD_READ_STATE_CHANGED_METHOD,
    THREAD_GOAL_CLEARED_METHOD,
    DEPRECATION_NOTICE_METHOD,
    THREAD_SETTINGS_UPDATED_METHOD,
    REASONING_SUMMARY_PART_ADDED_METHOD,
    REASONING_SUMMARY_TEXT_DELTA_METHOD,
    REASONING_TEXT_DELTA_METHOD,
];

/// 三个 reasoning 通知共有的 required 身份字段与 index（int64 整数）；
/// 只校验类型，不保留、不打印字段内容。schema 没有 additionalProperties:
/// false，未知扩展键允许出现。
fn validate_reasoning_notification_identity(
    params: &Value,
    index_key: &str,
) -> Result<(), ProbeError> {
    let object = params.as_object().ok_or(ProbeError::MalformedFrame)?;
    for key in ["threadId", "turnId", "itemId"] {
        if object.get(key).and_then(Value::as_str).is_none() {
            return Err(ProbeError::MalformedFrame);
        }
    }
    if object.get(index_key).and_then(Value::as_i64).is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    Ok(())
}

/// `item/reasoning/summaryPartAdded`：required threadId/turnId/itemId 字符串
/// + summaryIndex 整数（int64）；固定忽略。
pub(crate) fn validate_reasoning_summary_part_added(params: &Value) -> Result<(), ProbeError> {
    validate_reasoning_notification_identity(params, "summaryIndex")
}

/// `item/reasoning/summaryTextDelta`：required 身份 + summaryIndex 整数 +
/// delta 字符串；固定忽略。
pub(crate) fn validate_reasoning_summary_text_delta(params: &Value) -> Result<(), ProbeError> {
    validate_reasoning_notification_identity(params, "summaryIndex")?;
    if params.get("delta").and_then(Value::as_str).is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    Ok(())
}

/// `item/reasoning/textDelta`：required 身份 + contentIndex 整数 + delta
/// 字符串；固定忽略。
pub(crate) fn validate_reasoning_text_delta(params: &Value) -> Result<(), ProbeError> {
    validate_reasoning_notification_identity(params, "contentIndex")?;
    if params.get("delta").and_then(Value::as_str).is_none() {
        return Err(ProbeError::MalformedFrame);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn thread_settings_params() -> Value {
        json!({
            "threadId": "t-1",
            "threadSettings": {
                "approvalPolicy": "never",
                "approvalsReviewer": "user",
                "collaborationMode": {"mode": "default", "settings": {"model": "gpt-5"}},
                "cwd": "/tmp",
                "model": "gpt-5",
                "modelProvider": "openai",
                "sandboxPolicy": {"type": "dangerFullAccess"}
            }
        })
    }

    /// Task 5E fix 1（I-1）：冻结 schema 允许 `granular` 内的未知扩展键，
    /// 且 `multiAgentMode` 有 `{"custom": string}` 合法分支；两者都必须
    /// 被接受（内容仍不保存、不打印）。
    #[test]
    fn thread_settings_accepts_schema_legal_granular_and_custom_multi_agent() {
        let mut granular = thread_settings_params();
        granular["threadSettings"]["approvalPolicy"] = json!({"granular": {
            "mcp_elicitations": true,
            "rules": false,
            "sandbox_approval": true,
            "future_extension": "ignored"
        }});
        assert_eq!(
            validate_thread_settings_updated(&granular),
            Ok(()),
            "schema allows unknown keys inside granular"
        );

        let mut custom = thread_settings_params();
        custom["threadSettings"]["multiAgentMode"] = json!({"custom": "policy hint"});
        assert_eq!(
            validate_thread_settings_updated(&custom),
            Ok(()),
            "schema allows the custom multi-agent object branch"
        );

        let mut proactive = thread_settings_params();
        proactive["threadSettings"]["multiAgentMode"] = json!("proactive");
        assert_eq!(validate_thread_settings_updated(&proactive), Ok(()));
    }

    /// Task 5E：官方 `thread/settings/updated` 只按冻结 schema 校验形状，
    /// 合法即固定忽略；所有非法/敌意形状保持 malformed_frame。
    #[test]
    fn thread_settings_updated_is_strictly_validated() {
        assert_eq!(
            validate_thread_settings_updated(&thread_settings_params()),
            Ok(())
        );

        let mut bad = Vec::new();
        bad.push(json!("not-an-object"));
        bad.push(json!({"threadId": "t-1"}));
        bad.push(json!({"threadId": 7, "threadSettings": {}}));
        bad.push(json!({"threadId": "t-1", "threadSettings": []}));
        for key in [
            "approvalPolicy",
            "approvalsReviewer",
            "collaborationMode",
            "cwd",
            "model",
            "modelProvider",
            "sandboxPolicy",
        ] {
            let mut params = thread_settings_params();
            params["threadSettings"]
                .as_object_mut()
                .unwrap()
                .remove(key);
            bad.push(params);
        }
        for (key, value) in [
            ("approvalPolicy", json!("bogus")),
            (
                "approvalPolicy",
                json!({"granular": {"mcp_elicitations": true}}),
            ),
            ("approvalsReviewer", json!("root")),
            (
                "collaborationMode",
                json!({"mode": "bogus", "settings": {"model": "m"}}),
            ),
            ("collaborationMode", json!({"mode": "default"})),
            (
                "collaborationMode",
                json!({"mode": "default", "settings": {}}),
            ),
            ("cwd", json!(7)),
            ("model", json!(7)),
            ("modelProvider", json!(7)),
            ("sandboxPolicy", json!({"type": "bogus"})),
            ("sandboxPolicy", json!({})),
            ("effort", json!(7)),
            ("disabledPluginIds", json!([1])),
            ("multiAgentMode", json!("bogus")),
            ("multiAgentMode", json!({"custom": 7})),
            ("multiAgentMode", json!({"custom": "x", "extra": 1})),
            ("multiAgentMode", Value::Null),
        ] {
            let mut params = thread_settings_params();
            params["threadSettings"][key] = value;
            bad.push(params);
        }
        for params in bad {
            assert!(
                matches!(
                    validate_thread_settings_updated(&params),
                    Err(ProbeError::MalformedFrame)
                ),
                "invalid thread/settings/updated must fail closed: {params}"
            );
        }
    }

    /// Task 5B：`effort` 是 TurnStartParams 的**顶层可选**字段；默认 wire
    /// （其他 case 与 synthetic/real_binary）逐字不变，live 两回合精确为
    /// `"high"`。
    #[test]
    fn turn_start_effort_is_optional_and_exact() {
        let plain = RpcRequest::turn_start(7, RequestId::Int(1), "thread-1", "hello");
        assert!(plain.params.get("effort").is_none());
        assert_eq!(plain.params.as_object().expect("object").len(), 2);

        let high = RpcRequest::turn_start_with_effort(
            7,
            RequestId::Int(1),
            "thread-1",
            "hello",
            Some("high"),
        );
        assert_eq!(high.method, ClientMethod::TurnStart);
        assert_eq!(high.params["threadId"], json!("thread-1"));
        assert_eq!(
            high.params["input"],
            json!([{"type": "text", "text": "hello"}])
        );
        assert_eq!(high.params["effort"], json!("high"));
        assert_eq!(high.params.as_object().expect("object").len(), 3);

        let none =
            RpcRequest::turn_start_with_effort(7, RequestId::Int(1), "thread-1", "hello", None);
        assert_eq!(none.params, plain.params);
    }

    #[test]
    fn config_probe_requests_have_the_exact_closed_wire_shape() {
        let read = RpcRequest::config_read(7, RequestId::Int(2)).to_wire();
        assert_eq!(
            read,
            json!({"id": 2, "method": "config/read", "params": {"cwd": null, "includeLayers": false}})
        );
        let list = RpcRequest::model_provider_list(7, RequestId::Int(3)).to_wire();
        assert_eq!(
            list,
            json!({"id": 3, "method": "modelProvider/list", "params": {}})
        );
        // deadline 与其它 request 一致（30s）。
        assert_eq!(ClientMethod::ConfigRead.deadline(), Duration::from_secs(30));
        assert_eq!(
            ClientMethod::ModelProviderList.deadline(),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn shell_and_unknown_server_requests_are_denied_with_fixed_codes() {
        let shell = classify_server_request("command/exec", &json!({}));
        assert!(matches!(
            shell,
            Ok(ServerRequestClass::Denied(ProbeError::ShellDenied))
        ));
        let unknown = classify_server_request("mcpServer/elicitationRequest", &json!({}));
        assert!(matches!(
            unknown,
            Ok(ServerRequestClass::Denied(ProbeError::UnknownMethod))
        ));
        let malformed = classify_server_request("item/tool/call", &json!({"threadId": 1}));
        assert!(matches!(malformed, Err(ProbeError::MalformedFrame)));
    }

    #[test]
    fn initialize_with_experimental_api_declares_the_formal_capability() {
        let request = RpcRequest::initialize_with_experimental_api(
            7,
            RequestId::Int(1),
            "kaya-p0-probe",
            "3.3.2",
        );
        assert_eq!(
            request.to_wire(),
            json!({
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {"name": "kaya-p0-probe", "version": "3.3.2"},
                    "capabilities": {"experimentalApi": true}
                }
            })
        );
        // Task 2 握手路径 wire 逐字不变（无 capabilities 成员）。
        let plain = RpcRequest::initialize(7, RequestId::Int(1), "kaya-p0-probe", "3.3.2");
        assert_eq!(
            plain.to_wire(),
            json!({
                "id": 1,
                "method": "initialize",
                "params": {"clientInfo": {"name": "kaya-p0-probe", "version": "3.3.2"}}
            })
        );
    }

    #[test]
    fn thread_start_with_tools_has_the_exact_fixed_wire_shape() {
        let request = RpcRequest::thread_start_with_tools(7, RequestId::Int(4), "/tmp/p0-work");
        assert_eq!(
            request.to_wire(),
            json!({
                "id": 4,
                "method": "thread/start",
                "params": {
                    "cwd": "/tmp/p0-work",
                    "model": "kaya/qualification-fixture",
                    "modelProvider": "p0_fixture",
                    "allowProviderModelFallback": false,
                    "ephemeral": true,
                    "dynamicTools": [{
                        "type": "function",
                        "name": "kaya_probe_function",
                        "description": "P0 fixture echo",
                        "inputSchema": {"type": "object", "properties": {"word": {"type": "string"}}, "required": ["word"]}
                    }]
                }
            })
        );
    }

    fn valid_thread() -> Value {
        json!({
            "cliVersion": "0.169.0",
            "createdAt": 1,
            "cwd": "/tmp/p0-work",
            "ephemeral": true,
            "id": "thread-1",
            "modelProvider": "p0_fixture",
            "preview": "Synthetic question",
            "projectId": null,
            "sessionId": "session-1",
            "source": "appServer",
            "status": {"type": "idle"},
            "turns": [],
            "updatedAt": 2
        })
    }

    fn valid_turn() -> Value {
        json!({"id": "turn-1", "items": [], "status": "inProgress"})
    }

    fn valid_item(item_type: &str) -> Value {
        json!({"id": "item-1", "type": item_type})
    }

    #[test]
    fn thread_started_is_strictly_validated_and_projects_identity() {
        let identity = validate_thread_started(&json!({"thread": valid_thread()}))
            .expect("valid thread/started");
        assert_eq!(identity.thread_id, "thread-1");
        // 正式 schema 的 required 字段/类型缺一即 malformed；未知 status/source 也拒。
        let missing_required = |removed: &str| {
            let mut thread = valid_thread();
            thread.as_object_mut().unwrap().remove(removed);
            validate_thread_started(&json!({"thread": thread}))
        };
        for key in [
            "cliVersion",
            "createdAt",
            "cwd",
            "ephemeral",
            "id",
            "modelProvider",
            "preview",
            "sessionId",
            "source",
            "status",
            "turns",
            "updatedAt",
        ] {
            assert!(
                matches!(missing_required(key), Err(ProbeError::MalformedFrame)),
                "thread/started missing {key} must be malformed"
            );
        }
        let mut bad_status = valid_thread();
        bad_status["status"] = json!({"type": "paused"});
        assert!(matches!(
            validate_thread_started(&json!({"thread": bad_status})),
            Err(ProbeError::MalformedFrame)
        ));
        let mut bad_source = valid_thread();
        bad_source["source"] = json!("webchat");
        assert!(matches!(
            validate_thread_started(&json!({"thread": bad_source})),
            Err(ProbeError::MalformedFrame)
        ));
        let mut wrong_type = valid_thread();
        wrong_type["createdAt"] = json!("now");
        assert!(matches!(
            validate_thread_started(&json!({"thread": wrong_type})),
            Err(ProbeError::MalformedFrame)
        ));
        assert!(matches!(
            validate_thread_started(&json!({})),
            Err(ProbeError::MalformedFrame)
        ));
    }

    #[test]
    fn turn_started_and_completed_are_strictly_validated() {
        let started = validate_turn_started(&json!({"threadId": "thread-1", "turn": valid_turn()}))
            .expect("valid turn/started");
        assert_eq!(started.thread_id, "thread-1");
        assert_eq!(started.turn_id, "turn-1");

        let (completed, error_kind) =
            validate_turn_completed(&json!({"threadId": "thread-1", "turn": valid_turn()}))
                .expect("valid turn/completed");
        assert_eq!(completed.thread_id, "thread-1");
        assert_eq!(completed.turn_id, "turn-1");
        assert_eq!(error_kind, TurnErrorKind::Absent);

        let bad_cases = [
            json!({"turn": valid_turn()}),
            {
                let mut bad_status = valid_turn();
                bad_status["status"] = json!("paused");
                json!({"threadId": "thread-1", "turn": bad_status})
            },
            {
                let mut missing_items = valid_turn();
                missing_items.as_object_mut().unwrap().remove("items");
                json!({"threadId": "thread-1", "turn": missing_items})
            },
        ];
        for bad in bad_cases {
            assert!(matches!(
                validate_turn_started(&bad),
                Err(ProbeError::MalformedFrame)
            ));
            assert!(matches!(
                validate_turn_completed(&bad),
                Err(ProbeError::MalformedFrame)
            ));
        }
    }

    #[test]
    fn turn_error_and_completed_project_closed_zero_content_error_kind() {
        let cases = [
            (
                json!({"httpConnectionFailed": {"httpStatusCode": null}}),
                TurnErrorKind::TransportConnectNoHttp,
            ),
            (
                json!({"responseStreamConnectionFailed": {}}),
                TurnErrorKind::TransportConnectNoHttp,
            ),
            (
                json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
                TurnErrorKind::TransportHttpStatus(401),
            ),
            (
                json!({"httpConnectionFailed": {"httpStatusCode": 502}}),
                TurnErrorKind::TransportHttpStatus(502),
            ),
            (
                json!({"responseStreamConnectionFailed": {"httpStatusCode": 503}}),
                TurnErrorKind::TransportHttpStatus(503),
            ),
            (
                json!({"responseStreamDisconnected": {"httpStatusCode": null}}),
                TurnErrorKind::TransportDisconnected,
            ),
            (
                json!({"responseStreamDisconnected": {"httpStatusCode": 500}}),
                TurnErrorKind::TransportHttpStatus(500),
            ),
            (
                json!({"responseTooManyFailedAttempts": {}}),
                TurnErrorKind::TooManyFailedAttempts,
            ),
            (
                json!({"responseTooManyFailedAttempts": {"httpStatusCode": 429}}),
                TurnErrorKind::TransportHttpStatus(429),
            ),
            (json!("modelNotFound"), TurnErrorKind::LocalOrConfig),
            (json!("badRequest"), TurnErrorKind::LocalOrConfig),
            (json!("unauthorized"), TurnErrorKind::Unauthorized),
            (json!("sandboxError"), TurnErrorKind::LocalOrConfig),
            (
                json!({"activeTurnNotSteerable": {"turnKind": "regular"}}),
                TurnErrorKind::LocalOrConfig,
            ),
            (json!("other"), TurnErrorKind::Other),
            (json!("serverOverloaded"), TurnErrorKind::Other),
            (json!({"futureVariant": {"code": 1}}), TurnErrorKind::Other),
            (Value::Null, TurnErrorKind::Absent),
        ];

        for (info, expected) in cases {
            let err_params = json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "willRetry": true,
                "error": {
                    "message": "SECRET-DO-NOT-RETAIN",
                    "additionalDetails": "DETAIL-DO-NOT-RETAIN",
                    "codexErrorInfo": info,
                }
            });
            let (thread_id, turn_id, will_retry, kind) =
                validate_turn_error(&err_params).expect("valid error notification");
            assert_eq!(thread_id, "thread-1");
            assert_eq!(turn_id, "turn-1");
            assert!(will_retry);
            assert_eq!(kind, expected);
            assert!(!format!("{kind:?}").contains("SECRET-DO-NOT-RETAIN"));

            let completed_params = json!({
                "threadId": "thread-1",
                "turn": {
                    "id": "turn-1",
                    "items": [],
                    "status": "failed",
                    "error": {
                        "message": "SECRET-DO-NOT-RETAIN",
                        "codexErrorInfo": info,
                    }
                }
            });
            let (identity, completed_kind) =
                validate_turn_completed(&completed_params).expect("valid turn/completed");
            assert_eq!(identity.turn_id, "turn-1");
            assert_eq!(completed_kind, expected);
        }

        // 畸形 error / codexErrorInfo / httpStatusCode 必须 fail-closed。
        for bad_error in [
            json!("not-an-object"),
            json!({"codexErrorInfo": "other"}),
            json!({"message": "x", "additionalDetails": 123}),
            json!({"message": "x", "codexErrorInfo": 42}),
            json!({"message": "x", "codexErrorInfo": {"httpConnectionFailed": "bad"}}),
            json!({"message": "x", "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": "500"}}}),
            json!({"message": "x", "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 70000}}}),
            json!({"message": "x", "codexErrorInfo": {"activeTurnNotSteerable": {}}}),
        ] {
            let completed_params = json!({
                "threadId": "thread-1",
                "turn": {
                    "id": "turn-1",
                    "items": [],
                    "status": "failed",
                    "error": bad_error,
                }
            });
            assert!(
                matches!(
                    validate_turn_completed(&completed_params),
                    Err(ProbeError::MalformedFrame)
                ),
                "malformed turn.error must fail closed: {bad_error}"
            );
        }
    }

    #[test]
    fn item_started_and_completed_are_strictly_validated() {
        let started = validate_item_started(&json!({
            "item": valid_item("agentMessage"),
            "startedAtMs": 3,
            "threadId": "thread-1",
            "turnId": "turn-1"
        }))
        .expect("valid item/started");
        assert_eq!(started.item_id, "item-1");
        assert_eq!(started.item_type, "agentMessage");
        assert!(matches!(
            validate_item_started(&json!({
                "item": valid_item("unknownKind"),
                "startedAtMs": 3,
                "threadId": "thread-1",
                "turnId": "turn-1"
            })),
            Err(ProbeError::MalformedFrame)
        ));
        assert!(matches!(
            validate_item_started(&json!({
                "item": valid_item("agentMessage"),
                "threadId": "thread-1",
                "turnId": "turn-1"
            })),
            Err(ProbeError::MalformedFrame)
        ));
        let completed = validate_item_completed(&json!({
            "completedAtMs": 4,
            "item": valid_item("agentMessage"),
            "threadId": "thread-1",
            "turnId": "turn-1"
        }))
        .expect("valid item/completed");
        assert_eq!(completed.item_id, "item-1");
        assert!(matches!(
            validate_item_completed(&json!({
                "completedAtMs": "now",
                "item": valid_item("agentMessage"),
                "threadId": "thread-1",
                "turnId": "turn-1"
            })),
            Err(ProbeError::MalformedFrame)
        ));
        let with_tokens = validate_item_completed(&json!({
            "completedAtMs": 4,
            "contentTokenCount": 12,
            "item": valid_item("agentMessage"),
            "threadId": "thread-1",
            "turnId": "turn-1"
        }));
        assert!(with_tokens.is_ok());
    }

    #[test]
    fn thread_status_changed_is_strictly_validated() {
        let (thread_id, status) = validate_thread_status_changed(&json!({
            "threadId": "thread-1",
            "status": {"type": "active", "activeFlags": []}
        }))
        .expect("valid thread/status/changed");
        assert_eq!(thread_id, "thread-1");
        assert_eq!(status, "active");
        for bad in [
            json!({"status": {"type": "idle"}}),
            json!({"threadId": "thread-1"}),
            json!({"threadId": "thread-1", "status": {"type": "paused"}}),
            json!({"threadId": "thread-1", "status": {"type": "active"}}),
            json!({"threadId": 1, "status": {"type": "idle"}}),
        ] {
            assert!(
                matches!(
                    validate_thread_status_changed(&bad),
                    Err(ProbeError::MalformedFrame)
                ),
                "thread/status/changed malformed variant must be rejected: {bad}"
            );
        }
    }

    #[test]
    fn agent_message_delta_is_strictly_validated_and_redacts_debug() {
        let (identity, item_id, delta) = validate_agent_message_delta(&json!({
            "delta": "Synthetic answer",
            "itemId": "item-1",
            "threadId": "thread-1",
            "turnId": "turn-1"
        }))
        .expect("valid item/agentMessage/delta");
        assert_eq!(identity.thread_id, "thread-1");
        assert_eq!(identity.turn_id, "turn-1");
        assert_eq!(item_id, "item-1");
        assert_eq!(delta.0, "Synthetic answer");
        let debug = format!("{:?}", delta);
        assert!(
            !debug.contains("Synthetic answer"),
            "delta text must never enter Debug: {debug}"
        );
        assert!(matches!(
            validate_agent_message_delta(&json!({
                "itemId": "item-1",
                "threadId": "thread-1",
                "turnId": "turn-1"
            })),
            Err(ProbeError::MalformedFrame)
        ));
    }

    #[test]
    fn shell_tool_names_are_denied_and_function_tools_are_admitted() {
        let tool_call = |tool: &str, namespace: Option<&str>| {
            classify_server_request(
                "item/tool/call",
                &json!({
                    "arguments": {},
                    "callId": "c-1",
                    "namespace": namespace,
                    "threadId": "t-1",
                    "tool": tool,
                    "turnId": "u-1",
                }),
            )
        };
        assert!(matches!(
            tool_call("shell", None),
            Ok(ServerRequestClass::Denied(ProbeError::ShellDenied))
        ));
        assert!(matches!(
            tool_call("read_file", Some("shell")),
            Ok(ServerRequestClass::Denied(ProbeError::ShellDenied))
        ));
        assert!(matches!(
            tool_call("unknown_fn", Some("function")),
            Ok(ServerRequestClass::Denied(ProbeError::ToolNotAllowlisted))
        ));
        assert!(matches!(
            tool_call("kaya_probe_function", Some("function")),
            Ok(ServerRequestClass::ToolCall(_))
        ));
    }

    #[test]
    fn turn_error_classifies_boundary_checked_os_denial_without_false_positives() {
        let classify = |info: Value, message: &str, details: Option<&str>| {
            let params = json!({
                "threadId": "t-1",
                "turn": {
                    "id": "u-1",
                    "items": [],
                    "status": "failed",
                    "error": {
                        "message": message,
                        "additionalDetails": details,
                        "codexErrorInfo": info,
                    }
                }
            });
            validate_turn_completed(&params)
                .expect("valid turn/completed")
                .1
        };

        // 正向：httpConnectionFailed / responseStreamConnectionFailed 且无 httpStatusCode + 显式 OS 拒绝标记。
        for info in [
            json!({"httpConnectionFailed": {"httpStatusCode": null}}),
            json!({"responseStreamConnectionFailed": {}}),
        ] {
            for marker in [
                "tcp connect error: Operation not permitted (os error 1)",
                "connect failed: PERMISSION DENIED",
                "sandbox blocked socket (os error 1)",
                "sandbox blocked socket (OS ERROR 13)",
                "connect failed: EPERM",
                "connect failed: eacces while dialing",
            ] {
                let kind = classify(info.clone(), marker, None);
                assert_eq!(
                    kind,
                    TurnErrorKind::TransportConnectOsDenied,
                    "expected OS denial for message={marker:?}"
                );
                assert!(!format!("{kind:?}").contains(marker));

                // 标记仅在 additionalDetails 时同样命中。
                let via_details = classify(info.clone(), "connection failed", Some(marker));
                assert_eq!(
                    via_details,
                    TurnErrorKind::TransportConnectOsDenied,
                    "expected OS denial via additionalDetails={marker:?}"
                );
            }
        }

        // 负向：边界不符或一般连接错误必须保持 TransportConnectNoHttp（绝不误判为 OS 拒绝）。
        let no_http = json!({"httpConnectionFailed": {"httpStatusCode": null}});
        for non_denial in [
            "Connection refused (os error 61)",
            "connect failed (os error 10)",
            "connect failed (os error 130)",
            "failed with os error 131)",
            "foo_os error 1)",
            "epermanent failure",
            "reaccess denied",
            "my_eperm token",
            "dns error: failed to lookup address information",
            "timed out waiting for peer",
            "中文错误 (os error 10)",
        ] {
            assert_eq!(
                classify(no_http.clone(), non_denial, None),
                TurnErrorKind::TransportConnectNoHttp,
                "must stay TransportConnectNoHttp for message={non_denial:?}"
            );
        }

        // 负向：带 httpStatusCode 或非连接类 codexErrorInfo 即便文本含 Operation not permitted 也不得升格。
        assert_eq!(
            classify(
                json!({"httpConnectionFailed": {"httpStatusCode": 403}}),
                "Permission denied (os error 13)",
                None
            ),
            TurnErrorKind::TransportHttpStatus(403)
        );
        assert_eq!(
            classify(
                json!("sandboxError"),
                "Operation not permitted (os error 1)",
                None
            ),
            TurnErrorKind::LocalOrConfig
        );
        assert_eq!(
            classify(
                json!({"responseStreamDisconnected": {"httpStatusCode": null}}),
                "Operation not permitted (os error 1)",
                None
            ),
            TurnErrorKind::TransportDisconnected
        );
    }
}
