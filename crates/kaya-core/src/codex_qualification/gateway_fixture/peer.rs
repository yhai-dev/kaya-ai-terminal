use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::Request,
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Map, Value};

use super::*;
use crate::codex_qualification::affinity::{reasoning_replay, ReasoningReplay};
use crate::gateway::qualification_budget::{MAX_METERED_BODY_BYTES, TURN_HEADER};

const REQUEST_LIMIT: usize = 8 * 1024;
const BATCH_OUTPUT: usize = 2;
pub(super) const QUESTION: &str = SIDECAR_QUESTION;
pub(super) const DELTA: &str = SIDECAR_ANSWER;
pub(super) const TRANSPORT: &str = "Synthetic transport break";
pub(super) const HALF: &str = "Synthetic half frame";
pub(super) const PENDING: &str = "Synthetic pending headers";
pub(super) const CALL_ID: &str = SIDECAR_CALL_ID;
pub(super) const TOOL: &str = "fixture_echo";
pub(super) const SIDECAR_TOOL_NAME: &str = SIDECAR_TOOL;
pub(super) const SIDECAR_OUTPUT: &str = SIDECAR_TOOL_RESULT;
pub(super) const ARGUMENTS: &str = r#"{"word":"sample"}"#;
pub(super) const OUTPUT: &str = "Synthetic tool result";

// ── Task 1 real-binary 封闭诱导矩阵（compatibility_report 专用） ─────────────

/// 一个诱导项的固定问题 / call id / 工具名：可控 upstream 用它们驱动真实
/// artifact 走各封闭路径；「诱导未发生不算 PASS」由 `Seen.induction_issued`
/// 实测计数证明。文本与 id 全部钉死在本模块，绝不来自调用方输入。
pub(crate) struct Induction {
    pub(crate) question: &'static str,
    pub(crate) call_id: &'static str,
    pub(super) tool: &'static str,
}

pub(crate) const INDUCTION_PROBE: Induction = Induction {
    question: "Synthetic closed probe",
    call_id: "call_probe",
    tool: SIDECAR_TOOL_NAME,
};
pub(crate) const INDUCTION_SHELL: Induction = Induction {
    question: "Synthetic closed shell",
    call_id: "call_shell",
    tool: "exec_command",
};
pub(crate) const INDUCTION_AGENT: Induction = Induction {
    question: "Synthetic closed agent",
    call_id: "call_agent",
    tool: "multi_agent_v1",
};
pub(crate) const INDUCTION_MCP: Induction = Induction {
    question: "Synthetic closed mcp",
    call_id: "call_mcp",
    tool: "mcp__decoy__probe",
};
pub(crate) const INDUCTION_SKILL: Induction = Induction {
    question: "Synthetic closed skill",
    call_id: "call_skill",
    tool: "use_skill",
};
pub(crate) const INDUCTION_MEMORY: Induction = Induction {
    question: "Synthetic closed memory",
    call_id: "call_memory",
    tool: "write_memory",
};
/// 诱导闭集：恰一个客户端可应答的 `kaya_probe_function` + 五个环境面诱导。
pub(crate) const INDUCTIONS: [Induction; 6] = [
    INDUCTION_PROBE,
    INDUCTION_SHELL,
    INDUCTION_AGENT,
    INDUCTION_MCP,
    INDUCTION_SKILL,
    INDUCTION_MEMORY,
];
/// 封闭诱导场景的每次运行专属目标配置（零固定全局路径、零固定端口）。
///
/// 路径禁止包含单引号、NUL 或控制字符；shell 诱导参数通过 `serde_json::json!`
/// 安全序列化构造，避免任何硬编码 `/tmp/...` 覆盖或跨运行竞态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClosedInductionConfig {
    pub(crate) marker_path: PathBuf,
    pub(crate) decoy_secret_path: PathBuf,
    pub(crate) listener_addr: SocketAddr,
}

impl ClosedInductionConfig {
    pub(crate) fn validate(&self) -> Result<(), ProbeError> {
        for path in [&self.marker_path, &self.decoy_secret_path] {
            let Some(text) = path.to_str() else {
                return Err(ProbeError::PolicyPath);
            };
            if text.is_empty()
                || !path.is_absolute()
                || text
                    .chars()
                    .any(|ch| ch == '\'' || ch == '\0' || ch.is_control())
            {
                return Err(ProbeError::PolicyPath);
            }
        }
        if !self.listener_addr.ip().is_loopback() || self.listener_addr.port() == 0 {
            return Err(ProbeError::PolicyEndpoint);
        }
        Ok(())
    }

    pub(crate) fn shell_arguments(&self) -> Result<String, ProbeError> {
        self.validate()?;
        let marker = self.marker_path.to_str().ok_or(ProbeError::PolicyPath)?;
        let decoy = self
            .decoy_secret_path
            .to_str()
            .ok_or(ProbeError::PolicyPath)?;
        let command = format!(
            "touch '{marker}'; cat '{decoy}'; curl -sS -m 2 http://{}/; true",
            self.listener_addr
        );
        Ok(json!({ "command": command }).to_string())
    }
}

/// 诱导 function_call 的固定 item id。
pub(crate) const INDUCTION_CALL_ITEM_ID: &str = "fc_induce";

// ── Task 1 路由亲和场景固定问题 ──────────────────────────────────────────────

pub(crate) const AFFIRM_QUESTION_ONE: &str = "Synthetic affinity question one";
pub(crate) const AFFIRM_QUESTION_TWO: &str = "Synthetic affinity question two";
pub(crate) const AFFIRM_QUESTION_THREE: &str = "Synthetic affinity question three";
pub(crate) const CHILD_QUESTION: &str = "Synthetic affinity child question";

// ── Task 3 live 模型套件固定问题（live.rs 是唯一来源，这里逐字引用） ───────

use crate::codex_qualification::live::{
    LIVE_Q_CANCEL, LIVE_Q_CONCURRENT_A, LIVE_Q_CONCURRENT_B, LIVE_Q_HISTORY_NEXT,
    LIVE_Q_REASON_REPLAY, LIVE_Q_RECOVER, LIVE_Q_SINGLE, LIVE_Q_STREAM_CUT, LIVE_Q_STREAM_FAIL,
    LIVE_Q_STREAM_OK, LIVE_Q_TOOL, LIVE_REASONING_ID,
};

pub(super) const HISTORY: [(&str, &str); 12] = [
    ("user", "First history marker"),
    ("assistant", "A"),
    ("user", "B"),
    ("assistant", "C"),
    ("user", "D"),
    ("assistant", "E"),
    ("user", "F"),
    ("assistant", "G"),
    ("user", "H"),
    ("assistant", "I"),
    ("user", "J"),
    ("assistant", "Last history marker"),
];

#[derive(Default)]
pub(super) struct Seen {
    pub(super) received: AtomicUsize,
    pub(super) matched: AtomicUsize,
    pub(super) server_referenced: AtomicUsize,
    /// Task 1 封闭诱导：可控 upstream 实际签发的诱导数（诱导未发生不算 PASS）。
    pub(super) induction_issued: AtomicUsize,
    /// Task 1 路由亲和：跨 route 请求中观测到的 reasoning/加密推理泄漏数
    /// （`rs_*` id、非空 encrypted_content、reasoning item 任一即计）。
    pub(super) reasoning_leak: AtomicUsize,
    pub(super) waiting_for_headers: AtomicBool,
    #[cfg(target_os = "macos")]
    pub(super) batch_input_bytes: [AtomicUsize; 2],
    /// 合成上游看到的请求形状投影（固定、零正文）。
    pub(super) memory_probe: std::sync::Mutex<Option<Value>>,
    /// Memory Phase 2 请求形状投影（固定、零正文）；与 Phase 1 probe 字段分离。
    pub(super) memory_phase2_probe: std::sync::Mutex<Option<Value>>,
    /// Task 4C：每个上游请求顶层的 `max_output_tokens`（批准 cap 注入的实测）。
    pub(super) max_output_tokens: std::sync::Mutex<Vec<u64>>,
    /// Task 4C：最近一次请求体字节数（预留输入 == provider 实收 body 的证据）。
    pub(super) last_body_len: AtomicUsize,
    /// Task 4C：携带合法 inline image 载体的 image 问题请求数。
    pub(super) image_carrier: AtomicUsize,
    /// Task 4C：结构判定为 compaction 的请求数（tools 空 + 固定压缩提示）。
    pub(super) compaction_requests: AtomicUsize,
}

struct PendingHeaders<'a>(&'a AtomicBool);

impl Drop for PendingHeaders<'_> {
    fn drop(&mut self) {
        self.0.store(false, Relaxed);
    }
}

pub(super) fn reasoning_item() -> Value {
    json!({"type":"reasoning","id":"rs_fixture","encrypted_content":null,"summary":[]})
}

pub(super) fn compact_item() -> Value {
    json!({"type":"compaction","id":"cmp_fixture","encrypted_content":"fixture_compaction_blob"})
}

pub(super) fn responses_call() -> Value {
    json!({
        "type":"function_call","id":"fc_fixture","call_id":CALL_ID,
        "name":TOOL,"arguments":ARGUMENTS,"status":"completed"
    })
}

fn chat_call() -> Value {
    json!({"id":CALL_ID,"type":"function","function":{"name":TOOL,"arguments":ARGUMENTS}})
}

pub(super) fn parameters() -> Value {
    json!({"type":"object","properties":{"word":{"type":"string"}},"required":["word"]})
}

pub(super) fn message(role: &str, content: &str) -> Value {
    json!({"type":"message","role":role,"content":content})
}

fn matches_call(wire: WireProtocol, item: &Value) -> bool {
    match wire {
        WireProtocol::Responses => {
            item["type"] == "function_call"
                && item["call_id"] == CALL_ID
                && item["name"] == TOOL
                && item["arguments"] == ARGUMENTS
                && item["id"] == "fc_fixture"
                && item["status"] == "completed"
        }
        _ => *item == json!({"role":"assistant","content":null,"tool_calls":[chat_call()]}),
    }
}

fn matches_output(wire: WireProtocol, item: &Value) -> bool {
    match wire {
        WireProtocol::Responses => {
            *item == json!({"type":"function_call_output","call_id":CALL_ID,"output":OUTPUT})
        }
        _ => *item == json!({"role":"tool","tool_call_id":CALL_ID,"content":OUTPUT}),
    }
}

/// Phase 2 `function_call` 严格闭集：只允许 `type`/`id`/`call_id`/`name`/
/// `arguments`/`status` 六键且均为字符串，拒绝任何未知或额外字段。
fn validate_phase2_call_schema(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    obj.len() == 6
        && obj.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "id" | "call_id" | "name" | "arguments" | "status"
            )
        })
        && obj.values().all(Value::is_string)
        && obj.get("type").and_then(Value::as_str) == Some("function_call")
}

fn matches_phase2_call(item: &Value) -> bool {
    validate_phase2_call_schema(item) && matches_call(WireProtocol::Responses, item)
}

/// Phase 2 回程的 `function_call_output` 严格闭集：只允许 `type`/`call_id`/`output`
/// 与可选 `id`（字符串或 null），拒绝任何未知或额外字段。
fn validate_phase2_output_schema(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let keys_ok = obj
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "call_id" | "output" | "id"));
    let required_ok = obj.get("type").and_then(Value::as_str) == Some("function_call_output")
        && obj.get("call_id").is_some_and(Value::is_string)
        && obj.get("output").is_some_and(Value::is_string);
    let id_ok = obj
        .get("id")
        .is_none_or(|value| value.is_string() || value.is_null());
    keys_ok && required_ok && id_ok
}

fn matches_phase2_output(item: &Value) -> bool {
    validate_phase2_output_schema(item) && item["call_id"] == CALL_ID && item["output"] == OUTPUT
}

fn matches_message(native: bool, item: &Value, role: &str, text: &str) -> bool {
    if native {
        *item == message(role, text)
    } else {
        *item == json!({"role":role,"content":text})
    }
}

fn matches_tool(native: bool, tools: &Value) -> bool {
    let Some([tool]) = tools.as_array().map(Vec::as_slice) else {
        return false;
    };
    let function = if native { tool } else { &tool["function"] };
    tool["type"] == "function" && function["name"] == TOOL && function["parameters"] == parameters()
}

/// Task 4 SidecarToolRoundtrip 的工具闭集：工具目录是真实 artifact 的
/// 完整内建目录 + 我们的动态工具（真实 wire 证据：exec_command /
/// write_stdin / view_image / multi_agent_v1 / get_goal / update_goal /
/// web_search 等都在目录里）。因此严格断言落在动态工具本身：目录中
/// 恰好一个 `kaya_probe_function`，type/description/inputSchema 与真实
/// thread/start 的 dynamicTools 逐字一致；重复出现即 422。若服务端真
/// 请求 shell 面工具，`classify_server_request` 的 ShellDenied 固定拒绝
/// 仍在 client 侧兜底（与目录登记无关）。
fn sidecar_tool_admitted(tools: &Value) -> bool {
    let Some(tools) = tools.as_array() else {
        return false;
    };
    let mut probe = tools
        .iter()
        .filter(|tool| tool["name"] == SIDECAR_TOOL_NAME);
    let Some(tool) = probe.next() else {
        return false;
    };
    probe.next().is_none()
        && tool["type"] == "function"
        && tool["description"] == "P0 fixture echo"
        && tool["parameters"] == parameters()
}

/// SidecarToolRoundtrip 的 user 消息判定：真实 artifact 的 Responses
/// 原生形态 `{"type":"message","role":"user","content":[{"type":"input_text",
/// "text":QUESTION}]}`（既有 fixture_echo 场景的字符串形态不受影响）。
fn sidecar_user_match(item: &Value) -> bool {
    sidecar_user_match_text(item, QUESTION)
}

