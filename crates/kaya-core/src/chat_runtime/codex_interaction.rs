//! 强类型原生 Codex 5 类交互请求/应答抽象、会话偏好与零内容 `Debug` 契约。

use std::collections::BTreeMap;
use std::fmt;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::chat_runtime::codex_protocol::RequestId;
use crate::chat_runtime::RuntimeError;
use crate::llm::turn_lifecycle::TurnIdentity;

pub const COMMAND_APPROVAL_METHOD: &str = "item/commandExecution/requestApproval";
pub const FILE_CHANGE_APPROVAL_METHOD: &str = "item/fileChange/requestApproval";
pub const PERMISSIONS_APPROVAL_METHOD: &str = "item/permissions/requestApproval";
pub const USER_INPUT_REQUEST_METHOD: &str = "item/tool/requestUserInput";
pub const MCP_ELICITATION_REQUEST_METHOD: &str = "mcpServer/elicitation/request";

/// Codex 原生会话权限档位（严格全序：`ReadOnly < AskWorkspace < AutoWorkspace < FullAccess`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexPermissionMode {
    ReadOnly,
    #[default]
    AskWorkspace,
    AutoWorkspace,
    FullAccess,
}

impl CodexPermissionMode {
    pub const fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::AskWorkspace => 1,
            Self::AutoWorkspace => 2,
            Self::FullAccess => 3,
        }
    }

    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

/// Codex 原生协作模式与推理强度。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexCollaborationMode {
    #[default]
    Default,
    Plan,
}

impl CodexCollaborationMode {
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Plan => "plan",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexReasoningEffort {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
}

impl CodexReasoningEffort {
    pub const fn as_wire(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
        }
    }
}

/// 单回合原生 Codex 偏好（默认 `AskWorkspace` / `Default` / `Auto` / 外部生态关闭）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct NativeTurnPreferences {
    #[serde(default)]
    pub permission_mode: CodexPermissionMode,
    #[serde(default)]
    pub collaboration_mode: CodexCollaborationMode,
    #[serde(default)]
    pub reasoning_effort: CodexReasoningEffort,
    #[serde(default)]
    pub allow_external_ecosystem: bool,
}

impl NativeTurnPreferences {
    /// 是否请求高于默认 `AskWorkspace` 的权限档位或开启外部生态（仅受信任的 `"main"` 桌面交互回合允许）。
    pub const fn requests_elevation(self) -> bool {
        self.permission_mode.rank() > CodexPermissionMode::AskWorkspace.rank()
            || self.allow_external_ecosystem
    }

    /// 供 `UntrustedIsolated` 回合在入口主动清洗提权偏好，避免前端默认开启外部生态时误报 `PermissionDenied`。
    pub const fn sanitized_for_untrusted(self) -> Self {
        Self {
            permission_mode: CodexPermissionMode::ReadOnly,
            collaboration_mode: self.collaboration_mode,
            reasoning_effort: self.reasoning_effort,
            allow_external_ecosystem: false,
        }
    }
}

/// 桌面 Chat 回合的 wire 显式分类（可选缺省字段，旧调用方缺省时 fail-closed 归入 `UntrustedIsolated`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopTurnKind {
    InteractiveUser,
    GrantResume,
    Scheduled,
    UntrustedIsolated,
}

/// 桌面 Chat 回合唯一闭式强类型分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DesktopTurnClass {
    InteractiveUser,
    GrantResume,
    Scheduled,
    UntrustedIsolated,
}

impl DesktopTurnClass {
    pub const fn is_trusted(self) -> bool {
        !matches!(self, Self::UntrustedIsolated)
    }

    pub const fn is_unattended(self) -> bool {
        matches!(self, Self::Scheduled)
    }
}

/// 解析桌面回合分类所需的全部信号（单一解析入口，杜绝调用方散落布尔组合）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopTurnClassInput<'a> {
    pub turn_kind: Option<DesktopTurnKind>,
    pub host_turn: bool,
    pub read_only_report: bool,
    pub has_queue_item_ids: bool,
    pub has_inline_optimize_attempt: bool,
    pub has_interaction_notice: bool,
    pub caller_window_label: Option<&'a str>,
}