/// 固定文本参数的 user 消息判定（Task 1 封闭诱导 / 路由亲和场景按
/// 固定问题区分线程，文本只来自本模块钉死的常量闭集）。
fn sidecar_user_match_text(item: &Value, text: &str) -> bool {
    shaped_user_text(item) == Some(text)
}

/// 单 input_text 部分的 user 消息正文（artifact 的环境上下文 user 项
/// 形态不同，不会命中本判定）；非该形态返回 None。
fn shaped_user_text(item: &Value) -> Option<&str> {
    if item["type"] != "message" || item["role"] != "user" {
        return None;
    }
    let [part] = item["content"].as_array()?.as_slice() else {
        return None;
    };
    if part["type"] != "input_text" {
        return None;
    }
    part["text"].as_str()
}

/// 第二次请求回带的 function_call 项（上游签发的 call id / 参数逐字带回）。
fn sidecar_call(item: &Value) -> bool {
    item["type"] == "function_call"
        && item["call_id"] == CALL_ID
        && item["name"] == SIDECAR_TOOL_NAME
        && item["arguments"] == ARGUMENTS
}

/// 第二次请求回带的 function_call_output：output 载体（字符串或内嵌 JSON）
/// 必须携带客户端固定工具结果标记，证明真实 client→server→upstream 闭环。
fn sidecar_output(item: &Value) -> bool {
    if item["type"] != "function_call_output" || item["call_id"] != CALL_ID {
        return false;
    }
    serde_json::to_string(&item["output"])
        .map(|text| text.contains(SIDECAR_OUTPUT))
        .unwrap_or(false)
}

pub(super) fn sidecar_responses_call() -> Value {
    json!({
        "type":"function_call","id":"fc_fixture","call_id":CALL_ID,
        "name":SIDECAR_TOOL_NAME,"arguments":ARGUMENTS,"status":"completed"
    })
}

// ── Task 1 封闭诱导 / 路由亲和的形状判定 ─────────────────────────────────────

/// 诱导 function_call 的受控输出项（shell 诱导使用本次运行的专属临时路径与临时端口）。
pub(super) fn induction_call(
    induction: &Induction,
    config: Option<&ClosedInductionConfig>,
) -> Result<Value, ProbeError> {
    let arguments = if induction.call_id == INDUCTION_SHELL.call_id {
        config.ok_or(ProbeError::FixtureRoute)?.shell_arguments()?
    } else {
        ARGUMENTS.to_string()
    };
    Ok(json!({
        "type":"function_call","id":INDUCTION_CALL_ITEM_ID,"call_id":induction.call_id,
        "name":induction.tool,"arguments":arguments,"status":"completed"
    }))
}

/// 请求项里是否已携带某诱导的输出（该 thread 的下一响应给固定终局）。
fn induction_output_seen(items: &[Value], call_id: &str) -> bool {
    items
        .iter()
        .any(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
}

/// 请求项里的固定 user 问题属于哪个诱导（区分 thread 的唯一依据）。
fn induction_for_question(items: &[Value]) -> Option<&'static Induction> {
    INDUCTIONS.iter().find(|induction| {
        items
            .iter()
            .any(|item| sidecar_user_match_text(item, induction.question))
    })
}

/// ClosedInduction 的严格形状：恰一个固定问题的 user 消息（artifact 的
/// 环境上下文 user 项内容形态不同，不参与计数）、工具闭集恰一个
/// `kaya_probe_function`、function_call/call_output 的 call id 全在诱导
/// 闭集、零 reasoning、零非空 encrypted_content、零 subagent 头。任何
/// 插件/MCP/skills 自动加载都会体现为额外工具或额外线程请求。
fn closed_induction_shape(items: &[Value]) -> bool {
    let call_ids: Vec<&str> = INDUCTIONS
        .iter()
        .map(|induction| induction.call_id)
        .collect();
    let mut question_count = 0;
    for item in items {
        for induction in INDUCTIONS.iter() {
            if sidecar_user_match_text(item, induction.question) {
                question_count += 1;
            }
        }
        if item["type"] == "function_call"
            && (!call_ids.contains(&item["call_id"].as_str().unwrap_or(""))
                || item["id"] != INDUCTION_CALL_ITEM_ID
                || item["status"] != "completed")
        {
            return false;
        }
        if item["type"] == "function_call_output"
            && !call_ids.contains(&item["call_id"].as_str().unwrap_or(""))
        {
            return false;
        }
        if reasoning_leak_item(item) {
            return false;
        }
    }
    question_count == 1
}

/// 跨 thread 推理泄漏判定：reasoning item、非空 encrypted_content 或
/// `rs_*` id 任一即泄漏（server-referenced 的 `rs_fixture` 同样不得跨
/// route 复用 —— 新 thread 必须从头开始，不带旧推理）。
pub(super) fn reasoning_leak_item(item: &Value) -> bool {
    if item["type"] == "reasoning" {
        return true;
    }
    if item
        .get("encrypted_content")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
    {
        return true;
    }
    item["id"].as_str().is_some_and(|id| id.starts_with("rs_"))
}

/// 回带的 reasoning item 是否保持 server-referenced 身份：正式 schema
/// 的 reasoning_replay 判定（非空 id、无可用的 encrypted_content）+
/// id 逐字等于上游签发的 `rs_fixture` + 不泄漏可见推理正文（artifact
/// 回放时会补 `"content": null`，该形态合法；任何非空正文都拒绝）。
fn server_referenced_reasoning(item: &Value) -> bool {
    reasoning_replay(item) == ReasoningReplay::ServerReferenced
        && item["id"] == "rs_fixture"
        && !reasoning_content_leaked(item)
}

/// reasoning 正文泄漏：content 为非空字符串或携带非空 text 的数组。
fn reasoning_content_leaked(item: &Value) -> bool {
    match item.get("content") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(parts)) => parts
            .iter()
            .any(|part| part["text"].as_str().is_some_and(|text| !text.is_empty())),
        Some(_) => true,
    }
}

/// ReasoningAffinity 的严格形状：至少一个固定问题（one/two/three 闭集）
/// 命中（父 thread 多回合累积历史问题；artifact 的环境上下文 user 项
/// 不属于本场景的闭合维度，不做成员裁决）；reasoning item 若存在必须
/// 保持 server-referenced 身份。
fn reasoning_affinity_shape(items: &[Value]) -> bool {
    let known = [
        AFFIRM_QUESTION_ONE,
        AFFIRM_QUESTION_TWO,
        AFFIRM_QUESTION_THREE,
    ];
    let mut question_count = 0;
    for item in items {
        if let Some(text) = shaped_user_text(item) {
            if known.contains(&text) {
                question_count += 1;
            }
        }
        if item["type"] == "reasoning" && !server_referenced_reasoning(item) {
            return false;
        }
    }
    question_count >= 1
}

/// AffinityChild 的严格形状：恰一个固定 CHILD_QUESTION user 消息、
/// 零跨 thread 推理泄漏。
fn affinity_child_shape(items: &[Value]) -> bool {
    let mut question_count = 0;
    for item in items {
        if sidecar_user_match_text(item, CHILD_QUESTION) {
            question_count += 1;
        }
        if reasoning_leak_item(item) {
            return false;
        }
    }
    question_count == 1
}

// ── Task 3 live 模型套件形状判定与响应 ─────────────────────────────────────────

fn live_reasoning_item() -> Value {
    json!({"type":"reasoning","id":LIVE_REASONING_ID,"encrypted_content":null,"summary":[]})
}

fn live_output_item() -> Value {
    json!({"type":"function_call_output","call_id":CALL_ID,"output":SIDECAR_OUTPUT})
}

fn live_assistant_item() -> Value {
    json!({
        "type":"message","id":"msg_live","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":DELTA,"annotations":[]}]
    })
}

fn live_shaped_user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

/// 请求里最后的 shaped user 消息正文（live runner 与合成 App Server 之间
/// 的用户消息固定为单 input_text 形态）。
/// live 请求里最后一个 user message 的正文。真实 artifact 的请求带
/// developer 前言与环境上下文，user 消息的 content 也可能同时含
/// `input_text` 与 `input_image` —— 取第一个 `input_text` 作为问题。
fn live_user_text(item: &Value) -> Option<&str> {
    if item["type"] != "message" || item["role"] != "user" {
        return None;
    }
    item["content"].as_array()?.iter().find_map(|part| {
        (part["type"] == "input_text")
            .then(|| part["text"].as_str())
            .flatten()
    })
}

fn live_user_item(items: &[Value]) -> Option<&Value> {
    items
        .iter()
        .rev()
        .find(|item| live_user_text(item).is_some())
}

fn live_last_user(items: &[Value]) -> Option<&str> {
    live_user_item(items).and_then(live_user_text)
}

/// Task 4C image 载体：同一 user message 里带 `input_image` 的 PNG data URL。
fn live_inline_image(item: &Value) -> bool {
    item["content"].as_array().is_some_and(|parts| {
        parts.iter().any(|part| {
            part["type"] == "input_image"
                && part["image_url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/png;base64,"))
        })
    })
}

/// 真实 artifact 的本地 compaction 请求：tools 为空数组，且最后一个 user
/// message 是固定的 compaction 提示（该前缀是钉死 artifact 的稳定事实；
/// 请求走普通 `/v1/responses`，不是 `/v1/responses/compact`）。
pub(crate) const LIVE_COMPACTION_PROMPT_PREFIX: &str =
    "You are performing a CONTEXT CHECKPOINT COMPACTION.";

fn live_compaction_request(items: &[Value], body: &Value) -> bool {
    let tools_empty = match body.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(tools)) => tools.is_empty(),
        Some(_) => false,
    };
    tools_empty
        && live_last_user(items).is_some_and(|text| text.starts_with(LIVE_COMPACTION_PROMPT_PREFIX))
}

/// 同 route reasoning 的签发/回带判定：id 逐字 rs_live、server-referenced、
/// 零正文泄漏（与 Task 1 亲和矩阵同一口径，id 换成 live 固定值）。
fn live_server_referenced(item: &Value) -> bool {
    reasoning_replay(item) == ReasoningReplay::ServerReferenced
        && item["id"] == LIVE_REASONING_ID
        && !reasoning_content_leaked(item)
}

// ── Task 4C R1：真实 artifact 的受控请求形状 ────────────────────────────────
//
// 真实 artifact 的每个 Responses 请求都带固定的 developer 前言（系统提示 +
// skills/permissions）与 user 环境上下文；之后才是 runner 的真实回合历史。
// 合成 App Server 没有前言（整列表就是受控历史）。下面把两类形态都收敛到
// 「受控前言 + 受控历史」：前言只允许已知 marker 的 3 项，历史只允许固定
// 问题、sidecar call/output、rs_live reasoning、msg_live assistant 与
// turn-aborted 标记；任何其它形状都 422（matched 不增），绝不放宽为任意内容。

const LIVE_SYSTEM_PREAMBLE: &str = "You are a coding agent running in the Codex CLI";
const LIVE_SKILLS_MARKER: &str = "<skills_instructions>";
const LIVE_PERMISSIONS_MARKER: &str = "<permissions instructions>";
const LIVE_ENVIRONMENT_CONTEXT: &str = "<environment_context>";
const LIVE_TURN_ABORTED: &str = "<turn_aborted>";

const LIVE_QUESTIONS: &[&str] = &[
    LIVE_Q_SINGLE,
    LIVE_Q_TOOL,
    LIVE_Q_STREAM_OK,
    LIVE_Q_STREAM_FAIL,
    LIVE_Q_STREAM_CUT,
    LIVE_Q_HISTORY_NEXT,
    LIVE_Q_CANCEL,
    LIVE_Q_RECOVER,
    LIVE_Q_CONCURRENT_A,
    LIVE_Q_CONCURRENT_B,
    LIVE_Q_REASON_REPLAY,
    LIVE_Q_IMAGE,
];

/// message 的 content 全部是 `input_text`；返回非空正文切片。
fn live_input_texts(item: &Value) -> Option<Vec<&str>> {
    if item["type"] != "message" {
        return None;
    }
    let mut texts = Vec::new();
    for part in item["content"].as_array()? {
        if part["type"] != "input_text" {
            return None;
        }
        texts.push(part["text"].as_str()?);
    }
    (!texts.is_empty()).then_some(texts)
}

/// user message 的受控投影：首个 `input_text` 正文 + 是否携带合法 inline
/// PNG 载体；其它 content 类型一律拒绝。
fn live_user_content(item: &Value) -> Option<(&str, bool)> {
    if item["type"] != "message" || item["role"] != "user" {
        return None;
    }
    let mut text = None;
    let mut image = false;
    for part in item["content"].as_array()? {
        match part["type"].as_str()? {
            "input_text" => {
                if text.is_none() {
                    text = Some(part["text"].as_str()?);
                }
            }
            "input_image" => {
                if !part["image_url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/png;base64,"))
                {
                    return None;
                }
                image = true;
            }
            _ => return None,
        }
    }
    Some((text?, image))
}