/// 单一闭式桌面回合分类器（fail-closed）：
/// 凡消费不可信屏幕、未显式声明受信任 `GrantResume`/`Scheduled` 的 `host_turn`、
/// 或非 `"main"` 窗口发起的自动化回合，一律归入 `DesktopTurnClass::UntrustedIsolated`。
pub fn resolve_desktop_turn_class(input: &DesktopTurnClassInput<'_>) -> DesktopTurnClass {
    let is_main = input.caller_window_label == Some("main");
    if input.read_only_report
        || input.has_queue_item_ids
        || input.has_inline_optimize_attempt
        || input.has_interaction_notice
        || input.turn_kind == Some(DesktopTurnKind::UntrustedIsolated)
    {
        return DesktopTurnClass::UntrustedIsolated;
    }
    match input.turn_kind {
        Some(DesktopTurnKind::GrantResume) if is_main => DesktopTurnClass::GrantResume,
        Some(DesktopTurnKind::Scheduled) if is_main => DesktopTurnClass::Scheduled,
        Some(DesktopTurnKind::GrantResume | DesktopTurnKind::Scheduled) => {
            DesktopTurnClass::UntrustedIsolated
        }
        Some(DesktopTurnKind::InteractiveUser) | None => {
            if input.host_turn {
                DesktopTurnClass::UntrustedIsolated
            } else {
                DesktopTurnClass::InteractiveUser
            }
        }
        Some(DesktopTurnKind::UntrustedIsolated) => DesktopTurnClass::UntrustedIsolated,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

impl ApprovalDecision {
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "accept" => Some(Self::Accept),
            "acceptForSession" => Some(Self::AcceptForSession),
            "decline" => Some(Self::Decline),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionGrantScope {
    #[default]
    Turn,
    Session,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputOption {
    pub label: String,
    pub description: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub is_other: bool,
    pub is_secret: bool,
    pub options: Vec<UserInputOption>,
}

/// 5 类原生 Codex 交互负载（由 `NativeInteractionRequest::fmt` 统一做零内容脱敏 `Debug`）。
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum NativeInteractionKind {
    CommandExecutionApproval {
        approval_kind: String,
        approval_id: Option<String>,
        command: Option<String>,
        cwd: Option<String>,
        reason: Option<String>,
        additional_permissions: Option<Value>,
        network_approval_context: Option<Value>,
        available_decisions: Vec<ApprovalDecision>,
    },
    FileChangeApproval {
        reason: Option<String>,
        grant_root: Option<String>,
    },
    PermissionsApproval {
        cwd: String,
        reason: Option<String>,
        permissions: Value,
    },
    UserInput {
        is_blocking: bool,
        questions: Vec<UserInputQuestion>,
    },
    McpElicitation {
        server_name: String,
        mode: String,
        message: Option<String>,
        url: Option<String>,
        elicitation_id: Option<String>,
        title: Option<String>,
        description: Option<String>,
        challenge: Option<String>,
        requested_schema: Option<Value>,
    },
}

/// 5 类原生 Codex 入站交互请求（`Debug` 严格脱敏，不输出命令、路径、问题正文、权限或 URL）。
#[derive(Clone, PartialEq, Eq)]
pub struct NativeInteractionRequest {
    pub id: RequestId,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub item_id: Option<String>,
    pub kind: NativeInteractionKind,
}

impl fmt::Debug for NativeInteractionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeInteractionRequest")
            .field("kind", &self.kind_name())
            .field("id", &self.id)
            .field("thread_id", &self.thread_id)
            .field("turn_id", &self.turn_id)
            .finish()
    }
}

/// 5 类原生 Codex 交互的精确 wire 应答（`Debug` 严格脱敏，不输出用户输入、权限或表单正文）。
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeInteractionResponse {
    CommandExecution {
        decision: ApprovalDecision,
    },
    FileChange {
        decision: ApprovalDecision,
    },
    Permissions {
        permissions: Value,
        #[serde(default)]
        scope: PermissionGrantScope,
    },
    UserInput {
        answers: BTreeMap<String, Vec<String>>,
    },
    McpElicitation {
        action: ElicitationAction,
        #[serde(default)]
        content: Option<Value>,
    },
}

impl fmt::Debug for NativeInteractionResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CommandExecution { decision } => write!(f, "CommandExecution({decision:?})"),
            Self::FileChange { decision } => write!(f, "FileChange({decision:?})"),
            Self::Permissions { scope, .. } => write!(f, "Permissions(scope={scope:?})"),
            Self::UserInput { answers } => write!(f, "UserInput(count={})", answers.len()),
            Self::McpElicitation { action, content } => {
                write!(
                    f,
                    "McpElicitation({action:?}, content={})",
                    content.is_some()
                )
            }
        }
    }
}

impl NativeInteractionResponse {
    pub fn is_session_grant(&self) -> bool {
        match self {
            Self::CommandExecution { decision } | Self::FileChange { decision } => {
                *decision == ApprovalDecision::AcceptForSession
            }
            Self::Permissions { permissions, scope } => {
                *scope == PermissionGrantScope::Session
                    && permissions.as_object().is_some_and(|m| !m.is_empty())
            }
            Self::UserInput { .. } | Self::McpElicitation { .. } => false,
        }
    }

    pub fn to_wire(&self) -> Value {
        match self {
            Self::CommandExecution { decision } | Self::FileChange { decision } => {
                json!({ "decision": decision })
            }
            Self::Permissions { permissions, scope } => {
                json!({ "permissions": permissions, "scope": scope })
            }
            Self::UserInput { answers } => {
                let map: Map<String, Value> = answers
                    .iter()
                    .map(|(qid, vals)| (qid.clone(), json!({ "answers": vals })))
                    .collect();
                json!({ "answers": Value::Object(map) })
            }
            Self::McpElicitation { action, content } => {
                let mut map = Map::new();
                map.insert("action".into(), json!(action));
                if let Some(c) = content {
                    map.insert("content".into(), c.clone());
                }
                Value::Object(map)
            }
        }
    }
}

pub fn is_native_interaction_method(method: &str) -> bool {
    matches!(
        method,
        COMMAND_APPROVAL_METHOD
            | FILE_CHANGE_APPROVAL_METHOD
            | PERMISSIONS_APPROVAL_METHOD
            | USER_INPUT_REQUEST_METHOD
            | MCP_ELICITATION_REQUEST_METHOD
    )
}