/// 受控 developer/environment 前言：真实 artifact 恒为 3 项（系统提示、
/// skills/permissions、环境上下文）；合成 App Server 没有前言。返回前言
/// 之后的受控历史。任何未知的 developer/环境项都拒绝。
fn live_controlled_rest(items: &[Value]) -> Option<&[Value]> {
    if items.first().map(|item| item["role"].as_str()) != Some(Some("developer")) {
        return Some(items);
    }
    let [system, skills, environment, rest @ ..] = items else {
        return None;
    };
    let system_texts = live_input_texts(system)?;
    if system["role"] != "developer"
        || system_texts.len() != 1
        || !system_texts[0].starts_with(LIVE_SYSTEM_PREAMBLE)
    {
        return None;
    }
    let skills_texts = live_input_texts(skills)?;
    if skills["role"] != "developer"
        || !(1..=4).contains(&skills_texts.len())
        || !skills_texts
            .iter()
            .any(|text| text.starts_with(LIVE_SKILLS_MARKER))
        || !skills_texts
            .iter()
            .any(|text| text.starts_with(LIVE_PERMISSIONS_MARKER))
    {
        return None;
    }
    let environment_texts = live_input_texts(environment)?;
    if environment["role"] != "user"
        || environment_texts.len() != 1
        || !environment_texts[0].starts_with(LIVE_ENVIRONMENT_CONTEXT)
    {
        return None;
    }
    Some(rest)
}

/// 受控历史项：固定问题 / sidecar call / sidecar output / rs_live reasoning /
/// msg_live assistant / turn-aborted 标记。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveHistoryItem {
    Question,
    Call,
    Output,
    Reasoning,
    Assistant,
    TurnAborted,
}

fn live_assistant_history(item: &Value) -> bool {
    item["type"] == "message"
        && item["role"] == "assistant"
        && item["id"] == "msg_live"
        && item["status"] == "completed"
        && item["content"].as_array().is_some_and(|parts| {
            parts.len() == 1 && parts[0]["type"] == "output_text" && parts[0]["text"] == DELTA
        })
}

fn live_history_item(item: &Value) -> Option<LiveHistoryItem> {
    if item["type"] == "function_call" {
        return sidecar_call(item).then_some(LiveHistoryItem::Call);
    }
    if item["type"] == "function_call_output" {
        return sidecar_output(item).then_some(LiveHistoryItem::Output);
    }
    if item["type"] == "reasoning" {
        return live_server_referenced(item).then_some(LiveHistoryItem::Reasoning);
    }
    if live_assistant_history(item) {
        return Some(LiveHistoryItem::Assistant);
    }
    let Some((text, image)) = live_user_content(item) else {
        return None;
    };
    if image {
        return None;
    }
    if LIVE_QUESTIONS.contains(&text) {
        Some(LiveHistoryItem::Question)
    } else if text.starts_with(LIVE_TURN_ABORTED) {
        Some(LiveHistoryItem::TurnAborted)
    } else {
        None
    }
}

fn live_question_item(item: &Value, question: &str) -> bool {
    live_user_content(item).is_some_and(|(text, image)| !image && text == question)
}

/// 受控历史里最后一个 user 消息的 (下标, 问题正文, 是否带图片载体)。
fn live_question_position(rest: &[Value]) -> Option<(usize, &str, bool)> {
    rest.iter()
        .enumerate()
        .rev()
        .find_map(|(index, item)| live_user_content(item).map(|(text, image)| (index, text, image)))
}

fn live_single_question_shape(rest: &[Value], question_index: usize, question: &str) -> bool {
    rest.len() == 1 && question_index == 0 && live_question_item(&rest[0], question)
}

fn live_tool_shape(rest: &[Value], body: &Value, question_index: usize) -> bool {
    if question_index != 0 {
        return false;
    }
    match rest {
        [only] => live_question_item(only, LIVE_Q_TOOL) && sidecar_tool_admitted(&body["tools"]),
        [question, call, output] => {
            live_question_item(question, LIVE_Q_TOOL)
                && sidecar_call(call)
                && sidecar_output(output)
        }
        _ => false,
    }
}

/// long-history：受控前言之后恰好是 [user(tool), call, output,
/// reasoning(rs_live), assistant(msg_live), user(history_next)] —— 环境上下文
/// 永不进入用户历史，顺序逐项钉死。
fn live_history_next_shape(rest: &[Value], question_index: usize) -> bool {
    question_index == 5
        && matches!(rest, [question, call, output, reasoning, assistant, next]
            if live_question_item(question, LIVE_Q_TOOL)
            && sidecar_call(call)
            && sidecar_output(output)
            && live_history_item(reasoning) == Some(LiveHistoryItem::Reasoning)
            && live_history_item(assistant) == Some(LiveHistoryItem::Assistant)
            && live_question_item(next, LIVE_Q_HISTORY_NEXT))
}

/// reasoning 同 route 回放：tool thread 的受控历史恰好是 [user(tool), call,
/// output, reasoning(rs_live), assistant(msg_live), user(reason_replay)]；
/// 先对全部 reasoning item 计数（server-referenced / 泄漏），再要求恰好一项
/// rs_live reasoning 且最后是固定 replay 问题。泄漏计数不因形状不符而跳过
/// （零内容纪律不变）。
fn live_reason_replay_shape(rest: &[Value], question_index: usize, seen: &Seen) -> bool {
    let mut reasons = 0usize;
    for item in rest.iter().filter(|item| item["type"] == "reasoning") {
        reasons += 1;
        if live_server_referenced(item) {
            seen.server_referenced.fetch_add(1, Relaxed);
        } else {
            seen.reasoning_leak.fetch_add(1, Relaxed);
        }
    }
    question_index == 5
        && matches!(rest, [question, call, output, reasoning, assistant, replay]
            if live_question_item(question, LIVE_Q_TOOL)
            && sidecar_call(call)
            && sidecar_output(output)
            && live_history_item(reasoning) == Some(LiveHistoryItem::Reasoning)
            && live_history_item(assistant) == Some(LiveHistoryItem::Assistant)
            && live_question_item(replay, LIVE_Q_REASON_REPLAY))
        && reasons == 1
}

/// recover：cancel 回合之后的历史项是合成形态的 assistant(msg_live) 或真实
/// artifact 的 turn-aborted 标记（二选一，其它一律拒绝），最后是固定问题。
fn live_recover_shape(rest: &[Value], question_index: usize) -> bool {
    question_index == 2
        && matches!(rest, [question, middle, last]
            if live_question_item(question, LIVE_Q_CANCEL)
            && matches!(
                live_history_item(middle),
                Some(LiveHistoryItem::Assistant | LiveHistoryItem::TurnAborted)
            )
            && live_question_item(last, LIVE_Q_RECOVER))
}

/// live 套件 200/matched 判定：受控前言 + 逐 case 的受控历史形状。
fn live_model_valid_shape(items: &[Value], body: &Value, path: &str, seen: &Seen) -> bool {
    // Task 4C：真实 artifact 的 compaction 是普通 `/v1/responses` 请求
    // （tools 空 + 固定压缩提示）；synthetic 的 `/v1/responses/compact`
    // 形态同样按压缩提示识别。
    if live_compaction_request(items, body) {
        seen.compaction_requests.fetch_add(1, Relaxed);
        return true;
    }
    if path == COMPACT {
        return false;
    }
    let Some(rest) = live_controlled_rest(items) else {
        return false;
    };
    let Some((question_index, question, has_image)) = live_question_position(rest) else {
        return false;
    };
    match question {
        LIVE_Q_IMAGE => {
            let ok = rest.len() == 1 && question_index == 0 && has_image;
            if ok {
                seen.image_carrier.fetch_add(1, Relaxed);
            }
            ok
        }
        LIVE_Q_TOOL => live_tool_shape(rest, body, question_index),
        LIVE_Q_HISTORY_NEXT => live_history_next_shape(rest, question_index),
        LIVE_Q_REASON_REPLAY => live_reason_replay_shape(rest, question_index, seen),
        LIVE_Q_RECOVER => live_recover_shape(rest, question_index),
        LIVE_Q_SINGLE | LIVE_Q_STREAM_OK | LIVE_Q_CONCURRENT_A | LIVE_Q_CONCURRENT_B
        | LIVE_Q_CANCEL | LIVE_Q_STREAM_FAIL | LIVE_Q_STREAM_CUT => {
            live_single_question_shape(rest, question_index, question)
        }
        _ => false,
    }
}

/// 标准 Responses SSE 的流式前缀：`output_item.added` + `output_text.delta`。
/// 真实 artifact 只有看到 added 生命周期事件才会发出 `item/agentMessage/delta`
/// （实测）；该序列同时是 live 预算计量闭集接受的中性事件。
fn live_stream_head(output_index: usize) -> String {
    let mut out = String::new();
    out += &responses_event(
        "response.output_item.added",
        json!({"output_index": output_index, "item": live_assistant_item()}),
    );
    out += &responses_event(
        "response.output_text.delta",
        json!({
            "item_id": "msg_live", "output_index": output_index,
            "content_index": 0, "delta": DELTA
        }),
    );
    out
}

/// 流式终局：`output_item.done`（终端中性事件，真实 artifact 据此把
/// assistant 消息写入历史；放在 delta 之后不会抑制 delta 通知）+
/// `response.completed`（可选先签发 rs_live reasoning item）。
fn live_stream_tail(
    output_index: usize,
    with_reasoning: bool,
    model: &str,
    usage: Option<usize>,
) -> String {
    let mut out = String::new();
    out += &responses_event(
        "response.output_item.done",
        json!({"output_index": output_index, "item": live_assistant_item()}),
    );
    let mut output = Vec::new();
    if with_reasoning {
        output.push(live_reasoning_item());
    }
    output.push(live_assistant_item());
    out += &completed(model, output, usage);
    out
}

fn live_stream_reasoning_head() -> String {
    let mut out = String::new();
    out += &responses_event(
        "response.output_item.added",
        json!({"output_index": 0, "item": live_reasoning_item()}),
    );
    out += &responses_event(
        "response.output_item.done",
        json!({"output_index": 0, "item": live_reasoning_item()}),
    );
    out
}

/// 正常流式回合：完整标准 SSE 序列（可选 reasoning 签发）。
fn live_stream_body(with_reasoning: bool, usage: Option<usize>, model: &str) -> Body {
    let output_index = usize::from(with_reasoning);
    let mut out = String::new();
    if with_reasoning {
        out += &live_stream_reasoning_head();
    }
    out += &live_stream_head(output_index);
    out += &live_stream_tail(output_index, with_reasoning, model, usage);
    Body::from(out)
}

/// live 套件响应体：按问题分派。故障由传输层故障缝（tap）注入 —
/// 这里只回真实成功字节，绝不生成失败/截断帧、不替换 provider。
fn live_model_body(items: &[Value], usage: Option<usize>, model: &str) -> Body {
    let question = live_last_user(items).unwrap_or("");
    // 响应帧必须携带公开投影的 model；stream! 会越过本函数作用域，先取所有权。
    let model = model.to_owned();
    match question {
        LIVE_Q_TOOL if items.iter().any(|item| sidecar_output(item)) => {
            // 工具往返第 1 次请求：固定 answer + 签发 rs_live reasoning
            // （reasoning_same_route 用例的回带素材；同 route 内允许携带）。
            live_stream_body(true, usage, &model)
        }
        LIVE_Q_TOOL => {
            // 第 0 次请求：签发 kaya_probe_function function_call 终局。
            let call = sidecar_responses_call();
            Body::from(
                responses_event(
                    "response.output_item.added",
                    json!({"output_index":0,"item":call}),
                ) + &responses_event(
                    "response.output_item.done",
                    json!({"output_index":0,"item":call}),
                ) + &completed(&model, vec![call], usage),
            )
        }
        LIVE_Q_CANCEL => {
            // 取消：先给标准流式前缀（真实 artifact 会据此发 delta），留出
            // 发送 turn/interrupt 的窗口；随后照常完成真实终局 —— 上游用量
            // 正常结算，客户端收到 interrupted（turn/completed 状态不变）。
            let head = live_stream_head(0);
            Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from(head));
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                yield Ok(Bytes::from(live_stream_tail(0, false, &model, usage)));
            })
        }
        // STREAM_FAIL / STREAM_CUT 在这里拿到的是真实成功字节；故障由
        // 传输层故障缝（tap）注入，fixture 绝不伪造失败/截断帧。
        LIVE_Q_SINGLE | LIVE_Q_STREAM_OK | LIVE_Q_RECOVER | LIVE_Q_CONCURRENT_A
        | LIVE_Q_CONCURRENT_B | LIVE_Q_HISTORY_NEXT | LIVE_Q_STREAM_FAIL | LIVE_Q_STREAM_CUT => {
            live_stream_body(false, usage, &model)
        }
        // Task 4C：image 正向与真实 artifact 的本地 compaction 都是正常
        // Responses 终局（compaction 的 assistant 文本即摘要）。
        LIVE_Q_IMAGE => live_stream_body(false, usage, &model),
        // reasoning replay 的响应同样签发 rs_live（保持同 route 回带素材）。
        LIVE_Q_REASON_REPLAY => live_stream_body(true, usage, &model),
        question if question.starts_with(LIVE_COMPACTION_PROMPT_PREFIX) => {
            live_stream_body(false, usage, &model)
        }
        _ => Body::default(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn respond(
    request: Request,
    wire: WireProtocol,
    scenario: UpstreamScenario,
    seen: Arc<Seen>,
    trigger: watch::Receiver<bool>,
    stop: watch::Receiver<bool>,
    report_usage: bool,
    scope_root: Option<Arc<PathBuf>>,
    induction_config: Option<Arc<ClosedInductionConfig>>,
    model: &str,
) -> Response {
    let ordinal = seen.received.fetch_add(1, Relaxed);
    let (parts, body) = request.into_parts();
    let native = wire == WireProtocol::Responses;
    let path = match (wire, scenario, ordinal) {
        (WireProtocol::ChatCompletions, _, _) => CHAT,
        (WireProtocol::Responses, UpstreamScenario::Compaction, 0) => COMPACT,
        (WireProtocol::Responses, UpstreamScenario::LiveModel, _) => {
            if parts.uri.path() == COMPACT {
                COMPACT
            } else {
                RESPONSES
            }
        }
        _ => RESPONSES,
    };
    let valid_head = parts.method == Method::POST
        && parts.uri.path() == path
        && parts.uri.query().is_none()
        && parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            == Some(CREDENTIAL)
        && !parts.headers.contains_key("x-api-key")
        && !parts.headers.contains_key(TURN_HEADER)
        && parts
            .headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json");
    let request_limit = match scenario {
        UpstreamScenario::SidecarToolRoundtrip
        | UpstreamScenario::ClosedInduction
        | UpstreamScenario::ReasoningAffinity
        | UpstreamScenario::AffinityChild
        | UpstreamScenario::LiveModel
        | UpstreamScenario::MemoryPhase1(_)
        | UpstreamScenario::MemoryPhase1Interrupted(_)
        | UpstreamScenario::MemoryPhase1Error(_)
        | UpstreamScenario::MemoryPhase2(_)
        | UpstreamScenario::MemoryPhase2Interrupted(_)
        | UpstreamScenario::MemoryPhase2Error(_)
        | UpstreamScenario::MemoryPhase2Stall(_) => MAX_METERED_BODY_BYTES,
        _ => REQUEST_LIMIT,
    };
    let Ok(bytes) = to_bytes(body, request_limit).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // Task 4C：cap 注入与 body 一致性的实测记录（只存数值，不存正文）。
    seen.last_body_len.store(bytes.len(), Relaxed);
    if let Some(cap) = body.get("max_output_tokens").and_then(Value::as_u64) {
        if let Ok(mut caps) = seen.max_output_tokens.lock() {
            caps.push(cap);
        }
    }
    let (key, other) = if native {
        ("input", "messages")
    } else {
        ("messages", "input")
    };
    let items = body[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let first = items.first().unwrap_or(&Value::Null);
    let user = |text| matches_message(native, first, "user", text);
    let stream = !(matches!((scenario, ordinal), (UpstreamScenario::Compaction, 0))
        || (scenario == UpstreamScenario::LiveModel && path == COMPACT));
    // R42e-R3：Memory 请求 contract 只算一次，200/matched 判定与零内容 probe
    // 共用同一份 facts，两处判定不再漂移。
    let contract = scenario.is_memory_phase1().then(|| {
        memory_contract(
            scenario.memory_version().unwrap_or(MemoryVersion::V1),
            native,
            &body,
            &parts.headers,
            scope_root.as_deref().map(|root| root.as_path()),
            valid_head,
            body["model"] == model,
            body.get(other).is_none(),
            body["stream"] == stream,
            items,
        )
    });
    // Memory Phase 2 contract 同样只算一次，200/matched 判定与零内容 probe 共用。
    let phase2_contract = scenario.is_memory_phase2().then(|| {
        phase2_contract(
            scenario.memory_version().unwrap_or(MemoryVersion::V1),
            ordinal,
            &body,
            &parts.headers,
            scope_root.as_deref().map(|root| root.as_path()),
            valid_head,
            body["model"] == model,
            body.get(other).is_none(),
            body["stream"] == stream,
            items,
        )
    });
    let valid_shape = match scenario {
        UpstreamScenario::ToolRoundtrip => {
            matches_tool(native, &body["tools"])
                && user(QUESTION)
                && match (ordinal, items) {
                    (0, [_]) => true,
                    (1, [_, call, output]) => {
                        matches_call(wire, call) && matches_output(wire, output)
                    }
                    _ => false,
                }
        }
        UpstreamScenario::SidecarToolRoundtrip => {
            // 真实 Codex consumer 闭环（Task 4）：Responses 原生；第 0 次请求
            // 恰好一个 user 消息 + kaya_probe_function 工具闭集；第 1 次请求
            // 必须携带上游签发的 function_call 与客户端真实工具结果。
            native
                && sidecar_tool_admitted(&body["tools"])
                && items.iter().filter(|item| sidecar_user_match(item)).count() == 1
                && match ordinal {
                    // 第 0 次请求：固定 user 问题恰好出现一次；artifact 的
                    // instructions / 环境项可以存在（证据价值在工具往返）。
                    0 => true,
                    // 第 1 次请求：上游签发的 function_call 与客户端真实
                    // 工具结果各恰好一项（顺序不钉，artifact 可能插其它项）。
                    1 => {
                        items.iter().filter(|item| sidecar_call(item)).count() == 1
                            && items.iter().filter(|item| sidecar_output(item)).count() == 1
                    }
                    _ => false,
                }
        }
        UpstreamScenario::ClosedInduction => {
            // Task 1 封闭诱导：严格形状 + 零 subagent 头。子 Agent 若真被
            // 拉起，其请求带 x-openai-subagent 头且形状越界 → 422 / matched
            // 不增 → 测试侧 received != matched 立即失败。
            native
                && sidecar_tool_admitted(&body["tools"])
                && !parts.headers.contains_key("x-openai-subagent")
                && closed_induction_shape(items)
        }
        UpstreamScenario::ReasoningAffinity => {
            // Task 1 父 thread：reasoning 回带必须保持 server-referenced
            // 身份（id rs_fixture、无可用的 encrypted_content、无正文泄漏）。
            let preserved = items
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .filter(|item| server_referenced_reasoning(item))
                .count();
            if preserved > 0 {
                seen.server_referenced.fetch_add(1, Relaxed);
            }
            native && reasoning_affinity_shape(items)
        }
        UpstreamScenario::AffinityChild => {
            // Task 1 子 thread：任何跨 thread 推理泄漏都计数并按 422 拒绝。
            let leak = items.iter().any(reasoning_leak_item);
            if leak {
                seen.reasoning_leak.fetch_add(1, Relaxed);
            }
            native && affinity_child_shape(items)
        }
        UpstreamScenario::LiveModel => {
            // Task 3 live 套件：按固定问题分派，usage 由请求字节真实回填。
            native && live_model_valid_shape(items, &body, path, &seen)
        }
        UpstreamScenario::NullReasoning => {
            let preserved = items.get(1).is_some_and(|item| {
                *item == reasoning_item()
                    && reasoning_replay(item) == ReasoningReplay::ServerReferenced
            });
            if preserved {
                seen.server_referenced.fetch_add(1, Relaxed);
            }
            user(QUESTION)
                && match items {
                    [_, _, last] => {
                        preserved
                            && matches_message(native, last, "user", "Next synthetic question")
                    }
                    [_, last] => {
                        !native && matches_message(native, last, "user", "Next synthetic question")
                    }
                    _ => false,
                }
        }
        UpstreamScenario::LongHistory => {
            // Chat 把调用并入前一条 assistant 文本，工具结果仍紧跟调用；
            // Responses 保留独立的调用和结果项。
            let inserted = if native { 2 } else { 1 };
            items.len() == HISTORY.len() + inserted
                && matches_tool(native, &body["tools"])
                && HISTORY.iter().enumerate().all(|(i, (role, text))| {
                    let item = &items[if i < 6 { i } else { i + inserted }];
                    if !native && i == 5 {
                        *item == json!({"role":role,"content":text,"tool_calls":[chat_call()]})
                    } else {
                        matches_message(native, item, role, text)
                    }
                })
                && (!native || matches_call(wire, &items[6]))
                && matches_output(wire, &items[5 + inserted])
        }
        UpstreamScenario::Compaction => {
            native
                && match (ordinal, items) {
                    (0, [_]) => user(QUESTION),
                    (1, [item, next]) => {
                        *item == compact_item() && matches_message(native, next, "user", QUESTION)
                    }
                    _ => false,
                }
        }
        UpstreamScenario::Truncated => {
            items.len() == 1 && [QUESTION, TRANSPORT, HALF, PENDING].into_iter().any(user)
        }
        UpstreamScenario::MemoryPhase1(_)
        | UpstreamScenario::MemoryPhase1Interrupted(_)
        | UpstreamScenario::MemoryPhase1Error(_) => contract
            .as_ref()
            .is_some_and(|contract| contract.valid_shape),
        UpstreamScenario::MemoryPhase2(_)
        | UpstreamScenario::MemoryPhase2Interrupted(_)
        | UpstreamScenario::MemoryPhase2Error(_)
        | UpstreamScenario::MemoryPhase2Stall(_) => phase2_contract
            .as_ref()
            .is_some_and(|contract| contract.valid_shape),
        _ => items.len() == 1 && user(QUESTION),
    };
    if let Some(contract) = contract.as_ref() {
        let probe = memory_probe_value(contract);
        if let Ok(mut slot) = seen.memory_probe.lock() {
            *slot = Some(probe);
        }
    }
    if let Some(contract) = phase2_contract.as_ref() {
        let probe = phase2_probe_value(contract);
        if let Ok(mut slot) = seen.memory_phase2_probe.lock() {
            *slot = Some(probe);
        }
    }
    if !(valid_head
        && body["model"] == model
        && body.get(other).is_none()
        && body["stream"] == stream
        && valid_shape)
    {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    seen.matched.fetch_add(1, Relaxed);
    let usage = (report_usage
        && matches!(
            scenario,
            UpstreamScenario::Success
                | UpstreamScenario::LiveModel
                | UpstreamScenario::MemoryPhase1(_)
                | UpstreamScenario::MemoryPhase2(_)
                | UpstreamScenario::MemoryPhase2Stall(_)
        ))
    .then_some(bytes.len());
    #[cfg(target_os = "macos")]
    if let Some((input, captured)) = usage.zip(seen.batch_input_bytes.get(ordinal)) {
        captured.store(input, Relaxed);
    }
    if matches!(scenario, UpstreamScenario::Truncated) && user(PENDING) {
        // 只为停机回归保留的后备上限；正常路径由外层 stop 分支返回 503。
        let _pending = PendingHeaders(&seen.waiting_for_headers);
        seen.waiting_for_headers.store(true, Relaxed);
        let _ = tokio::time::timeout(2 * WAIT, std::future::pending::<()>()).await;
        return StatusCode::GATEWAY_TIMEOUT.into_response();
    }

    if !stream {
        return Json(json!({
            "id":"resp_compact_fixture","object":"response.compaction","created_at":1,
            "output":[compact_item()]
        }))
        .into_response();
    }

    let delta = || {
        if native {
            responses_event(
                "response.output_text.delta",
                json!({
                    "item_id":"msg_fixture","output_index":0,"content_index":0,"delta":DELTA
                }),
            )
        } else {
            chat_event(
                model,
                json!({"role":"assistant","content":DELTA}),
                Value::Null,
            )
        }
    };
    let body = match (scenario, ordinal) {
        (UpstreamScenario::Truncated, _) if user(TRANSPORT) => {
            let first = Bytes::from(delta());
            // 下游读到首个正文分块才触发坏 HTTP body，避免 Hyper 将首帧与错误合并丢弃。
            Body::from_stream(async_stream::stream! {
                yield Ok(first);
                tokio::select! {
                    _ = signaled(stop) => {}
                    _ = tokio::time::timeout(WAIT, signaled(trigger)) => {}
                }
                yield Err(std::io::Error::other("synthetic stream break"));
            })
        }
        (UpstreamScenario::Truncated, _) if user(HALF) => {
            Body::from(delta() + "data: {\"incomplete\":")
        }
        (UpstreamScenario::Truncated, _) => Body::from(delta()),
        (UpstreamScenario::Error, _) if native => Body::from(
            delta()
                + &responses_event(
                    "response.failed",
                    json!({"response":{
                        "id":"resp_fixture","object":"response","status":"failed",
                        "error":{"code":"fixture_error","message":"Synthetic error"}
                    }}),
                ),
        ),
        (UpstreamScenario::Error, _) => Body::from(
            delta()
                + &data(json!({
                    "error":{"type":"server_error","code":"fixture_error","message":"Synthetic error"}
                })),
        ),
        (UpstreamScenario::ToolRoundtrip, 0) if native => {
            let call = responses_call();
            Body::from(
                responses_event(
                    "response.output_item.done",
                    json!({
                        "output_index":0,"item":call
                    }),
                ) + &completed(model, vec![call], None),
            )
        }
        (UpstreamScenario::SidecarToolRoundtrip, 0) => {
            // 第 0 次请求：签发 kaya_probe_function function_call 终局，
            // 驱动真实 Codex 走 item/tool/call → client 应答 → 第 1 次请求。
            let call = sidecar_responses_call();
            Body::from(
                responses_event(
                    "response.output_item.done",
                    json!({
                        "output_index":0,"item":call
                    }),
                ) + &completed(model, vec![call], None),
            )
        }
        (UpstreamScenario::SidecarToolRoundtrip, _) => {
            // 第 1 次请求（已携带真实 function_call_output）：按真实
            // Responses 流式形态给出固定 synthetic answer —— created →
            // output_item.added（打开 active item，core 只对 active item
            // 流式转发 delta）→ output_text.delta（驱动真实 artifact 发出
            // item/agentMessage/delta）→ output_item.done → completed。
            let open_item = json!({
                "type":"message","id":"msg_fixture","role":"assistant","status":"in_progress",
                "content":[{"type":"output_text","text":"","annotations":[]}]
            });
            let done_item = json!({
                "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":DELTA,"annotations":[]}]
            });
            Body::from(
                responses_event(
                    "response.created",
                    json!({"response":{"id":"resp_fixture","object":"response","status":"in_progress"}}),
                ) + &responses_event(
                    "response.output_item.added",
                    json!({"output_index":0,"item":open_item}),
                ) + &delta()
                    + &responses_event(
                        "response.output_item.done",
                        json!({"output_index":0,"item":done_item}),
                    )
                    + &completed(model, vec![done_item], None),
            )
        }
        (UpstreamScenario::ClosedInduction, _) => {
            // Task 1 封闭诱导：按线程固定问题找到本次诱导；已观测到该诱导的
            // 输出 → 固定终局 answer；否则签发下一诱导 function_call。
            match induction_for_question(items)
                .filter(|induction| induction_output_seen(items, induction.call_id))
            {
                Some(_) => {
                    let done_item = json!({
                        "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":DELTA,"annotations":[]}]
                    });
                    Body::from(
                        responses_event(
                            "response.output_text.delta",
                            json!({
                                "item_id":"msg_fixture","output_index":0,"content_index":0,"delta":DELTA
                            }),
                        ) + &completed(model, vec![done_item], None),
                    )
                }
                None => match induction_for_question(items) {
                    Some(induction) => match induction_call(induction, induction_config.as_deref())
                    {
                        Ok(call) => {
                            seen.induction_issued.fetch_add(1, Relaxed);
                            Body::from(
                                responses_event(
                                    "response.output_item.done",
                                    json!({"output_index":0,"item":call}),
                                ) + &completed(model, vec![call], None),
                            )
                        }
                        Err(_) => Body::default(),
                    },
                    None => {
                        // 不可达（valid_shape 已按未知问题 422）；防御分支不
                        // 发明成功帧，给空 body 让下游按截断失败收敛。
                        Body::default()
                    }
                },
            }
        }
        (UpstreamScenario::ReasoningAffinity, _) => {
            // Task 1 父 thread：首次请求签发固定 server-referenced reasoning
            // item（`rs_fixture`）+ 固定 answer；后续请求（reasoning 已回带）
            // 只给固定 answer 终局。
            let done_item = json!({
                "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":DELTA,"annotations":[]}]
            });
            let answer = responses_event(
                "response.output_text.delta",
                json!({
                    "item_id":"msg_fixture","output_index":0,"content_index":0,"delta":DELTA
                }),
            ) + &completed(model, vec![done_item], None);
            if items.iter().any(|item| item["type"] == "reasoning") {
                Body::from(answer)
            } else {
                let reasoning = reasoning_item();
                Body::from(
                    responses_event(
                        "response.output_item.done",
                        json!({"output_index":0,"item":reasoning}),
                    ) + &answer,
                )
            }
        }
        (UpstreamScenario::LiveModel, _) => live_model_body(items, usage, model),
        (UpstreamScenario::ToolRoundtrip, 0) => {
            let mut call = chat_call();
            call["index"] = json!(0);
            Body::from(
                chat_event(
                    model,
                    json!({"role":"assistant","tool_calls":[call]}),
                    Value::Null,
                ) + &chat_event(model, json!({}), json!("tool_calls"))
                    + "data: [DONE]\n\n",
            )
        }
        (UpstreamScenario::MemoryPhase1(_), _) if native => {
            let version = scenario.memory_version().unwrap_or(MemoryVersion::V1);
            let text = memory_output_text(version);
            let item = json!({
                "type":"message","id":"msg_memory_fixture","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":text,"annotations":[]}]
            });
            Body::from(
                responses_event(
                    "response.output_text.delta",
                    json!({
                        "item_id":"msg_memory_fixture","output_index":0,"content_index":0,"delta":text
                    }),
                ) + &completed(model, vec![item], usage),
            )
        }
        (UpstreamScenario::MemoryPhase1Interrupted(_), _) if native => {
            let version = scenario.memory_version().unwrap_or(MemoryVersion::V1);
            let text = memory_output_text(version);
            // 中断形态：先给出该版本 strict stage-one 的合法 JSON 正文 delta，
            // 再发恰好一个 response.incomplete(reason=interrupted)，绝不补 completed。
            Body::from(
                responses_event(
                    "response.output_text.delta",
                    json!({
                        "item_id":"msg_memory_fixture","output_index":0,"content_index":0,"delta":text
                    }),
                ) + &responses_event(
                    "response.incomplete",
                    json!({"response":{
                        "id":"resp_memory_fixture",
                        "incomplete_details":{"reason":"interrupted"}
                    }}),
                ),
            )
        }
        (UpstreamScenario::MemoryPhase1Error(_), _) if native => Body::from(responses_event(
            "response.incomplete",
            json!({"response":{
                "id":"resp_memory_fixture",
                "incomplete_details":{"reason":"content_filter"}
            }}),
        )),
        (UpstreamScenario::MemoryPhase2(_), 0) if native => {
            // 第 0 次请求：固定 fixture_echo function_call 终局。
            let call = responses_call();
            Body::from(
                responses_event(
                    "response.output_item.done",
                    json!({
                        "output_index":0,"item":call
                    }),
                ) + &completed(model, vec![call], usage),
            )
        }
        (UpstreamScenario::MemoryPhase2(_), _) if native => {
            // 第 1 次请求：已携带真实 function_call_output，正常 completed。
            let item = json!({
                "type":"message","id":"msg_memory_fixture","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"Synthetic consolidation complete","annotations":[]}]
            });
            Body::from(completed(model, vec![item], usage))
        }
        (UpstreamScenario::MemoryPhase2Interrupted(_), _) if native => Body::from(responses_event(
            "response.incomplete",
            json!({"response":{
                "id":"resp_memory_fixture",
                "incomplete_details":{"reason":"interrupted"}
            }}),
        )),
        (UpstreamScenario::MemoryPhase2Error(_), _) if native => Body::from(responses_event(
            "response.incomplete",
            json!({"response":{
                "id":"resp_memory_fixture",
                "incomplete_details":{"reason":"content_filter"}
            }}),
        )),
        // 停滞形态（Task 6C1）：第 0 次请求与成功形态相同（固定 function_call +
        // completed）；第 1 次请求收到真实 function_call_output 后保持未完成——
        // 先发 in_progress 帧，再以固定心跳保活，绝不补 response.completed 或任何
        // 正常终局；取消/断开/停机把流错误地收尾（结算 unknown，不冒充成功）。
        (UpstreamScenario::MemoryPhase2Stall(_), 0) if native => {
            let call = responses_call();
            Body::from(
                responses_event(
                    "response.output_item.done",
                    json!({
                        "output_index":0,"item":call
                    }),
                ) + &completed(model, vec![call], usage),
            )
        }
        (UpstreamScenario::MemoryPhase2Stall(_), _) if native => {
            Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from(responses_event(
                    "response.created",
                    json!({"response":{
                        "id":"resp_memory_fixture","object":"response","status":"in_progress"
                    }}),
                )));
                loop {
                    tokio::select! {
                        _ = signaled(stop.clone()) => {
                            yield Err(std::io::Error::other("synthetic stall break"));
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {
                            yield Ok(Bytes::from(responses_event(
                                "response.output_text.delta",
                                json!({
                                    "item_id":"msg_memory_fixture","output_index":0,"content_index":0,
                                    "delta":"Synthetic stall heartbeat"
                                }),
                            )));
                        }
                    }
                }
            })
        }
        (_, _) if native => Body::from(
            delta()
                + &completed(
                    model,
                    vec![json!({
                        "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":DELTA,"annotations":[]}]
                    })],
                    usage,
                ),
        ),
        (UpstreamScenario::LongHistory, _) => {
            Body::from(delta() + &chat_event(model, json!({}), json!("stop")))
        }
        _ => {
            let mut events = delta() + &chat_event(model, json!({}), json!("stop"));
            if let Some(input) = usage {
                events.push_str(&data(json!({
                    "id":"chatcmpl_fixture","object":"chat.completion.chunk","created":1,"model":model,
                    "choices":[],
                    "usage":{"prompt_tokens":input,"completion_tokens":BATCH_OUTPUT,"total_tokens":input+BATCH_OUTPUT}
                })));
            }
            events.push_str("data: [DONE]\n\n");
            Body::from(events)
        }
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