impl NativeInteractionRequest {
    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            NativeInteractionKind::CommandExecutionApproval { .. } => "command_execution_approval",
            NativeInteractionKind::FileChangeApproval { .. } => "file_change_approval",
            NativeInteractionKind::PermissionsApproval { .. } => "permissions_approval",
            NativeInteractionKind::UserInput { .. } => "user_input",
            NativeInteractionKind::McpElicitation { .. } => "mcp_elicitation",
        }
    }

    pub fn decline_response(&self) -> NativeInteractionResponse {
        self.terminal_response(false)
    }

    pub fn cancel_response(&self) -> NativeInteractionResponse {
        self.terminal_response(true)
    }

    fn terminal_response(&self, cancel: bool) -> NativeInteractionResponse {
        let dec = if cancel {
            ApprovalDecision::Cancel
        } else {
            ApprovalDecision::Decline
        };
        let act = if cancel {
            ElicitationAction::Cancel
        } else {
            ElicitationAction::Decline
        };
        match &self.kind {
            NativeInteractionKind::CommandExecutionApproval { .. } => {
                NativeInteractionResponse::CommandExecution { decision: dec }
            }
            NativeInteractionKind::FileChangeApproval { .. } => {
                NativeInteractionResponse::FileChange { decision: dec }
            }
            NativeInteractionKind::PermissionsApproval { .. } => {
                NativeInteractionResponse::Permissions {
                    permissions: json!({}),
                    scope: PermissionGrantScope::Turn,
                }
            }
            NativeInteractionKind::UserInput { .. } => NativeInteractionResponse::UserInput {
                answers: BTreeMap::new(),
            },
            NativeInteractionKind::McpElicitation { .. } => {
                NativeInteractionResponse::McpElicitation {
                    action: act,
                    content: None,
                }
            }
        }
    }

    /// 按 v0.169.0 schema 严格校验 5 类原生交互请求；非本 5 类方法返回 `Ok(None)`。
    pub fn parse(method: &str, params: &Value) -> Result<Option<Self>, RuntimeError> {
        use ApprovalDecision::{Accept, AcceptForSession, Cancel, Decline};
        if !is_native_interaction_method(method) {
            return Ok(None);
        }
        let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
        let thread_id = req_str(obj, "threadId")?.to_owned();
        if method == MCP_ELICITATION_REQUEST_METHOD {
            return Self::parse_mcp(obj, thread_id).map(Some);
        }
        let (turn_id, item_id) = (
            Some(req_str(obj, "turnId")?.to_owned()),
            Some(req_str(obj, "itemId")?.to_owned()),
        );
        let kind = match method {
            COMMAND_APPROVAL_METHOD => {
                req_i64(obj, "startedAtMs")?;
                let approval_kind = match obj.get("kind") {
                    None => "command".to_owned(),
                    Some(Value::String(k))
                        if matches!(k.as_str(), "command" | "writeStdin" | "humanCommand") =>
                    {
                        k.clone()
                    }
                    Some(_) => return Err(RuntimeError::ProtocolError),
                };
                let is_human = approval_kind == "humanCommand";
                let available_decisions = match obj.get("availableDecisions") {
                    None | Some(Value::Null) if is_human => vec![Accept, Decline, Cancel],
                    None | Some(Value::Null) => vec![Accept, AcceptForSession, Decline, Cancel],
                    Some(Value::Array(arr)) => {
                        let mut decs = Vec::new();
                        for v in arr {
                            match v.as_str().and_then(ApprovalDecision::from_wire) {
                                Some(AcceptForSession) if is_human => {
                                    return Err(RuntimeError::ProtocolError);
                                }
                                Some(d) => decs.push(d),
                                None if is_human || !ok_command_decision_object(v) => {
                                    return Err(RuntimeError::ProtocolError);
                                }
                                None => {}
                            }
                        }
                        decs
                    }
                    Some(_) => return Err(RuntimeError::ProtocolError),
                };
                let additional_permissions =
                    opt_ok(obj, "additionalPermissions", ok_permission_profile)?;
                let network_approval_context =
                    opt_ok(obj, "networkApprovalContext", ok_network_context)?;
                NativeInteractionKind::CommandExecutionApproval {
                    approval_kind,
                    approval_id: opt_str(obj, "approvalId")?,
                    command: opt_str(obj, "command")?,
                    cwd: opt_str(obj, "cwd")?,
                    reason: opt_str(obj, "reason")?,
                    additional_permissions,
                    network_approval_context,
                    available_decisions,
                }
            }
            FILE_CHANGE_APPROVAL_METHOD => {
                req_i64(obj, "startedAtMs")?;
                NativeInteractionKind::FileChangeApproval {
                    reason: opt_str(obj, "reason")?,
                    grant_root: opt_str(obj, "grantRoot")?,
                }
            }
            PERMISSIONS_APPROVAL_METHOD => {
                req_i64(obj, "startedAtMs")?;
                let permissions = obj
                    .get("permissions")
                    .filter(|v| ok_permission_profile(v))
                    .ok_or(RuntimeError::ProtocolError)?;
                NativeInteractionKind::PermissionsApproval {
                    cwd: req_str(obj, "cwd")?.to_owned(),
                    reason: opt_str(obj, "reason")?,
                    permissions: permissions.clone(),
                }
            }
            USER_INPUT_REQUEST_METHOD => {
                let is_blocking = obj
                    .get("isBlocking")
                    .and_then(Value::as_bool)
                    .ok_or(RuntimeError::ProtocolError)?;
                let questions = obj
                    .get("questions")
                    .and_then(Value::as_array)
                    .ok_or(RuntimeError::ProtocolError)?
                    .iter()
                    .map(parse_user_input_question)
                    .collect::<Result<Vec<_>, _>>()?;
                NativeInteractionKind::UserInput {
                    is_blocking,
                    questions,
                }
            }
            _ => unreachable!(),
        };
        Ok(Some(Self {
            id: RequestId::Int(0),
            thread_id,
            turn_id,
            item_id,
            kind,
        }))
    }

    fn parse_mcp(obj: &Map<String, Value>, thread_id: String) -> Result<Self, RuntimeError> {
        let server_name = req_str(obj, "serverName")?.to_owned();
        let mode = req_str(obj, "mode")?.to_owned();
        let message = opt_str(obj, "message")?;
        let url = opt_str(obj, "url")?;
        let elicitation_id = opt_str(obj, "elicitationId")?;
        let title = opt_str(obj, "title")?;
        let description = opt_str(obj, "description")?;
        let challenge = opt_str(obj, "challenge")?;
        let requested_schema = obj.get("requestedSchema").cloned();
        let ok = match mode.as_str() {
            "form" => {
                message.is_some() && requested_schema.as_ref().is_some_and(ok_mcp_form_schema)
            }
            "openai/form" | "openaiForm" => message.is_some() && requested_schema.is_some(),
            "url" => message.is_some() && url.is_some() && elicitation_id.is_some(),
            "openai/userVerification" => {
                title.is_some() && description.is_some() && challenge.is_some()
            }
            _ => false,
        };
        if !ok {
            return Err(RuntimeError::ProtocolError);
        }
        Ok(Self {
            id: RequestId::Int(0),
            thread_id,
            turn_id: opt_str(obj, "turnId")?,
            item_id: None,
            kind: NativeInteractionKind::McpElicitation {
                server_name,
                mode,
                message,
                url,
                elicitation_id,
                title,
                description,
                challenge,
                requested_schema,
            },
        })
    }
}