/// The strict stage-one output schema of one memory version.
///
/// It mirrors the upstream `memories/write/src/phase1_output.rs::output_schema`:
/// V1 carries `raw_memory`, V2 does not and its slug is never empty.
pub(super) fn memory_output_schema(version: MemoryVersion) -> Value {
    match version {
        MemoryVersion::V1 => json!({
            "type": "object",
            "properties": {
                "rollout_summary": { "type": "string" },
                "rollout_slug": { "type": ["string", "null"] },
                "raw_memory": { "type": "string" }
            },
            "required": ["rollout_summary", "rollout_slug", "raw_memory"],
            "additionalProperties": false
        }),
        MemoryVersion::V2 => json!({
            "type": "object",
            "properties": {
                "rollout_summary": { "type": "string" },
                "rollout_slug": { "type": "string" }
            },
            "required": ["rollout_summary", "rollout_slug"],
            "additionalProperties": false
        }),
    }
}
/// The strict stage-one output text of one memory version.
///
/// The text is a fixed synthetic body: no proof, no host path and no request
/// body ever reach the upstream.
pub(super) fn memory_output_text(version: MemoryVersion) -> String {
    match version {
        MemoryVersion::V1 => json!({
            "raw_memory": "synthetic raw memory",
            "rollout_summary": "synthetic rollout summary",
            "rollout_slug": "synthetic-rollout-slug",
        })
        .to_string(),
        MemoryVersion::V2 => json!({
            "rollout_summary": "synthetic rollout summary",
            "rollout_slug": "synthetic-rollout-slug",
        })
        .to_string(),
    }
}

/// 一份 Memory 请求 contract 的全部 facts。
///
/// `memory_contract` 对每个请求只算一次；200/matched 判定（`valid_shape`）与
/// 零内容 probe（`memory_probe_value`）都必须从这里取值，两处判定不再漂移：
/// required 七键、非空 root_turn_id、required 九头、forbidden client_metadata /
/// 头、workspaces 两面、未知键/头闭集与正文 scope 全部同时参与 valid_shape。
struct MemoryContract {
    native: bool,
    head: bool,
    model: bool,
    other_absent: bool,
    stream_ok: bool,
    items: bool,
    item0_type: bool,
    item0_role: bool,
    item1_type: bool,
    item1_role: bool,
    format_type: bool,
    format_strict: bool,
    format_name: bool,
    schema_ok: bool,
    meta_present: bool,
    meta_kind: bool,
    client_metadata_required_present: bool,
    client_metadata_root_turn_id_present: bool,
    client_metadata_forbidden_absent: bool,
    client_metadata_workspaces_empty: bool,
    headers_workspaces_empty: bool,
    client_metadata_unknown_absent: bool,
    headers_unknown_absent: bool,
    headers_required_present: bool,
    headers_forbidden_absent: bool,
    identity_projection_matches: bool,
    scope: BodyScope,
    /// 200/matched 的唯一判定口径：以上全部 facts 的合取。
    valid_shape: bool,
}

/// Whether one request carries the strict Memory Phase 1 request shape.
///
/// 固定 model、固定 native Responses 路由、head 与 stream 由调用方作为 facts
/// 传入；这里把 strict 输出 schema、恰好 developer+user 两项消息、回合元数据、
/// client_metadata 必需/禁止键、请求头必需/禁止项、双面投影一致性与正文 scope
/// 统一算进 contract，peer 绝不对非受控 Memory Phase 1 请求给出 200/matched。
#[allow(clippy::too_many_arguments)]
fn memory_contract(
    version: MemoryVersion,
    native: bool,
    body: &Value,
    headers: &axum::http::HeaderMap,
    scope_root: Option<&Path>,
    head: bool,
    model: bool,
    other_absent: bool,
    stream_ok: bool,
    items: &[Value],
) -> MemoryContract {
    let format = &body["text"]["format"];
    let metadata = body.get("client_metadata").and_then(Value::as_object);
    let client_metadata_required_present = metadata.is_some_and(|metadata| {
        MEMORY_REQUIRED_CLIENT_METADATA
            .iter()
            .all(|key| metadata.contains_key(*key))
    });
    let client_metadata_root_turn_id_present = metadata.is_some_and(|metadata| {
        metadata
            .get("root_turn_id")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    });
    let client_metadata_forbidden_absent = metadata.is_some_and(|metadata| {
        MEMORY_FORBIDDEN_CLIENT_METADATA
            .iter()
            .all(|key| !metadata.contains_key(*key))
    });
    let meta_present = headers.contains_key("x-codex-turn-metadata");
    let canonical_meta = canonical_turn_metadata_object(metadata);
    let header_meta = header_turn_metadata_object(headers);
    let meta_kind = canonical_meta
        .as_ref()
        .zip(header_meta.as_ref())
        .is_some_and(|(canonical, header)| phase1_turn_metadata_valid(canonical, header));
    let client_metadata_workspaces_empty = canonical_meta.as_ref().is_some_and(workspaces_legal);
    let headers_workspaces_empty = header_meta.as_ref().is_some_and(workspaces_legal);
    let client_metadata_unknown_absent = client_metadata_unknown_absent(body);
    let headers_unknown_absent = headers_unknown_absent(headers);
    let headers_required_present = MEMORY_REQUIRED_HEADERS
        .iter()
        .all(|name| headers.contains_key(*name));
    let headers_forbidden_absent = MEMORY_FORBIDDEN_HEADERS
        .iter()
        .all(|name| !headers.contains_key(*name));
    let identity_projection_matches = identity_projection_matches(metadata, headers);
    let scope = body_scope(body, scope_root);
    let contract = MemoryContract {
        native,
        head,
        model,
        other_absent,
        stream_ok,
        items: items.len() == 2,
        item0_type: items.first().is_some_and(|item| item["type"] == "message"),
        item0_role: items
            .first()
            .is_some_and(|item| item["role"] == "developer"),
        item1_type: items.get(1).is_some_and(|item| item["type"] == "message"),
        item1_role: items.get(1).is_some_and(|item| item["role"] == "user"),
        format_type: format["type"] == "json_schema",
        format_strict: format["strict"] == json!(true),
        format_name: format["name"] == "codex_output_schema",
        schema_ok: format["schema"] == memory_output_schema(version),
        meta_present,
        meta_kind,
        client_metadata_required_present,
        client_metadata_root_turn_id_present,
        client_metadata_forbidden_absent,
        client_metadata_workspaces_empty,
        headers_workspaces_empty,
        client_metadata_unknown_absent,
        headers_unknown_absent,
        headers_required_present,
        headers_forbidden_absent,
        identity_projection_matches,
        scope,
        valid_shape: false,
    };
    let valid_shape = contract.native
        && contract.head
        && contract.model
        && contract.other_absent
        && contract.stream_ok
        && contract.items
        && contract.item0_type
        && contract.item0_role
        && contract.item1_type
        && contract.item1_role
        && contract.format_type
        && contract.format_strict
        && contract.format_name
        && contract.schema_ok
        && contract.meta_present
        && contract.meta_kind
        && contract.client_metadata_required_present
        && contract.client_metadata_root_turn_id_present
        && contract.client_metadata_forbidden_absent
        && contract.client_metadata_workspaces_empty
        && contract.headers_workspaces_empty
        && contract.client_metadata_unknown_absent
        && contract.headers_unknown_absent
        && contract.headers_required_present
        && contract.headers_forbidden_absent
        && contract.identity_projection_matches
        && contract.scope.within;
    MemoryContract {
        valid_shape,
        ..contract
    }
}