fn req_str<'v>(obj: &'v Map<String, Value>, k: &str) -> Result<&'v str, RuntimeError> {
    obj.get(k)
        .and_then(Value::as_str)
        .ok_or(RuntimeError::ProtocolError)
}
fn req_i64(obj: &Map<String, Value>, k: &str) -> Result<i64, RuntimeError> {
    obj.get(k)
        .and_then(Value::as_i64)
        .ok_or(RuntimeError::ProtocolError)
}
fn opt_str(obj: &Map<String, Value>, k: &str) -> Result<Option<String>, RuntimeError> {
    match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(RuntimeError::ProtocolError),
    }
}
fn opt_ok(
    obj: &Map<String, Value>,
    k: &str,
    ok: fn(&Value) -> bool,
) -> Result<Option<Value>, RuntimeError> {
    match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) if ok(v) => Ok(Some(v.clone())),
        Some(_) => Err(RuntimeError::ProtocolError),
    }
}
fn ok_command_decision_object(v: &Value) -> bool {
    let Some((k, val)) = v
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.iter().next())
    else {
        return false;
    };
    let Some(in_m) = val.as_object() else {
        return false;
    };
    match k.as_str() {
        "acceptWithExecpolicyAmendment" => in_m
            .get("execpolicy_amendment")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().all(Value::is_string)),
        "applyNetworkPolicyAmendment" => in_m
            .get("network_policy_amendment")
            .and_then(Value::as_object)
            .is_some_and(|n| {
                n.get("host").is_some_and(Value::is_string)
                    && matches!(
                        n.get("action").and_then(Value::as_str),
                        Some("allow" | "deny")
                    )
            }),
        _ => false,
    }
}

fn is_str_arr(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}
fn is_const_opts(v: &Value) -> bool {
    v.as_array().is_some_and(|a| {
        a.iter().all(|o| {
            o.as_object().is_some_and(|m| {
                m.len() == 2
                    && m.get("const").is_some_and(Value::is_string)
                    && m.get("title").is_some_and(Value::is_string)
            })
        })
    })
}
fn is_opt_str(v: &Value) -> bool {
    v.is_null() || v.is_string()
}
fn ok_mcp_prim(v: &Value) -> bool {
    let Some(pm) = v.as_object() else {
        return false;
    };
    let Some(kind) = pm.get("type").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(kind, "boolean" | "number" | "integer" | "array" | "string")
        || (kind == "array" && !pm.contains_key("items"))
    {
        return false;
    }
    let str_sub = match kind {
        "string" if pm.contains_key("enum") => 1,
        "string" if pm.contains_key("oneOf") => 2,
        _ => 0,
    };
    pm.iter().all(|(k, val)| match (kind, k.as_str()) {
        (_, "type") => true,
        (_, "title" | "description") => is_opt_str(val),
        ("boolean", "default") => val.is_null() || val.is_boolean(),
        ("number" | "integer", "default" | "minimum" | "maximum") => {
            val.is_null() || val.is_number()
        }
        ("array", "default") => val.is_null() || is_str_arr(val),
        ("array", "minItems" | "maxItems") => val.is_null() || val.as_u64().is_some(),
        ("array", "items") => val.as_object().is_some_and(|im| {
            (im.len() == 2
                && im.get("type").and_then(Value::as_str) == Some("string")
                && im.get("enum").is_some_and(is_str_arr))
                || (im.len() == 1 && im.get("anyOf").is_some_and(is_const_opts))
        }),
        ("string", "default") => is_opt_str(val),
        ("string", "enum") if str_sub == 1 => is_str_arr(val),
        ("string", "enumNames") if str_sub == 1 => val.is_null() || is_str_arr(val),
        ("string", "oneOf") if str_sub == 2 => is_const_opts(val),
        ("string", "minLength" | "maxLength") if str_sub == 0 => {
            val.is_null() || val.as_u64().is_some_and(|n| n <= u32::MAX as u64)
        }
        ("string", "format") if str_sub == 0 => {
            val.is_null() || matches!(val.as_str(), Some("email" | "uri" | "date" | "date-time"))
        }
        _ => false,
    })
}
fn ok_mcp_form_schema(v: &Value) -> bool {
    v.as_object().is_some_and(|m| {
        m.get("type").and_then(Value::as_str) == Some("object")
            && m.get("properties")
                .and_then(Value::as_object)
                .is_some_and(|ps| ps.values().all(ok_mcp_prim))
            && m.iter().all(|(k, val)| match k.as_str() {
                "type" | "properties" => true,
                "$schema" => val.is_null() || val.is_string(),
                "required" => val.is_null() || is_str_arr(val),
                _ => false,
            })
    })
}