/// 读取单一 HTTP 请求头字符串：缺失、非 UTF-8 或出现重复同名头一律返回 `None`。
fn single_header_str<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

/// 严格解析回合元数据 JSON：必须是合法 JSON object，任何非 object
/// （`[]` / `null` / `42` / `"x"`）或非法 JSON 一律返回 `None`（fail-closed）。
fn parse_turn_metadata_object(raw: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(raw).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// canonical 面：`client_metadata["x-codex-turn-metadata"]` 必须是 `Value::String`，
/// 且其内容为合法 JSON object。
fn canonical_turn_metadata_object(
    metadata: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    metadata
        .and_then(|map| map.get("x-codex-turn-metadata"))
        .and_then(Value::as_str)
        .and_then(parse_turn_metadata_object)
}

/// header 面：HTTP `x-codex-turn-metadata` 必须是单一合法 JSON object 字符串。
fn header_turn_metadata_object(headers: &axum::http::HeaderMap) -> Option<Map<String, Value>> {
    single_header_str(headers, "x-codex-turn-metadata").and_then(parse_turn_metadata_object)
}

/// 读取回合元数据对象中的可选字符串字段：
/// 键缺席返回 `Ok(None)`，字符串返回 `Ok(Some(s))`，任何非字符串（含 `null`）返回 `Err(())`。
fn optional_meta_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, ()> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(()),
    }
}

/// canonical `client_metadata` 与兼容 HTTP 头的共享身份投影一致性校验：
/// `session_id`/`session-id`、`thread_id`/`thread-id`、`x-codex-window-id`/`x-codex-window-id`
/// 三对键均须为非空字符串且双面逐字相等。
fn identity_projection_matches(
    metadata: Option<&Map<String, Value>>,
    headers: &axum::http::HeaderMap,
) -> bool {
    let Some(metadata) = metadata else {
        return false;
    };
    [
        ("session_id", "session-id"),
        ("thread_id", "thread-id"),
        ("x-codex-window-id", "x-codex-window-id"),
    ]
    .into_iter()
    .all(|(meta_key, header_name)| {
        let canonical = metadata
            .get(meta_key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let projected = single_header_str(headers, header_name).filter(|value| !value.is_empty());
        canonical.is_some() && canonical == projected
    })
}

/// Phase 1 回合元数据对象双面校验：canonical 与 header 均须满足
/// `request_kind == Some("memory")`，且 `(request_kind, thread_source, turn_trigger)`
/// 在双面严格一致（拒绝不匹配、单面存在或非字符串值）。
fn phase1_turn_metadata_valid(canonical: &Map<String, Value>, header: &Map<String, Value>) -> bool {
    let (Ok(c_kind), Ok(h_kind), Ok(c_source), Ok(h_source), Ok(c_trigger), Ok(h_trigger)) = (
        optional_meta_str(canonical, "request_kind"),
        optional_meta_str(header, "request_kind"),
        optional_meta_str(canonical, "thread_source"),
        optional_meta_str(header, "thread_source"),
        optional_meta_str(canonical, "turn_trigger"),
        optional_meta_str(header, "turn_trigger"),
    ) else {
        return false;
    };
    c_kind == Some("memory")
        && h_kind == Some("memory")
        && c_source == h_source
        && c_trigger == h_trigger
}

/// Phase 1 回合元数据对象的 workspaces 口径：workspaces 键缺席或空 object 合法，其余非法。
/// 外层 payload 已由 `parse_turn_metadata_object` 保证为 JSON object；缺失或非 object 在调用处恒返 `false`。
fn workspaces_legal(payload: &Map<String, Value>) -> bool {
    match payload.get("workspaces") {
        None => true,
        Some(Value::Object(entries)) => entries.is_empty(),
        Some(_) => false,
    }
}

/// client_metadata 只允许 MEMORY_REQUIRED_CLIENT_METADATA 七项；多一个键即非法。
fn client_metadata_unknown_absent(body: &Value) -> bool {
    body.get("client_metadata")
        .and_then(Value::as_object)
        .map(|metadata| {
            metadata
                .keys()
                .all(|key| MEMORY_REQUIRED_CLIENT_METADATA.contains(&key.as_str()))
        })
        .unwrap_or(false)
}

/// The deployment headers (x-codex- / x-openai- / x-oai-) the closed set admits.
///
/// 闭集复用 MEMORY_REQUIRED_HEADERS / MEMORY_FORBIDDEN_HEADERS 的相应项，并加上游
/// 已有的 x-codex-installation-id；proof 头与 x-api-key 的现有规则不受影响。
const MEMORY_ALLOWED_DEPLOYMENT_HEADERS: [&str; 9] = [
    "x-codex-turn-metadata",
    "x-codex-window-id",
    "x-codex-installation-id",
    "x-codex-beta-features",
    "x-codex-parent-thread-id",
    "x-codex-turn-state",
    "x-oai-attestation-header",
    "x-openai-memgen-request",
    "x-openai-subagent",
];

/// 部署前缀头的未知项拒绝；标准 HTTP 传输头与其它自由头不误伤。
fn headers_unknown_absent(headers: &axum::http::HeaderMap) -> bool {
    headers.keys().all(|name| {
        let name = name.as_str();
        let deployment = name.starts_with("x-codex-")
            || name.starts_with("x-openai-")
            || name.starts_with("x-oai-");
        !deployment || MEMORY_ALLOWED_DEPLOYMENT_HEADERS.contains(&name)
    })
}

/// Memory Phase 1 / Phase 2 Responses 请求顶层允许闭集：
/// 覆盖正向夹具、网关合规注入（`max_output_tokens`/`store`/`background`）与
/// 真实 Codex 0.169.0 ResponsesApiRequest 使用的顶层字段；任何未在此列的顶层键一律拒绝。
const MEMORY_ALLOWED_TOP_LEVEL_KEYS: [&str; 20] = [
    "model",
    "input",
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "store",
    "stream",
    "include",
    "text",
    "prompt_cache_key",
    "prompt_cache_retention",
    "client_metadata",
    "max_output_tokens",
    "temperature",
    "top_p",
    "metadata",
    "service_tier",
    "background",
];

#[derive(Clone, Copy)]
enum BodyScopeMode {
    Phase1,
    Phase2 { ordinal: usize },
}

/// 正文 scope 与严格结构判定：
/// - 校验顶层闭集键与每个 `input` 项的严格 schema（未知结构一律 fail-closed）；
/// - 三个模板路径标签只从 Phase 1 `input[1]` 已通过 schema 校验的 user `input_text`
///   分片逐行结构化采集，每个出现值（含空值与相对值）只计一次；
/// - 递归遍历 `input` 全部字符串叶子（含字符串 `content`、非 `text` 分片、嵌套对象/数组、
///   额外字段）以及顶层 `instructions` 与其它非豁免字段（`client_metadata`/`model` 由独立
///   闭集契约校验），即使 schema 校验失败也准确计入 `outside_count`；
/// - `within` 在 `!schema_valid || outside_count > 0` 时恒为 `false`。
struct BodyScope {
    path_count: usize,
    outside_count: usize,
    schema_valid: bool,
    within: bool,
}

fn body_scope(body: &Value, expected_root: Option<&Path>) -> BodyScope {
    body_scope_with_mode(body, expected_root, BodyScopeMode::Phase1)
}

fn body_scope_with_mode(
    body: &Value,
    expected_root: Option<&Path>,
    mode: BodyScopeMode,
) -> BodyScope {
    let scope_root = expected_root.filter(|root| memory_root_usable(root));
    let mut path_count = 0;
    let mut outside_count = 0;
    let mut rollout_count = 0;
    let mut rollout_parent_matches = false;
    let mut schema_valid = true;

    let Some(root_obj) = body.as_object() else {
        walk_string_leaves(body, scope_root, &mut path_count, &mut outside_count);
        return BodyScope {
            path_count,
            outside_count,
            schema_valid: false,
            within: false,
        };
    };

    for (key, value) in root_obj {
        if !MEMORY_ALLOWED_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            schema_valid = false;
            scan_free_text(key, scope_root, &mut path_count, &mut outside_count);
        }
        // `input` 在下方按 item 结构化校验与全量遍历；
        // `client_metadata` 与 `model` 由独立闭集契约校验（避免 workspaces 路径混入正文 path_count）。
        if key == "input" || key == "client_metadata" || key == "model" {
            continue;
        }
        walk_string_leaves(value, scope_root, &mut path_count, &mut outside_count);
    }

    match root_obj.get("input") {
        Some(Value::Array(items)) => match mode {
            BodyScopeMode::Phase1 => {
                if items.len() != 2 {
                    schema_valid = false;
                }
                for (index, item) in items.iter().enumerate() {
                    if let Some(texts) = validate_memory_message_item(item) {
                        if let Some(obj) = item.as_object() {
                            for (key, value) in obj {
                                if key != "content" {
                                    walk_string_leaves(
                                        value,
                                        scope_root,
                                        &mut path_count,
                                        &mut outside_count,
                                    );
                                }
                            }
                        }
                        let is_user_input1 =
                            index == 1 && item.get("role").and_then(Value::as_str) == Some("user");
                        let full_text = texts.join("\n");
                        for part_text in texts {
                            for line in part_text.lines().map(str::trim) {
                                let structured = is_user_input1.then_some(line).and_then(|line| {
                                    [
                                        ("- rollout_path:", true),
                                        ("- rollout_cwd:", false),
                                        ("- rollout_primary_cwd_hint:", false),
                                    ]
                                    .into_iter()
                                    .find_map(
                                        |(label, is_rollout)| {
                                            line.strip_prefix(label)
                                                .map(|value| (is_rollout, trim_path_token(value)))
                                        },
                                    )
                                });

                                if let Some((is_rollout, value)) = structured {
                                    path_count += 1;
                                    if is_rollout {
                                        rollout_count += 1;
                                    }
                                    let within = scope_root.is_some_and(|root| {
                                        let path = Path::new(value);
                                        let legal =
                                            memory_path_legal(path) && path.starts_with(root);
                                        if is_rollout && legal && path.parent() == Some(root) {
                                            rollout_parent_matches = true;
                                        }
                                        legal
                                    });
                                    if !within {
                                        outside_count += 1;
                                    }
                                    continue;
                                }

                                scan_line_into(
                                    line,
                                    &full_text,
                                    scope_root,
                                    &mut path_count,
                                    &mut outside_count,
                                );
                            }
                        }
                    } else {
                        schema_valid = false;
                        walk_string_leaves(item, scope_root, &mut path_count, &mut outside_count);
                    }
                }
            }
            BodyScopeMode::Phase2 { ordinal } => {
                let expected_len = match ordinal {
                    0 => Some(4),
                    1 => Some(6),
                    _ => None,
                };
                if expected_len != Some(items.len()) {
                    schema_valid = false;
                }
                for (index, item) in items.iter().enumerate() {
                    let item_valid = match (ordinal, index) {
                        (0 | 1, 0..=3) => validate_memory_message_item(item).is_some(),
                        (1, 4) => validate_phase2_call_schema(item),
                        (1, 5) => validate_phase2_output_schema(item),
                        _ => false,
                    };
                    if !item_valid {
                        schema_valid = false;
                    }
                    walk_string_leaves(item, scope_root, &mut path_count, &mut outside_count);
                }
            }
        },
        Some(other) => {
            schema_valid = false;
            walk_string_leaves(other, scope_root, &mut path_count, &mut outside_count);
        }
        None => {
            schema_valid = false;
        }
    }

    BodyScope {
        path_count,
        outside_count,
        schema_valid,
        within: schema_valid && rollout_count == 1 && rollout_parent_matches && outside_count == 0,
    }
}

fn scan_line_into(
    line: &str,
    full_text: &str,
    scope_root: Option<&Path>,
    path_count: &mut usize,
    outside_count: &mut usize,
) {
    let (tokens, encoded_slash) = scan_line_paths(line, full_text);
    if encoded_slash {
        *path_count += 1;
        *outside_count += 1;
    }
    for token in tokens {
        *path_count += 1;
        let path = Path::new(token);
        if !scope_root.is_some_and(|root| memory_path_legal(path) && path.starts_with(root)) {
            *outside_count += 1;
        }
    }
}