fn ok_network_context(v: &Value) -> bool {
    v.as_object().is_some_and(|m| {
        m.get("host").is_some_and(Value::is_string)
            && matches!(
                m.get("protocol").and_then(Value::as_str),
                Some("http" | "https" | "socks5Tcp" | "socks5Udp")
            )
    })
}
fn ok_fs_entry(e: &Value) -> bool {
    let opt_s = |m: &Map<String, Value>, k| m.get(k).is_none_or(|v| v.is_null() || v.is_string());
    e.as_object().is_some_and(|em| {
        matches!(
            em.get("access").and_then(Value::as_str),
            Some("read" | "write" | "deny")
        ) && em.get("path").and_then(Value::as_object).is_some_and(|p| {
            match p.get("type").and_then(Value::as_str) {
                Some("path") => p.get("path").is_some_and(Value::is_string),
                Some("glob_pattern") => p.get("pattern").is_some_and(Value::is_string),
                Some("special") => {
                    p.get("value").and_then(Value::as_object).is_some_and(|v| {
                        match v.get("kind").and_then(Value::as_str) {
                            Some("root" | "minimal" | "tmpdir" | "slash_tmp") => true,
                            Some("project_roots") => opt_s(v, "subpath"),
                            Some("unknown") => {
                                v.get("path").is_some_and(Value::is_string) && opt_s(v, "subpath")
                            }
                            _ => false,
                        }
                    })
                }
                _ => false,
            }
        })
    })
}
fn ok_permission_profile(v: &Value) -> bool {
    v.as_object().is_some_and(|m| {
        m.iter().all(|(k, val)| match (k.as_str(), val) {
            ("network" | "fileSystem", Value::Null) => true,
            ("network", Value::Object(net)) => net
                .iter()
                .all(|(nk, nv)| nk == "enabled" && (nv.is_null() || nv.is_boolean())),
            ("fileSystem", Value::Object(fs)) => fs.iter().all(|(fk, fv)| match fk.as_str() {
                "read" | "write" => {
                    fv.is_null()
                        || fv
                            .as_array()
                            .is_some_and(|a| a.iter().all(Value::is_string))
                }
                "globScanMaxDepth" => fv.is_null() || fv.as_u64().is_some_and(|n| n >= 1),
                "entries" => {
                    fv.is_null() || fv.as_array().is_some_and(|a| a.iter().all(ok_fs_entry))
                }
                _ => false,
            }),
            _ => false,
        })
    })
}

fn parse_user_input_question(item: &Value) -> Result<UserInputQuestion, RuntimeError> {
    let q = item.as_object().ok_or(RuntimeError::ProtocolError)?;
    let opt_bool = |k| match q.get(k) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(RuntimeError::ProtocolError),
    };
    let options = match q.get("options") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone()).map_err(|_| RuntimeError::ProtocolError)?,
    };
    Ok(UserInputQuestion {
        id: req_str(q, "id")?.to_owned(),
        header: req_str(q, "header")?.to_owned(),
        question: req_str(q, "question")?.to_owned(),
        is_other: opt_bool("isOther")?,
        is_secret: opt_bool("isSecret")?,
        options,
    })
}

/// 桌面壳层原生交互审批/提问代理抽象（绑定会话、发起窗口与回合身份）。
pub trait NativeInteractionBroker: Send + Sync {
    fn request(
        &self,
        conversation_id: String,
        window_label: Option<String>,
        turn_identity: Option<TurnIdentity>,
        request: NativeInteractionRequest,
    ) -> BoxFuture<'static, NativeInteractionResponse>;
}

#[cfg(test)]
#[path = "codex_interaction_test.rs"]
mod tests;