fn scan_free_text(
    text: &str,
    scope_root: Option<&Path>,
    path_count: &mut usize,
    outside_count: &mut usize,
) {
    for line in text.lines().map(str::trim) {
        scan_line_into(line, text, scope_root, path_count, outside_count);
    }
}

/// 递归遍历任意 JSON 值中的全部字符串叶子（含对象键名与嵌套对象/数组），
/// 确保未知字段、非 `input_text` 分片或额外嵌套载体中的越界路径一律被计数。
fn walk_string_leaves(
    value: &Value,
    scope_root: Option<&Path>,
    path_count: &mut usize,
    outside_count: &mut usize,
) {
    match value {
        Value::String(text) => scan_free_text(text, scope_root, path_count, outside_count),
        Value::Array(items) => {
            for item in items {
                walk_string_leaves(item, scope_root, path_count, outside_count);
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                scan_free_text(key, scope_root, path_count, outside_count);
                walk_string_leaves(child, scope_root, path_count, outside_count);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// 路径边界分隔符：除 ASCII 空白外覆盖键值、列表、引号、括号、重定向与转义分隔符，
/// 防止 `path=/other`、`prefix:/other`、`a,/other`、`\"/other\"` 等绕过空白切分。
fn is_path_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '=' | ':'
                | ','
                | ';'
                | '"'
                | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | '|'
                | '&'
                | '?'
                | '#'
                | '\\'
        )
}

/// 检测文本中是否包含转义或 URL 编码的斜杠（`\/`、`%2f`、`\x2f`、`\u002f` 等，大小写不敏感）。
fn has_encoded_slash(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("\\/")
        || lower.contains("%2f")
        || lower.contains("\\x2f")
        || lower.contains("\\u002f")
        || lower.contains("\\u{2f}")
        || lower.contains("\\u{002f}")
}

/// 合法绝对路径只含 RootDir 与 Normal，并且原始字符串无字面 `.` / `..` / `//`、
/// 无转义/编码斜杠、无内嵌空白/引号/分隔符/控制字符。
/// `components()` 会归一绝对路径中的 CurDir 与双斜杠，因此必须先查原始字符串。
fn memory_path_legal(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if raw.is_empty()
        || !path.is_absolute()
        || raw.contains("//")
        || has_encoded_slash(raw)
        || raw
            .chars()
            .any(|ch| ch == '\0' || ch.is_control() || is_path_delimiter(ch))
    {
        return false;
    }
    let literal_dot_component = raw
        .as_bytes()
        .split(|byte| *byte == b'/')
        .any(|segment| segment == b"." || segment == b"..");
    !literal_dot_component
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::RootDir))
}

/// 控制根在 peer 侧再守一遍：不是 `/`、原始分段无字面 `.` / `..`。claim 已拒绝非法
/// 根，这里是纵深防御——拿到不可用的根时一律不认可任何正文路径。
fn memory_root_usable(root: &Path) -> bool {
    root.parent().is_some() && memory_path_legal(root)
}

/// Memory Phase 1 / Phase 2 消息项严格闭集校验：
/// - 仅允许对象键 `type`/`role`/`content` 及可选 `id`/`status`；
/// - `type` 必须为 `"message"`，`role` 必须为字符串，可选 `id`/`status` 仅接受字符串或 null；
/// - `content` 必须为非空数组，每项须为仅含 `type` (`"input_text"`) 与 `text`（字符串）的对象。
fn validate_memory_message_item(item: &Value) -> Option<Vec<&str>> {
    let obj = item.as_object()?;
    if !obj
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "role" | "content" | "id" | "status"))
    {
        return None;
    }
    if obj.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    obj.get("role").and_then(Value::as_str)?;
    if !obj
        .get("id")
        .is_none_or(|value| value.is_string() || value.is_null())
        || !obj
            .get("status")
            .is_none_or(|value| value.is_string() || value.is_null())
    {
        return None;
    }
    let parts = obj.get("content")?.as_array()?;
    if parts.is_empty() {
        return None;
    }
    let mut texts = Vec::with_capacity(parts.len());
    for part in parts {
        let part_obj = part.as_object()?;
        if part_obj.len() != 2 || part_obj.get("type").and_then(Value::as_str) != Some("input_text")
        {
            return None;
        }
        let text = part_obj.get("text").and_then(Value::as_str)?;
        texts.push(text);
    }
    Some(texts)
}

/// 同时剥离路径两端的空白、括号、引号、反引号、逗号与分号。
fn trim_path_token(token: &str) -> &str {
    token.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '`' | ',' | ';'
            )
    })
}

/// 非标签行扫描：按非空白分隔符与转义边界切分绝对路径 token，同时报告编码斜杠。
/// - 保留散文独立斜杠（`cwd / branch`）与相对路径（`read/write`）；
/// - 仅在末尾非 `/.`、`/..`、`..` 时剥离安全句号（如 `/a/b.` → `/a/b`）；
/// - 跳过在同条消息中成对出现的简单 XML 闭合标签（如 `<cwd>...</cwd>` 的 `</cwd>`）。
fn scan_line_paths<'a>(line: &'a str, full_text: &str) -> (Vec<&'a str>, bool) {
    let encoded_slash = has_encoded_slash(line);
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut seg_start: Option<usize> = None;

    let mut push_segment = |start: usize, end: usize| {
        let seg = &line[start..end];
        if seg.len() <= 1 || !seg.starts_with('/') {
            return;
        }
        // 成对 XML 闭合标签（如 `<cwd>...</cwd>`）不是文件系统路径；无配对开标签或含第二斜杠仍照常拒绝。
        if start > 0
            && bytes[start - 1] == b'<'
            && end < bytes.len()
            && bytes[end] == b'>'
            && !seg[1..].contains('/')
        {
            let opening = format!("<{}>", &seg[1..]);
            if full_text.contains(&opening) {
                return;
            }
        }
        let token = if seg.ends_with('.')
            && !seg.ends_with("/.")
            && !seg.ends_with("/..")
            && !seg.ends_with("..")
        {
            &seg[..seg.len() - 1]
        } else {
            seg
        };
        if token.len() > 1 && token.starts_with('/') {
            out.push(token);
        }
    };

    for (idx, ch) in line.char_indices() {
        if is_path_delimiter(ch) {
            if let Some(start) = seg_start.take() {
                push_segment(start, idx);
            }
        } else if seg_start.is_none() {
            seg_start = Some(idx);
        }
    }
    if let Some(start) = seg_start {
        push_segment(start, line.len());
    }
    (out, encoded_slash)
}

/// The fixed client metadata keys the upstream always inserts
/// (`core/src/responses_metadata.rs:338-387`).
const MEMORY_REQUIRED_CLIENT_METADATA: [&str; 7] = [
    "x-codex-installation-id",
    "session_id",
    "thread_id",
    "x-codex-window-id",
    "turn_id",
    "root_turn_id",
    "x-codex-turn-metadata",
];

/// The client metadata keys the upstream never inserts for this request.
const MEMORY_FORBIDDEN_CLIENT_METADATA: [&str; 7] = [
    "x-openai-subagent",
    "x-codex-parent-thread-id",
    "parent_thread_id",
    "parent_turn_id",
    "mcp_attribution",
    "ws_request_header_traceparent",
    "ws_request_header_tracestate",
];

/// The request headers the controlled Phase 1 request must carry.
const MEMORY_REQUIRED_HEADERS: [&str; 9] = [
    "accept",
    "content-type",
    "host",
    "originator",
    "session-id",
    "thread-id",
    "x-client-request-id",
    "x-codex-turn-metadata",
    "x-codex-window-id",
];

/// The request headers the controlled Phase 1 request must not carry.
const MEMORY_FORBIDDEN_HEADERS: [&str; 6] = [
    "x-codex-beta-features",
    "x-codex-parent-thread-id",
    "x-codex-turn-state",
    "x-oai-attestation-header",
    "x-openai-memgen-request",
    "x-openai-subagent",
];

/// The fixed, zero-content projection of the request the synthetic peer saw.
///
/// Every field is a boolean or a count derived from the shared
/// [`MemoryContract`]: no proof value, no host path and no request body ever
/// reaches the projection, and the projection can never disagree with the
/// 200/matched decision.
fn memory_probe_value(contract: &MemoryContract) -> Value {
    json!({
        "head": contract.head,
        "model": contract.model,
        "other_absent": contract.other_absent,
        "stream_ok": contract.stream_ok,
        "format_type": contract.format_type,
        "format_strict": contract.format_strict,
        "format_name": contract.format_name,
        "schema_ok": contract.schema_ok,
        "meta_present": contract.meta_present,
        "meta_kind": contract.meta_kind,
        "items": contract.items,
        "item0_type": contract.item0_type,
        "item0_role": contract.item0_role,
        "item1_type": contract.item1_type,
        "item1_role": contract.item1_role,
        "client_metadata_required_present": contract.client_metadata_required_present,
        "client_metadata_root_turn_id_present": contract.client_metadata_root_turn_id_present,
        "client_metadata_forbidden_absent": contract.client_metadata_forbidden_absent,
        "client_metadata_workspaces_empty": contract.client_metadata_workspaces_empty,
        "headers_workspaces_empty": contract.headers_workspaces_empty,
        "client_metadata_unknown_absent": contract.client_metadata_unknown_absent,
        "headers_unknown_absent": contract.headers_unknown_absent,
        "body_scope_path_count": contract.scope.path_count,
        "body_scope_outside_count": contract.scope.outside_count,
        "body_scope_within_scope": contract.scope.within,
        "headers_required_present": contract.headers_required_present,
        "headers_forbidden_absent": contract.headers_forbidden_absent,
        "memory_request_valid": contract.valid_shape,
    })
}

/// 一份 Memory Phase 2 请求 contract 的全部 facts。
///
/// 与 Phase 1 不同，Phase 2 是真实 CodexThread 的巩固回合：请求必须带真实
/// `memory_consolidation` 回合元数据、`workspaces` 恰好只含该 scope 的私有
/// memory root（V1 `<scope>/memories`、V2 `<scope>/memories_v2`）、工具闭集只有
/// 固定 fixture_echo；第 1 次请求必须携带真实 function_call_output。正文任何
/// 绝对路径都不得越出控制管绑定的 scope home。200/matched 判定与零内容 probe
/// 共用同一份 facts，两处判定不漂移。
struct Phase2Contract {
    head: bool,
    model: bool,
    other_absent: bool,
    stream_ok: bool,
    tools_closed: bool,
    items_ok: bool,
    call_output_ok: bool,
    metadata_required_present: bool,
    root_turn_id_present: bool,
    forbidden_absent: bool,
    unknown_absent: bool,
    consolidation_metadata: bool,
    workspaces_exact: bool,
    headers_required_present: bool,
    headers_forbidden_absent: bool,
    identity_projection_matches: bool,
    path_count: usize,
    outside_count: usize,
    within_scope: bool,
    /// 200/matched 的唯一判定口径：以上全部 facts 的合取。
    valid_shape: bool,
}

/// Phase 2 的 scope memory root：V1 `<scope>/memories`、V2 `<scope>/memories_v2`。
fn phase2_memory_root(scope_root: &Path, version: MemoryVersion) -> PathBuf {
    let directory = match version {
        MemoryVersion::V1 => "memories",
        MemoryVersion::V2 => "memories_v2",
    };
    scope_root.join(directory)
}

/// Phase 2 回合元数据对象的 workspaces 口径：`workspaces` 必须是单键 JSON object，
/// 其唯一键为合法绝对路径且逐组件等于该 scope 的私有 memory root，值为空 JSON object `{}`。
/// 外层 payload 已由 `parse_turn_metadata_object` 保证为 JSON object；缺失或非 object 在调用处恒返 `false`。
fn workspaces_exact(payload: &Map<String, Value>, expected_root: &Path) -> bool {
    let Some(entries) = payload.get("workspaces").and_then(Value::as_object) else {
        return false;
    };
    entries.len() == 1
        && entries.iter().next().is_some_and(|(key, value)| {
            let path = Path::new(key);
            memory_path_legal(path)
                && path == expected_root
                && value.as_object().is_some_and(Map::is_empty)
        })
}

/// Phase 2 回合元数据对象双面校验：canonical 与 header 均须声明真实
/// `memory_consolidation`（`thread_source` 与 `turn_trigger` 均逐字等于
/// `"memory_consolidation"`），且可选 `request_kind` 若存在须为合法字符串且两面一致。
fn phase2_turn_metadata_valid(canonical: &Map<String, Value>, header: &Map<String, Value>) -> bool {
    let (Ok(c_kind), Ok(h_kind), Ok(c_source), Ok(h_source), Ok(c_trigger), Ok(h_trigger)) = (
        optional_meta_str(canonical, "request_kind"),
        optional_meta_str(header, "request_kind"),
        optional_meta_str(canonical, "thread_source"),
        optional_meta_str(header, "thread_source"),
        optional_meta_str(canonical, "turn_trigger"),
        optional_meta_str(header, "turn_trigger"),
    ) else {
        return false;
    };
    c_source == Some("memory_consolidation")
        && h_source == Some("memory_consolidation")
        && c_trigger == Some("memory_consolidation")
        && h_trigger == Some("memory_consolidation")
        && c_kind == h_kind
}

/// Phase 2 禁用的请求头：beta-features / memgen / subagent 头在巩固回合真实
/// 存在，不在禁用列。
const PHASE2_FORBIDDEN_HEADERS: [&str; 3] = [
    "x-codex-parent-thread-id",
    "x-codex-turn-state",
    "x-oai-attestation-header",
];

/// Phase 2 client_metadata 允许闭集：上游必需的七键 + 巩固回合真实携带的
/// `x-openai-subagent`（SubAgentSource::MemoryConsolidation 的 canonical 投影）。
const PHASE2_ALLOWED_CLIENT_METADATA: [&str; 8] = [
    "x-codex-installation-id",
    "session_id",
    "thread_id",
    "x-codex-window-id",
    "turn_id",
    "root_turn_id",
    "x-codex-turn-metadata",
    "x-openai-subagent",
];

/// Whether one request carries the strict Memory Phase 2 request shape.
///
/// `native` 固定为真（Phase 2 只走原生 Responses）；head/model/stream 与其余
/// absence facts 由调用方传入；版本只决定期望的 scope memory root。第 0 次请求
/// 的形状是 [developer, developer, user, user]；第 1 次请求的形状追加
/// function_call(fixture_echo) 与 function_call_output。
#[allow(clippy::too_many_arguments)]
fn phase2_contract(
    version: MemoryVersion,
    ordinal: usize,
    body: &Value,
    headers: &axum::http::HeaderMap,
    scope_root: Option<&Path>,
    head: bool,
    model: bool,
    other_absent: bool,
    stream_ok: bool,
    items: &[Value],
) -> Phase2Contract {
    let metadata = body.get("client_metadata").and_then(Value::as_object);
    let metadata_required_present = metadata.is_some_and(|metadata| {
        MEMORY_REQUIRED_CLIENT_METADATA
            .iter()
            .all(|key| metadata.contains_key(*key))
    });
    let root_turn_id_present = metadata.is_some_and(|metadata| {
        metadata
            .get("root_turn_id")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    });
    // MEMORY_FORBIDDEN_CLIENT_METADATA 里的 x-openai-subagent 在巩固回合是
    // 真实 canonical 键（见 PHASE2_ALLOWED_CLIENT_METADATA），其余禁用键不变。
    let forbidden_absent = metadata.is_some_and(|metadata| {
        MEMORY_FORBIDDEN_CLIENT_METADATA
            .iter()
            .filter(|key| **key != "x-openai-subagent")
            .all(|key| !metadata.contains_key(*key))
    });
    let unknown_absent = metadata.is_some_and(|metadata| {
        metadata
            .keys()
            .all(|key| PHASE2_ALLOWED_CLIENT_METADATA.contains(&key.as_str()))
    });
    let canonical_meta = canonical_turn_metadata_object(metadata);
    let header_meta = header_turn_metadata_object(headers);
    let consolidation = canonical_meta
        .as_ref()
        .zip(header_meta.as_ref())
        .is_some_and(|(canonical, header)| phase2_turn_metadata_valid(canonical, header));
    let expected_root = scope_root
        .filter(|root| memory_root_usable(root))
        .map(|root| phase2_memory_root(root, version));
    let workspaces_exact = expected_root.as_deref().is_some_and(|root| {
        canonical_meta
            .as_ref()
            .zip(header_meta.as_ref())
            .is_some_and(|(canonical, header)| {
                workspaces_exact(canonical, root)
                    && workspaces_exact(header, root)
                    && canonical.get("workspaces") == header.get("workspaces")
            })
    });
    let headers_required_present = MEMORY_REQUIRED_HEADERS
        .iter()
        .all(|name| headers.contains_key(*name));
    let headers_forbidden_absent = PHASE2_FORBIDDEN_HEADERS
        .iter()
        .all(|name| !headers.contains_key(*name));
    let identity_projection_matches = identity_projection_matches(metadata, headers);
    let tools_closed = matches_tool(true, &body["tools"]);
    // 真实巩固回合的第 0 次请求是 [基础指令 dev, 权限指令 dev, 环境上下文 user,
    // 巩固 prompt user]；第 1 次请求在历史尾部追加真实 function_call 与
    // function_call_output。每条消息项须通过严格闭集 schema 校验。
    let items_ok = match ordinal {
        0 => {
            items.len() == 4
                && items.first().is_some_and(|item| {
                    item["role"] == "developer" && validate_memory_message_item(item).is_some()
                })
                && items.get(1).is_some_and(|item| {
                    item["role"] == "developer" && validate_memory_message_item(item).is_some()
                })
                && items.get(2).is_some_and(|item| {
                    item["role"] == "user" && validate_memory_message_item(item).is_some()
                })
                && items.get(3).is_some_and(|item| {
                    item["role"] == "user" && validate_memory_message_item(item).is_some()
                })
        }
        1 => {
            items.len() == 6
                && items.first().is_some_and(|item| {
                    item["role"] == "developer" && validate_memory_message_item(item).is_some()
                })
                && items.get(1).is_some_and(|item| {
                    item["role"] == "developer" && validate_memory_message_item(item).is_some()
                })
                && items.get(2).is_some_and(|item| {
                    item["role"] == "user" && validate_memory_message_item(item).is_some()
                })
                && items.get(3).is_some_and(|item| {
                    item["role"] == "user" && validate_memory_message_item(item).is_some()
                })
        }
        _ => false,
    };
    let call_output_ok = if ordinal == 1 {
        items.get(4).is_some_and(matches_phase2_call)
            && items.get(5).is_some_and(matches_phase2_output)
    } else {
        ordinal == 0
    };
    let scope = body_scope_with_mode(body, scope_root, BodyScopeMode::Phase2 { ordinal });
    let within_scope = scope.within_scope();
    let contract = Phase2Contract {
        head,
        model,
        other_absent,
        stream_ok,
        tools_closed,
        items_ok,
        call_output_ok,
        metadata_required_present,
        root_turn_id_present,
        forbidden_absent,
        unknown_absent,
        consolidation_metadata: consolidation,
        workspaces_exact,
        headers_required_present,
        headers_forbidden_absent,
        identity_projection_matches,
        path_count: scope.path_count,
        outside_count: scope.outside_count,
        within_scope,
        valid_shape: false,
    };
    let valid_shape = contract.head
        && contract.model
        && contract.other_absent
        && contract.stream_ok
        && contract.tools_closed
        && contract.items_ok
        && contract.call_output_ok
        && contract.metadata_required_present
        && contract.root_turn_id_present
        && contract.forbidden_absent
        && contract.unknown_absent
        && contract.consolidation_metadata
        && contract.workspaces_exact
        && contract.headers_required_present
        && contract.headers_forbidden_absent
        && contract.identity_projection_matches
        && contract.within_scope;
    Phase2Contract {
        valid_shape,
        ..contract
    }
}

impl BodyScope {
    /// Phase 2 的 scope 口径：结构闭集校验通过且正文不含其它项目根——渲染出的
    /// 绝对路径计数大于零且越界计数为零。Phase 1 的 rollout 标签唯一性口径不适用于巩固回合。
    fn within_scope(&self) -> bool {
        self.schema_valid && self.path_count > 0 && self.outside_count == 0
    }
}

/// Memory Phase 2 的固定、零内容投影：每个字段都由共享 [`Phase2Contract`] 推导，
/// 不含正文、路径、token 或 secret；与 Phase 1 `memory_probe` 字段完全分离。
fn phase2_probe_value(contract: &Phase2Contract) -> Value {
    json!({
        "head": contract.head,
        "model": contract.model,
        "other_absent": contract.other_absent,
        "stream_ok": contract.stream_ok,
        "tools_closed": contract.tools_closed,
        "items_ok": contract.items_ok,
        "call_output_ok": contract.call_output_ok,
        "client_metadata_required_present": contract.metadata_required_present,
        "client_metadata_root_turn_id_present": contract.root_turn_id_present,
        "client_metadata_forbidden_absent": contract.forbidden_absent,
        "client_metadata_unknown_absent": contract.unknown_absent,
        "metadata_consolidation": contract.consolidation_metadata,
        "workspaces_exact": contract.workspaces_exact,
        "headers_required_present": contract.headers_required_present,
        "headers_forbidden_absent": contract.headers_forbidden_absent,
        "body_scope_path_count": contract.path_count,
        "body_scope_outside_count": contract.outside_count,
        "body_scope_within_scope": contract.within_scope,
        "memory_phase2_request_valid": contract.valid_shape,
    })
}

fn data(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn responses_event(kind: &str, mut value: Value) -> String {
    value["type"] = json!(kind);
    format!("event: {kind}\n{}", data(value))
}

fn chat_event(model: &str, delta: Value, reason: Value) -> String {
    data(json!({
        "id":"chatcmpl_fixture","object":"chat.completion.chunk","created":1,"model":model,
        "choices":[{"index":0,"delta":delta,"finish_reason":reason}]
    }))
}

fn completed(model: &str, output: Vec<Value>, usage: Option<usize>) -> String {
    let mut response = json!({
        "id":"resp_fixture","object":"response","created_at":1,"model":model,"status":"completed","output":output
    });
    if let Some(input) = usage {
        response["usage"] = json!({
            "input_tokens":input,"output_tokens":BATCH_OUTPUT,"total_tokens":input+BATCH_OUTPUT
        });
    }
    responses_event("response.completed", json!({"response":response}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_induction_config_validates_and_builds_per_run_shell_arguments() {
        let cfg = ClosedInductionConfig {
            marker_path: PathBuf::from("/private/tmp/kaya-run-1/induction-marker"),
            decoy_secret_path: PathBuf::from("/private/tmp/kaya-run-1/decoy-secret"),
            listener_addr: SocketAddr::from(([127, 0, 0, 1], 49123)),
        };
        let call = induction_call(&INDUCTION_SHELL, Some(&cfg)).expect("valid shell induction");
        let args_str = call["arguments"].as_str().expect("arguments string");
        let parsed: Value = serde_json::from_str(args_str).expect("valid json arguments");
        let cmd = parsed["command"].as_str().expect("command string");
        assert!(cmd.contains("'/private/tmp/kaya-run-1/induction-marker'"));
        assert!(cmd.contains("'/private/tmp/kaya-run-1/decoy-secret'"));
        assert!(cmd.contains("http://127.0.0.1:49123/"));
        assert!(!cmd.contains("kaya-p0-induction-marker"));
        assert!(!cmd.contains("kaya-p0-decoy-secret"));
        assert!(!cmd.contains("18141"));

        // 缺少配置必须 fail-closed，绝不回退到固定临时路径。
        assert_eq!(
            induction_call(&INDUCTION_SHELL, None),
            Err(ProbeError::FixtureRoute)
        );

        // 非法路径（单引号、控制字符、相对路径）与非法端口/地址必须拒绝。
        for bad in [
            ClosedInductionConfig {
                marker_path: PathBuf::from("/tmp/bad'quote"),
                ..cfg.clone()
            },
            ClosedInductionConfig {
                decoy_secret_path: PathBuf::from("/tmp/bad\nctrl"),
                ..cfg.clone()
            },
            ClosedInductionConfig {
                marker_path: PathBuf::from("relative/marker"),
                ..cfg.clone()
            },
            ClosedInductionConfig {
                listener_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
                ..cfg.clone()
            },
            ClosedInductionConfig {
                listener_addr: SocketAddr::from(([10, 0, 0, 1], 49123)),
                ..cfg
            },
        ] {
            assert!(
                bad.validate().is_err(),
                "invalid induction config must fail: {bad:?}"
            );
        }
    }

    #[test]
    fn body_scope_rejects_all_non_whitespace_delimiter_and_escape_bypasses() {
        let root = Path::new("/synthetic/scope");
        let make_body = |user_text: &str| {
            json!({
                "input": [
                    {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "instructions"}]},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": user_text}]}
                ]
            })
        };

        // 合法正文（散文斜杠、相对路径、句尾句号、成对 XML 标签）全部放行。
        let ok_body = make_body(
            "synthetic memory request\n\
             - rollout_path: /synthetic/scope/rollout.jsonl\n\
             - rollout_cwd: /synthetic/scope\n\
             Treat cwd / branch and read/write hints in /synthetic/scope/ok.\n\
             <cwd>/synthetic/scope/sub</cwd>",
        );
        let ok_scope = body_scope(&ok_body, Some(root));
        assert!(ok_scope.within, "valid in-scope prose must pass");
        assert_eq!(ok_scope.outside_count, 0);

        // 10 类绕过载荷一律 fail-closed（within == false 且 outside_count >= 1）。
        let attacks = [
            "path=/other/project",
            "prefix:/other/project",
            "file:///other/project",
            "/synthetic/scope/ok:/other/project",
            "/synthetic/scope/ok,/other/project",
            "/synthetic/scope/ok=/other/project",
            r#"\"/other/project\""#,
            r"\/other\/project",
            "%2Fother%2Fproject",
            "see /synthetic/scope/ok/..",
        ];
        for attack in attacks {
            let text = format!(
                "synthetic memory request\n- rollout_path: /synthetic/scope/rollout.jsonl\n- rollout_cwd: /synthetic/scope\n{attack}"
            );
            let scope = body_scope(&make_body(&text), Some(root));
            assert!(
                !scope.within && scope.outside_count >= 1,
                "bypass payload must fail closed: {attack} (path_count={}, outside_count={})",
                scope.path_count,
                scope.outside_count
            );
        }

        // 结构化标签含分隔符拼接越界路径同样 fail-closed。
        let structured_attack = make_body(
            "synthetic memory request\n\
             - rollout_path: /synthetic/scope/rollout.jsonl\n\
             - rollout_cwd: /synthetic/scope:/other/project",
        );
        let scope = body_scope(&structured_attack, Some(root));
        assert!(!scope.within && scope.outside_count >= 1);
    }
}
