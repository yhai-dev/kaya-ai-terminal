//! Responses → ChatCompletions 单向适配(2026-10-19 Task 6)。
//!
//! 设计:`docs/superpowers/specs/2026-10-19-agent-gateway-full-catalog-takeover-design.md`
//! §5.5;实施依据
//! `.superpowers/sdd/2026-10-19-agent-gateway-full-catalog-takeover/task-6-brief.md`。
//!
//! 三个入口:
//! - [`responses_request_to_chat`]:入站 Responses 请求体 → Chat 请求体。调用方
//!   (网关转发层)已把 `model` 重写成上游模型 id。
//! - [`chat_response_to_responses`]:非流式 Chat 响应 → Responses 响应;`model`
//!   传回入站别名,让客户端看到自己请求的名字。
//! - [`ChatSseToResponses`]:流式 Chat SSE → Responses SSE,按**字节**缓冲,
//!   上游把事件或多字节 UTF-8 字符切在任意 chunk 边界都安全。
//!
//! 纪律:纯形状转换，不读 keychain / vault / 网络，不落日志。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

// 单事件缓冲与整条流的累计分别限额:有数据的异常上游不会触发 idle 超时。
// 2026-10-27:`pub(crate)` —— 新增的两个适配形态(Chat↔Responses /
// Anthropic↔Responses)复用同一张限额表与同一对 SSE 切分/成帧 helper,
// 避免第二份副本漂移。
//
// **1 MiB 的由来**:ChatGPT 上游的 `response.completed` 会**回显完整工具表**
// (工具多时该事件本身可达数百 KiB),旧的小上限会把这类**合法**完成事件
// 误判成上游流失败(客户端收到错误终帧、请求被记成 upstream_error)。
// 提到 1 MiB 后正常放行;超限仍是有界拒绝 —— 只发错误终帧、绝不补成功
// 终帧,不会让异常上游无换行流撑爆内存。
//
// **与还原层的 1 MiB 是两笔独立预算**:这里的 1 MiB 约束的是**适配流单个
// SSE 事件的字节数**(上游单条事件的规模);还原层的 1 MiB
// (`restore_json::MAX_PENDING_BYTES`)约束的是**待决事件与参数滑窗的数值
// 规模**(还原态本身的堆积)。两者互不换算、互不放宽:事件放行不代表还原
// 层的待决预算变大,还原层超限也不改变这里的单事件上限。
pub(crate) const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;

/// 适配失败分类。网关转发层据此映射错误哨兵:`Unsupported` → 400
/// `kaya_gateway_adapter_unsupported`;`InvalidRequest` / `Upstream` →
/// 400/502 `kaya_gateway_adapter_failed`(不透传上游细节)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    /// 入站请求形状无法映射成 Chat 请求。
    InvalidRequest(String),
    /// 形状可识别但本轮不支持(如 `previous_response_id`,网关无服务端状态)。
    Unsupported(String),
    /// 上游响应 / 流式事件无法解析。
    Upstream(String),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(msg) => write!(f, "invalid responses request: {msg}"),
            Self::Unsupported(field) => write!(f, "unsupported responses field: {field}"),
            Self::Upstream(msg) => write!(f, "invalid chat upstream payload: {msg}"),
        }
    }
}

impl std::error::Error for AdapterError {}

/// Responses developer 指令在目标 Chat 上游的角色契约。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeveloperRolePolicy {
    /// 未知或原生支持 developer 的上游保持指令层级不变。
    #[default]
    Preserve,
    /// 只接受 system 的上游使用同级指令角色，不调整消息位置。
    System,
}

/// 由网关按明确的 Chat 上游契约选择。未知/自定义上游保持传统兼容形状。
#[derive(Clone, Copy, Default)]
pub struct ChatAdapterOptions {
    pub max_completion_tokens: bool,
    pub multimodal_tool_output: bool,
    pub prompt_cache: bool,
    pub deepseek_chat: bool,
    pub openai_chat: bool,
    pub developer_role: DeveloperRolePolicy,
    /// 内置 `/chat` 跟随默认（空模型 id）时省略 `"model"` 键，让服务端按默认模型路由。
    pub omit_empty_model: bool,
    /// 将 `system` / `assistant` 的纯文本内容数组扁平化为字符串，兼容 DeepSeek 等全部上游。
    pub flatten_text_only_system_assistant: bool,
}

/// Responses 请求体 → Chat 请求体(调用方已完成别名重写,`model` 即上游模型 id)。
///
/// 映射(spec §5.5):`instructions` → 首条 system;`input`(字符串 / message /
/// function_call / function_call_output 项)→ `messages`;`max_output_tokens` →
/// `max_tokens`;`temperature` / `top_p` / `stream` / `parallel_tool_calls` 同名;
/// `tools`(function 形态)→ Chat tools;`tool_choice` 对象形态改写;
/// `text.format` → `response_format`。
///
/// 失败分类:`previous_response_id` 非空 → [`AdapterError::Unsupported`](网关无
/// 服务端状态,链式对话不可支持);body / `input` / `tools` 等结构不可映射 →
/// [`AdapterError::InvalidRequest`]。`reasoning.effort` 映射到 `reasoning_effort`。
pub fn responses_request_to_chat(body: &[u8]) -> Result<Vec<u8>, AdapterError> {
    responses_request_to_chat_with_options(body, ChatAdapterOptions::default())
}

pub fn responses_request_to_chat_with_options(
    body: &[u8],
    options: ChatAdapterOptions,
) -> Result<Vec<u8>, AdapterError> {
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::InvalidRequest(format!("body is not valid JSON: {e}")))?;
    let request = responses_request_value_to_chat(&parsed, options)?;
    serde_json::to_vec(&request)
        .map_err(|e| AdapterError::InvalidRequest(format!("cannot encode chat body: {e}")))
}

pub(in crate::gateway) fn responses_request_value_to_chat(
    parsed: &Value,
    options: ChatAdapterOptions,
) -> Result<Value, AdapterError> {
    let obj = parsed
        .as_object()
        .ok_or_else(|| AdapterError::InvalidRequest("body must be a JSON object".into()))?;
    reject_server_history(obj)?;

    let mut chat = Map::new();
    if let Some(model) = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !(options.omit_empty_model && model.is_empty()))
    {
        chat.insert("model".into(), Value::String(model.to_string()));
    }
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = obj.get("instructions").and_then(Value::as_str) {
        messages.push(json!({"role": "system", "content": instructions}));
    }
    match obj.get("input") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => messages.push(json!({"role": "user", "content": text})),
        Some(Value::Array(items)) => {
            for item in items {
                convert_input_item(item, &mut messages, options)?;
            }
        }
        Some(_) => {
            return Err(AdapterError::InvalidRequest(
                "input must be a string or an array of items".into(),
            ));
        }
    }
    chat.insert("messages".into(), Value::Array(messages));
    copy_chat_request_controls(obj, &mut chat, options);
    if let Some(choice) = obj.get("tool_choice") {
        chat.insert("tool_choice".into(), convert_tool_choice(choice)?);
    }
    if let Some(tools) = obj.get("tools") {
        chat.insert("tools".into(), convert_tools(tools)?);
    }
    if let Some(format) = obj.get("text").and_then(|t| t.get("format")) {
        chat.insert(
            "response_format".into(),
            convert_text_format(format, options)?,
        );
    }
    Ok(Value::Object(chat))
}

/// Codex 内部入口(2026-11-21 Task 3):已认证 `agent_id == "codex"` 且适配
/// 形态为 ResponsesToChat 时,网关转发层调用本函数替代
/// [`responses_request_to_chat`]。只做数据形状转换,不执行任何工具、不
/// 放松客户端侧授权。
///
/// 与通用入口的差异(全部请求级、无全局状态、无模型 / host 猜测):
/// - `tools` 里恰好一个 `custom apply_patch` 且无普通同名 function 时,
///   把它精确包成 Chat function `{name:"apply_patch", parameters:{type:
///   "object", properties:{input:{type:"string"}}, required:["input"],
///   additionalProperties:false}}`(描述保留并说明 input 是完整原始 patch
///   文本;`format` 不上游),并置位返回的桥接标记;
/// - 可选搜索声明 `tool_search` / `web_search` 与 `multi_agent_v1` namespace
///   声明在缺省 / `auto` / `none` 或指定可转换的默认 namespace 工具时整组
///   省略(不拍平多 Agent);其余 namespace 的 function 声明按请求级固定
///   别名展平(组名 `""` / `functions` 是默认 namespace,成员保留原名);
/// - 历史 `function_call` / `function_call_output` 的默认 namespace 保持原名,
///   非默认 namespace 使用同一固定别名并校验 `call_id` 配对;`multi_agent_v1`
///   历史仍拒绝,历史引用不把别名加入本轮可执行工具集合;
/// - 显式具名 `tool_choice` 兼容平铺与嵌套 Chat 形态,内外 namespace 归一化
///   后必须一致,非默认目标必须是本轮已声明工具;整组 namespace 选择拒绝;
/// - `tool_choice:{type:"custom",name:"apply_patch"}` 仅在声明有效时改写
///   为对应 Chat function;
/// - 历史 `custom_tool_call` / `custom_tool_call_output` 只做形状往返
///   (名称必须精确是 `apply_patch`,原始 input 字符串包进同一个 JSON
///   `{input}`),**不**因此激活回程桥接。
///
/// 返回值 = (Chat 请求体, apply_patch 桥接标记)。标记只描述本次请求,
/// 回程解包由转发层按它开启。
pub fn codex_responses_request_to_chat(body: &[u8]) -> Result<(Vec<u8>, bool), AdapterError> {
    codex_responses_request_to_chat_with_options(body, ChatAdapterOptions::default())
}

pub fn codex_responses_request_to_chat_with_options(
    body: &[u8],
    options: ChatAdapterOptions,
) -> Result<(Vec<u8>, bool), AdapterError> {
    let context = codex_responses_request_to_chat_context(body, options)?;
    Ok((context.body, context.apply_patch_bridge))
}

/// Codex 请求转换的结构化上下文(2026-11-25 Task 2)。
///
/// `body` 是 Chat 请求体;`apply_patch_bridge` 是既有请求级标记;`tool_map`
/// 是请求级 namespace 映射 —— 回程只按**本轮声明**的别名恢复原始
/// `(namespace, name)`,历史引用不激活可执行资格。上下文只存活于本次请求
/// 转换,不落盘、不进日志、不跨请求共享;刻意不实现 `Debug`,正文与工具
/// 身份不得被误格式化进日志。
#[derive(Clone)]
pub(crate) struct CodexChatRequest {
    pub(crate) body: Vec<u8>,
    pub(crate) apply_patch_bridge: bool,
    pub(crate) tool_map: CodexToolMap,
}

/// 两阶段转换(2026-11-25 Task 2):先用请求级 [`CodexToolMap`] 收集工具声明、
/// 历史 namespaced 身份与显式选择目标,再用同一映射转换 `input` /
/// `tool_choice`。
///
/// 只解析一次 body;不存在第二次完整解析、全局映射或跨请求缓存。
pub(crate) fn codex_responses_request_to_chat_context(
    body: &[u8],
    options: ChatAdapterOptions,
) -> Result<CodexChatRequest, AdapterError> {
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::InvalidRequest(format!("body is not valid JSON: {e}")))?;
    let (request, apply_patch_bridge, tool_map) =
        codex_responses_request_value_to_chat(&parsed, options)?;
    let body = serde_json::to_vec(&request)
        .map_err(|e| AdapterError::InvalidRequest(format!("cannot encode chat body: {e}")))?;
    Ok(CodexChatRequest {
        body,
        apply_patch_bridge,
        tool_map,
    })
}

pub(in crate::gateway) fn codex_responses_request_value_to_chat(
    parsed: &Value,
    options: ChatAdapterOptions,
) -> Result<(Value, bool, CodexToolMap), AdapterError> {
    let obj = parsed
        .as_object()
        .ok_or_else(|| AdapterError::InvalidRequest("body must be a JSON object".into()))?;
    reject_server_history(obj)?;

    let mut chat = Map::new();
    if let Some(model) = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !(options.omit_empty_model && model.is_empty()))
    {
        chat.insert("model".into(), Value::String(model.to_string()));
    }
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = obj.get("instructions").and_then(Value::as_str) {
        messages.push(json!({"role": "system", "content": instructions}));
    }
    // tools 先于 input / tool_choice 转换:本轮声明集合是历史引用与显式选择
    // 的冲突闸与可恢复资格来源。
    let mut tool_map = CodexToolMap::default();
    let mut apply_patch_bridge = false;
    let mut dropped_optional_capability = false;
    let converted_tools = match obj.get("tools") {
        Some(tools) => {
            let (converted, bridge, dropped) = codex_convert_tools(tools, &mut tool_map)?;
            apply_patch_bridge = bridge;
            dropped_optional_capability = dropped;
            Some(converted)
        }
        None => None,
    };
    // 阶段一:只登记历史与显式选择中的 namespaced 身份,不加入 declared 集合。
    // 即使某工具只出现在历史而本轮未重新声明,也能算出同一固定别名。
    let mut namespaced_calls: HashMap<String, CodexToolIdentity> = HashMap::new();
    if let Some(Value::Array(items)) = obj.get("input") {
        for item in items {
            codex_collect_input_identity(item, &mut tool_map, &mut namespaced_calls)?;
        }
    }
    if let Some(choice) = obj.get("tool_choice") {
        codex_collect_choice_identity(choice, &mut tool_map)?;
    }
    // 阶段二:用同一映射转换历史;call_id 配对表只做前向校验。
    let mut custom_call_ids: HashSet<String> = HashSet::new();
    let mut seen_namespaced_calls: HashSet<String> = HashSet::new();
    match obj.get("input") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => messages.push(json!({"role": "user", "content": text})),
        Some(Value::Array(items)) => {
            let mut reasoning = String::new();
            for item in items {
                let kind = item.get("type").and_then(Value::as_str);
                if kind == Some("reasoning") {
                    if let Some(text) = responses_reasoning_text(item) {
                        reasoning.push_str(&text);
                    }
                    continue;
                }
                let previous_assistant = messages.len().checked_sub(1);
                if codex_convert_input_item(
                    item,
                    &mut messages,
                    &mut custom_call_ids,
                    options,
                    &tool_map,
                    &namespaced_calls,
                    &mut seen_namespaced_calls,
                )? {
                    let assistant = messages
                        .len()
                        .checked_sub(1)
                        .filter(|index| messages[*index]["role"] == "assistant");
                    append_chat_reasoning(
                        &mut messages,
                        assistant.or(previous_assistant),
                        &mut reasoning,
                    );
                }
            }
            let last = messages.len().checked_sub(1);
            append_chat_reasoning(&mut messages, last, &mut reasoning);
        }
        Some(_) => {
            return Err(AdapterError::InvalidRequest(
                "input must be a string or an array of items".into(),
            ));
        }
    }
    chat.insert("messages".into(), Value::Array(messages));
    copy_chat_request_controls(obj, &mut chat, options);
    if let Some(tools) = converted_tools {
        chat.insert("tools".into(), tools);
    }
    if let Some(choice) = obj.get("tool_choice") {
        chat.insert(
            "tool_choice".into(),
            codex_convert_tool_choice(
                choice,
                apply_patch_bridge,
                dropped_optional_capability,
                &tool_map,
            )?,
        );
    }
    if let Some(format) = obj.get("text").and_then(|t| t.get("format")) {
        chat.insert(
            "response_format".into(),
            convert_text_format(format, options)?,
        );
    }
    Ok((Value::Object(chat), apply_patch_bridge, tool_map))
}

fn append_chat_reasoning(messages: &mut [Value], index: Option<usize>, reasoning: &mut String) {
    if !reasoning.is_empty() {
        if let Some(index) = index.filter(|index| messages[*index]["role"] == "assistant") {
            let message = &mut messages[index];
            let previous = message["reasoning_content"].as_str().unwrap_or("");
            message["reasoning_content"] = json!(format!("{previous}{reasoning}"));
        }
        reasoning.clear();
    }
}

fn reject_server_history(obj: &Map<String, Value>) -> Result<(), AdapterError> {
    for key in ["previous_response_id", "conversation"] {
        if obj.get(key).is_some_and(|v| !v.is_null()) {
            return Err(AdapterError::Unsupported(key.into()));
        }
    }
    Ok(())
}

fn copy_chat_request_controls(
    obj: &Map<String, Value>,
    chat: &mut Map<String, Value>,
    options: ChatAdapterOptions,
) {
    if let Some(value) = obj.get("max_output_tokens") {
        let limit = if options.max_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        chat.insert(limit.into(), value.clone());
    }
    for key in ["temperature", "top_p", "stream", "parallel_tool_calls"] {
        if let Some(value) = obj.get(key) {
            chat.insert(key.into(), value.clone());
        }
    }
    if options.prompt_cache {
        for key in ["prompt_cache_key", "prompt_cache_retention"] {
            if let Some(value) = obj.get(key) {
                chat.insert(key.into(), value.clone());
            }
        }
    }
    if options.openai_chat {
        // 两种 Fast 取值均在官方 Chat/Responses 契约中，保留请求值。
        if let Some(tier @ ("fast" | "priority")) = obj.get("service_tier").and_then(Value::as_str)
        {
            chat.insert("service_tier".into(), json!(tier));
        }
        if let Some(verbosity @ ("low" | "medium" | "high")) = obj
            .get("text")
            .and_then(|text| text.get("verbosity"))
            .and_then(Value::as_str)
        {
            chat.insert("verbosity".into(), json!(verbosity));
        }
    }
    if let Some(effort) = obj
        .get("reasoning")
        .and_then(|value| value.get("effort"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        chat.insert("reasoning_effort".into(), json!(effort));
    }
}

/// 仅采用 Responses 同协议回放的推理正文。摘要和加密项没有 Chat 等价物。
pub(super) fn responses_reasoning_text(item: &Value) -> Option<String> {
    if item
        .get("encrypted_content")
        .is_some_and(|value| !value.is_null())
    {
        return None;
    }
    let text: String = item
        .get("content")?
        .as_array()?
        .iter()
        .filter(|part| part["type"] == "reasoning_text")
        .filter_map(|part| part["text"].as_str())
        .collect();
    (!text.is_empty()).then_some(text)
}

/// 把一条 Chat tool_call 并进 messages:同一轮的并行调用必须属于同一条
/// assistant 消息,后面才能连续接各自的 tool 结果(与
/// [`convert_input_item`] 的 function_call 分组同口径)。
fn push_tool_call(messages: &mut Vec<Value>, tool_call: Value) {
    if let Some(message) = messages
        .last_mut()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
    {
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            calls.push(tool_call);
        } else {
            message["tool_calls"] = json!([tool_call]);
        }
    } else {
        messages.push(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [tool_call],
        }));
    }
}

/// Codex namespace 规范化(2026-11-25 Task 2):缺省、`null`、空字符串与
/// `functions` 都是默认 namespace;其它字符串是显式 namespace;其余类型
/// 结构非法,拒绝而不是猜。
pub(in crate::gateway) fn parse_codex_namespace(
    value: Option<&Value>,
) -> Result<Option<&str>, AdapterError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) if name.is_empty() || name == "functions" => Ok(None),
        Some(Value::String(name)) => Ok(Some(name.as_str())),
        _ => Err(AdapterError::InvalidRequest(
            "invalid tool namespace".into(),
        )),
    }
}

/// custom 工具没有 Chat 等价形态,只接受默认 namespace。
fn require_default_codex_tool_namespace(namespace: Option<&Value>) -> Result<(), AdapterError> {
    match parse_codex_namespace(namespace)? {
        None => Ok(()),
        Some(_) => Err(AdapterError::InvalidRequest(
            "tool namespace has no chat.completions equivalent".into(),
        )),
    }
}

/// 阶段一输入预扫描(2026-11-25 Task 2):登记历史 namespaced
/// `function_call` 身份与默认名占位,并建立 `call_id` 配对表。
///
/// 只登记引用(`register`,不写 declared 集合);`multi_agent_v1` 历史保持
/// 拒绝;同一 `call_id` 被不同 namespaced 身份复用拒绝。
fn codex_collect_input_identity(
    item: &Value,
    map: &mut CodexToolMap,
    namespaced_calls: &mut HashMap<String, CodexToolIdentity>,
) -> Result<(), AdapterError> {
    let Some(obj) = item.as_object() else {
        return Ok(());
    };
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| (obj.contains_key("role") && obj.contains_key("content")).then_some("message"));
    if kind != Some("function_call") {
        return Ok(());
    }
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
    let Some(namespace) = parse_codex_namespace(obj.get("namespace"))? else {
        // 默认 namespace 的历史名参与别名冲突闸(只占位,不声明)。
        if !name.is_empty() {
            map.reserve_default(name)?;
        }
        return Ok(());
    };
    if namespace == "multi_agent_v1" {
        return Err(AdapterError::InvalidRequest(
            "multi_agent_v1 tool history has no chat.completions equivalent".into(),
        ));
    }
    map.register(namespace, name)?;
    let identity = CodexToolIdentity {
        namespace: namespace.to_string(),
        name: name.to_string(),
    };
    let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
    match namespaced_calls.get(call_id) {
        Some(existing) if existing != &identity => Err(AdapterError::InvalidRequest(
            "namespaced function call reuses its call_id with another identity".into(),
        )),
        Some(_) => Ok(()),
        None => {
            namespaced_calls.insert(call_id.to_string(), identity);
            Ok(())
        }
    }
}

/// Codex 历史项:与 [`convert_input_item`] 相同,外加 custom_tool_call /
/// custom_tool_call_output 的形状往返(见 [`codex_responses_request_to_chat`])。
///
/// 普通 `function_call` 的默认 namespace 保留原名,非默认 namespace 使用
/// 阶段一登记好的固定别名;`function_call_output` 的显式非默认 namespace
/// 必须与同 `call_id` 的 namespaced 调用精确匹配。
fn codex_convert_input_item(
    item: &Value,
    messages: &mut Vec<Value>,
    custom_call_ids: &mut HashSet<String>,
    options: ChatAdapterOptions,
    tool_map: &CodexToolMap,
    namespaced_calls: &HashMap<String, CodexToolIdentity>,
    seen_namespaced_calls: &mut HashSet<String>,
) -> Result<bool, AdapterError> {
    let obj = item
        .as_object()
        .ok_or_else(|| AdapterError::InvalidRequest("input items must be objects".into()))?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| (obj.contains_key("role") && obj.contains_key("content")).then_some("message"));
    match kind {
        Some("message") => push_input_message(messages, obj, options),
        Some("function_call") => {
            let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
            let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = obj.get("arguments").and_then(Value::as_str).unwrap_or("");
            let function_name = match parse_codex_namespace(obj.get("namespace"))? {
                None => name.to_string(),
                Some(namespace) => {
                    let alias = tool_map.registered_alias(namespace, name)?;
                    seen_namespaced_calls.insert(call_id.to_string());
                    alias
                }
            };
            push_tool_call(
                messages,
                json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": function_name, "arguments": arguments},
                }),
            );
        }
        Some("function_call_output") => {
            // 缺省 namespace 按 Responses 现状接受;显式非默认 namespace 必须
            // 与此前(本数组更早位置)同 call_id 的 namespaced 调用精确匹配。
            if let Some(namespace) = parse_codex_namespace(obj.get("namespace"))? {
                let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
                let matched = seen_namespaced_calls.contains(call_id)
                    && namespaced_calls
                        .get(call_id)
                        .is_some_and(|identity| identity.namespace == namespace);
                if !matched {
                    return Err(AdapterError::InvalidRequest(
                        "function_call_output namespace does not match its function_call".into(),
                    ));
                }
            }
            let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": convert_function_output(obj.get("output"), options)?,
            }));
        }
        Some("custom_tool_call") => {
            require_default_codex_tool_namespace(obj.get("namespace"))?;
            // 只认 apply_patch:其他 custom 工具没有 Chat 等价形态,拒绝而不是
            // 静默降级(与通用入口对未知工具类型的纪律一致)。
            if obj.get("name").and_then(Value::as_str) != Some("apply_patch") {
                return Err(AdapterError::InvalidRequest(
                    "custom_tool_call name must be exactly apply_patch".into(),
                ));
            }
            let call_id = obj
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    AdapterError::InvalidRequest(
                        "custom_tool_call needs a non-empty call_id".into(),
                    )
                })?;
            let input = obj.get("input").and_then(Value::as_str).ok_or_else(|| {
                AdapterError::InvalidRequest("custom_tool_call input must be a string".into())
            })?;
            // 原始 input 字符串包进同一个 JSON {input},以 Chat function
            // tool_call 身份与同轮普通 function call 共用分组。
            let arguments = json!({"input": input}).to_string();
            custom_call_ids.insert(call_id.to_string());
            push_tool_call(
                messages,
                json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": "apply_patch", "arguments": arguments},
                }),
            );
        }
        Some("custom_tool_call_output") => {
            require_default_codex_tool_namespace(obj.get("namespace"))?;
            let call_id = obj
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    AdapterError::InvalidRequest(
                        "custom_tool_call_output needs a non-empty call_id".into(),
                    )
                })?;
            if !custom_call_ids.contains(call_id) {
                return Err(AdapterError::InvalidRequest(
                    "custom_tool_call_output has no matching custom_tool_call".into(),
                ));
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": convert_function_output(obj.get("output"), options)?,
            }));
        }
        Some("compaction" | "compaction_summary" | "context_compaction") => {
            return Err(AdapterError::Unsupported("input.compaction".into()));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Responses `input` 数组项 → Chat message 追加。
///
/// message 项:文本 part(`input_text` / `output_text`)→ Chat text part,
/// `input_image` → `image_url` part,未知 part 静默丢弃;`function_call` →
/// assistant + `tool_calls`;`function_call_output` → `tool` message。
/// 其余类型(reasoning / web_search_call 等历史项)无 Chat 对应,静默丢弃。
fn convert_input_item(
    item: &Value,
    messages: &mut Vec<Value>,
    options: ChatAdapterOptions,
) -> Result<(), AdapterError> {
    let obj = item
        .as_object()
        .ok_or_else(|| AdapterError::InvalidRequest("input items must be objects".into()))?;
    // Responses 的 EasyInputMessage 允许省略 type;按 role/content 识别,
    // 否则一个合法的多轮请求会被静默转换成空 messages。
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| (obj.contains_key("role") && obj.contains_key("content")).then_some("message"));
    match kind {
        Some("message") => push_input_message(messages, obj, options),
        Some("function_call") => {
            let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
            let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = obj.get("arguments").and_then(Value::as_str).unwrap_or("");
            let tool_call = json!({
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            });
            push_tool_call(messages, tool_call);
        }
        Some("function_call_output") => {
            let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": convert_function_output(obj.get("output"), options)?,
            }));
        }
        Some("compaction" | "compaction_summary" | "context_compaction") => {
            return Err(AdapterError::Unsupported("input.compaction".into()));
        }
        _ => {}
    }
    Ok(())
}

fn push_input_message(
    messages: &mut Vec<Value>,
    obj: &Map<String, Value>,
    options: ChatAdapterOptions,
) {
    let mut message = convert_input_message(obj, options);
    let Some(previous) = messages.last_mut().filter(|previous| {
        message["role"] == "assistant"
            && previous["role"] == "assistant"
            && previous["tool_calls"].is_array()
    }) else {
        messages.push(message);
        return;
    };
    if let Value::String(refusal) = message["refusal"].take() {
        let mut previous_refusal = previous["refusal"].as_str().unwrap_or("").to_owned();
        previous_refusal.push_str(&refusal);
        previous["refusal"] = json!(previous_refusal);
    }
    // Responses 允许先输出 function_call，再输出同轮 assistant 文本。
    // Chat 需要 tool 结果紧跟相应 assistant 调用，故把同轮文本留在该调用消息内。
    match (&mut previous["content"], message["content"].take()) {
        (_, Value::Null) => {}
        (content @ Value::Null, next) => *content = next,
        (Value::String(content), Value::String(next)) => content.push_str(&next),
        (content, next) => {
            let into_parts = |value| match value {
                Value::String(text) => vec![json!({"type":"text","text":text})],
                Value::Array(parts) => parts,
                _ => Vec::new(),
            };
            let mut parts = into_parts(content.take());
            parts.extend(into_parts(next));
            *content = Value::Array(parts);
        }
    }
}

/// 将 Responses 消息按目标 Chat 供应商可表达的角色和载体改写。
fn convert_input_message(obj: &Map<String, Value>, options: ChatAdapterOptions) -> Value {
    let role = obj.get("role").and_then(Value::as_str).unwrap_or("user");
    // 角色改写不调整历史位置；DeepSeek 的 assistant/system 内容另按
    // deepseek_chat 契约转为字符串，user/tool 仍可携带媒体。
    let role = if options.developer_role == DeveloperRolePolicy::System && role == "developer" {
        "system"
    } else {
        role
    };
    let content = match obj.get("content") {
        Some(Value::String(text)) => json!(text),
        Some(Value::Array(parts))
            if matches!(role, "assistant" | "system")
                && (options.deepseek_chat
                    || (options.flatten_text_only_system_assistant
                        && !parts.iter().any(|part| {
                            part.get("type").and_then(Value::as_str) == Some("input_image")
                        }))) =>
        {
            json!(parts
                .iter()
                .filter(|part| matches!(part["type"].as_str(), Some("input_text" | "output_text")))
                .filter_map(|part| part["text"].as_str())
                .collect::<String>())
        }
        Some(Value::Array(parts)) => Value::Array(convert_content_parts(parts)),
        _ => Value::Null,
    };
    let mut message = json!({"role":role, "content":content});
    if role == "assistant" {
        if let Some(parts) = obj.get("content").and_then(Value::as_array) {
            let mut refusals = parts.iter().filter_map(super::response_refusal).peekable();
            if refusals.peek().is_some() {
                message["refusal"] = json!(refusals.collect::<String>());
            }
        }
    }
    message
}

/// Responses 多模态文本块 → Chat text part;图片块 → Chat `image_url` part。
fn convert_content_parts(parts: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("input_text") | Some("output_text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push(json!({"type": "text", "text": text}));
                }
            }
            Some("input_image") => {
                out.extend(convert_responses_image(part));
            }
            _ => {}
        }
    }
    out
}

fn convert_responses_image(part: &Value) -> Option<Value> {
    let url = part.get("image_url")?.as_str()?;
    let mut image = json!({"type":"image_url", "image_url":{"url":url}});
    if let Some(detail) = part.get("detail") {
        image["image_url"]["detail"] = detail.clone();
    }
    Some(image)
}

/// 远程图片只接受明确的 HTTP(S) URL，保留原 URL 拼写以免破坏签名。
pub(super) fn is_remote_image_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if (!scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https"))
        || authority.is_empty()
        || authority.contains('@')
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control() || byte == b'\\')
    {
        return false;
    }
    url::Url::parse(value)
        .is_ok_and(|url| url.has_host() && url.username().is_empty() && url.password().is_none())
}

pub(super) fn is_tool_image_url(value: &str) -> bool {
    // data URL 已由入站精确媒体载体校验。
    value
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
        || is_remote_image_url(value)
}

/// 文本输出保留兼容形状。只有明确支持媒体工具输出的 Chat 上游才接图片。
fn convert_function_output(
    output: Option<&Value>,
    options: ChatAdapterOptions,
) -> Result<Value, AdapterError> {
    match output {
        Some(Value::String(text)) => Ok(json!(text)),
        Some(Value::Array(items)) => {
            let mut parts = Vec::with_capacity(items.len());
            let mut texts = Vec::new();
            let mut multimodal = false;
            for part in items {
                match part.get("type").and_then(Value::as_str) {
                    Some("input_text" | "output_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            texts.push(text);
                            parts.push(json!({"type":"text", "text":text}));
                        }
                    }
                    Some("input_image") if options.multimodal_tool_output => {
                        let image = convert_responses_image(part)
                            .filter(|image| {
                                image["image_url"]["url"]
                                    .as_str()
                                    .is_some_and(is_tool_image_url)
                            })
                            .ok_or_else(|| {
                                AdapterError::Unsupported(
                                    "function_call_output.output.input_image".into(),
                                )
                            })?;
                        multimodal = true;
                        parts.push(image);
                    }
                    _ => {
                        return Err(AdapterError::Unsupported(
                            "function_call_output.output".into(),
                        ))
                    }
                }
            }
            Ok(if multimodal {
                Value::Array(parts)
            } else {
                json!(texts.join("\n"))
            })
        }
        Some(other) if !other.is_null() => Ok(json!(other.to_string())),
        _ => Ok(json!("")),
    }
}

/// Responses `tools` → Chat tools。只支持 function 工具;其它类型(如内置
/// web_search)没有 Chat 等价形态,拒绝而不是静默降级。
fn convert_tools(tools: &Value) -> Result<Value, AdapterError> {
    let entries = tools
        .as_array()
        .ok_or_else(|| AdapterError::InvalidRequest("tools must be an array".into()))?;
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let obj = entry
            .as_object()
            .ok_or_else(|| AdapterError::InvalidRequest("tool entries must be objects".into()))?;
        if let Some(kind) = obj.get("type").and_then(Value::as_str) {
            if kind != "function" {
                return Err(AdapterError::InvalidRequest(format!(
                    "tool type {kind} has no chat.completions equivalent"
                )));
            }
        }
        let mut function = Map::new();
        function.insert(
            "name".into(),
            obj.get("name").cloned().unwrap_or_else(|| json!("")),
        );
        if let Some(description) = obj.get("description") {
            function.insert("description".into(), description.clone());
        }
        function.insert(
            "parameters".into(),
            obj.get("parameters").cloned().unwrap_or_else(|| json!({})),
        );
        if let Some(strict) = obj.get("strict") {
            function.insert("strict".into(), strict.clone());
        }
        out.push(json!({"type": "function", "function": Value::Object(function)}));
    }
    Ok(Value::Array(out))
}

/// 非默认 namespace 下的工具身份(2026-11-25 Task 1)。
///
/// 展平后上游只看到 Chat function;历史引用、显式选择与回程都必须能还原
/// 原始 `(namespace, name)`,该结构就是映射的值。刻意不实现 `Debug`,
/// 工具身份不得被误格式化进日志。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CodexToolIdentity {
    pub(crate) namespace: String,
    pub(crate) name: String,
}

/// 请求级 namespace 工具映射(2026-11-25 Task 1)。
///
/// - `by_chat_name`:Chat function 名 → 原始身份(声明与历史引用共用);
/// - `default_names`:本轮默认 namespace 的 function 名,namespace 别名不得
///   与之相撞;
/// - `declaration_identities` / `declared_chat_names`:本轮**声明**集合,
///   只有声明过的内嵌工具才可被回程与显式选择引用。
///
/// 只存活于单次请求转换,不跨请求、不落盘;刻意不实现 `Debug`。
#[derive(Clone, Default)]
pub(crate) struct CodexToolMap {
    by_chat_name: HashMap<String, CodexToolIdentity>,
    default_names: HashSet<String>,
    declaration_identities: HashSet<(String, String)>,
    declared_chat_names: HashSet<String>,
}

impl CodexToolMap {
    /// 固定别名:`<净化名称前 27 字符>_kns_<sha256(namespace,name) 前 16 字节>`。
    ///
    /// 净化把非 `[A-Za-z0-9_-]` 字符逐个换成 `_`,超长名称截断;digest 覆盖
    /// namespace 与 name 各自的长度前缀,避免 `(a,bc)` / `(ab,c)` 这类拼接
    /// 歧义。结果恒为 ASCII 且不超过 64 字节。
    pub(crate) fn chat_name(namespace: &str, name: &str) -> String {
        let mut readable: String = name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        if readable.is_empty() {
            readable.push_str("tool");
        }
        readable = readable.chars().take(27).collect(); // 净化后全是 ASCII

        let mut hasher = Sha256::new();
        hasher.update((namespace.len() as u64).to_be_bytes());
        hasher.update(namespace.as_bytes());
        hasher.update((name.len() as u64).to_be_bytes());
        hasher.update(name.as_bytes());
        let digest = hasher.finalize();
        let suffix = digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!("{readable}_kns_{suffix}")
    }

    fn reserve_default(&mut self, name: &str) -> Result<(), AdapterError> {
        if self.by_chat_name.contains_key(name) {
            return Err(AdapterError::InvalidRequest("tool alias conflict".into()));
        }
        self.default_names.insert(name.to_string());
        Ok(())
    }

    /// 登记身份并返回 Chat 名。历史重复引用同一身份是合法的(幂等),
    /// 只有同一 Chat 名被不同身份占用才拒绝。
    fn register(&mut self, namespace: &str, name: &str) -> Result<String, AdapterError> {
        if namespace.is_empty() || name.is_empty() {
            return Err(AdapterError::InvalidRequest(
                "empty namespaced tool identity".into(),
            ));
        }
        let chat_name = Self::chat_name(namespace, name);
        if self.default_names.contains(&chat_name) {
            return Err(AdapterError::InvalidRequest("tool alias conflict".into()));
        }
        let identity = CodexToolIdentity {
            namespace: namespace.into(),
            name: name.into(),
        };
        if self
            .by_chat_name
            .get(&chat_name)
            .is_some_and(|old| old != &identity)
        {
            return Err(AdapterError::InvalidRequest("tool alias conflict".into()));
        }
        self.by_chat_name.insert(chat_name.clone(), identity);
        Ok(chat_name)
    }

    /// 本轮声明:同一完整身份只允许声明一次,并加入可恢复集合。
    fn register_declaration(
        &mut self,
        namespace: &str,
        name: &str,
    ) -> Result<String, AdapterError> {
        let chat_name = self.register(namespace, name)?;
        if !self
            .declaration_identities
            .insert((namespace.to_string(), name.to_string()))
        {
            return Err(AdapterError::InvalidRequest(
                "duplicate namespaced tool declaration".into(),
            ));
        }
        self.declared_chat_names.insert(chat_name.clone());
        Ok(chat_name)
    }

    /// 已登记身份的 Chat 别名(只读,不新登记)。历史与显式选择只使用
    /// 阶段一收集到的映射,避免在转换阶段悄悄扩大可恢复集合。
    pub(crate) fn registered_alias(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<String, AdapterError> {
        let chat_name = Self::chat_name(namespace, name);
        match self.by_chat_name.get(&chat_name) {
            Some(identity) if identity.namespace == namespace && identity.name == name => {
                Ok(chat_name)
            }
            _ => Err(AdapterError::InvalidRequest(
                "namespaced tool identity was not collected".into(),
            )),
        }
    }

    /// 本轮声明集合的读取面:显式选择与回程只认这里登记过的别名。
    pub(crate) fn declared_identity_for(&self, chat_name: &str) -> Option<&CodexToolIdentity> {
        if !self.declared_chat_names.contains(chat_name) {
            return None;
        }
        self.by_chat_name.get(chat_name)
    }

    /// 回程解析:未登记的名字返回 `None`(默认 namespace / 普通 function);
    /// 登记过但本轮未声明的名字是悬空引用,拒绝。
    pub(crate) fn response_identity(
        &self,
        chat_name: &str,
    ) -> Result<Option<&CodexToolIdentity>, AdapterError> {
        let Some(identity) = self.by_chat_name.get(chat_name) else {
            return Ok(None);
        };
        if !self.declared_chat_names.contains(chat_name) {
            return Err(AdapterError::Upstream(
                "call to undeclared namespaced tool".into(),
            ));
        }
        Ok(Some(identity))
    }
}

/// 普通 function 声明的 Chat function 投影:名称由调用方决定(默认名或
/// namespace 固定别名),`description` / `parameters` / `strict` 同口径。
fn codex_chat_function(name: Value, obj: &Map<String, Value>) -> Value {
    let mut function = Map::new();
    function.insert("name".into(), name);
    if let Some(description) = obj.get("description") {
        function.insert("description".into(), description.clone());
    }
    function.insert(
        "parameters".into(),
        obj.get("parameters").cloned().unwrap_or_else(|| json!({})),
    );
    if let Some(strict) = obj.get("strict") {
        function.insert("strict".into(), strict.clone());
    }
    Value::Object(function)
}

/// Codex `tools` → Chat tools(2026-11-21 Task 3;2026-11-23 泛化可选能力省略;
/// 2026-11-25 Task 1 namespace function 展平)。
///
/// 返回 (转换后的 tools, apply_patch 桥接标记, 是否省略了适配路径不可提供的
/// 可选能力声明):
/// - 普通 function 原样转换(名为 apply_patch 也不桥接);
/// - 恰好一个 `custom apply_patch` 且无普通同名 function → 精确包成
///   Chat function(`format` 不上游),桥接标记置位;
/// - `tool_search` / `web_search` 声明省略(适配路径不提供搜索;
///   tool_choice 冲突在 [`codex_convert_tool_choice`] 裁决);
/// - `type:"namespace"` 且 `name:"multi_agent_v1"` 声明整组省略(适配路径
///   不提供多 Agent 能力,不拍平内嵌 tools);组名 `""` / `functions` 是
///   默认 namespace,成员保留原名;其余 namespace 逐项校验后按请求级
///   [`CodexToolMap`] 的固定别名展平,嵌套 custom / 未知内嵌类型 /
///   非数组工具组 / 空成员身份 / 别名冲突 → 拒绝,不吞。
fn codex_convert_tools(
    tools: &Value,
    map: &mut CodexToolMap,
) -> Result<(Value, bool, bool), AdapterError> {
    const APPLY_PATCH_PARAMETERS: &str = r#"{"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false}"#;
    const APPLY_PATCH_DESCRIPTION_NOTE: &str = "input 参数为完整原始 patch 文本。";
    let entries = tools
        .as_array()
        .ok_or_else(|| AdapterError::InvalidRequest("tools must be an array".into()))?;
    let mut out = Vec::with_capacity(entries.len());
    let mut custom_apply_patch = 0usize;
    let mut plain_apply_patch = false;
    let mut dropped_optional_capability = false;
    for entry in entries {
        let obj = entry
            .as_object()
            .ok_or_else(|| AdapterError::InvalidRequest("tool entries must be objects".into()))?;
        let kind = obj.get("type").and_then(Value::as_str);
        match kind {
            Some("tool_search") | Some("web_search") => {
                dropped_optional_capability = true;
                continue;
            }
            Some("namespace") => {
                // 组名缺失 / 非字符串是结构错误;即使 `tools` 为空数组也不得
                // 当成默认 namespace 或 no-op。
                let group = obj.get("name").and_then(Value::as_str).ok_or_else(|| {
                    AdapterError::InvalidRequest("namespace name must be a string".into())
                })?;
                // 唯一被整组省略的 namespace:multi_agent_v1(2026-11-23 v3.3.5
                // 回归 — 真实 Codex 请求带该声明,此前落入未知类型直接 502)。
                // 整组视为可选能力省略;明确选择它 / required 仍在 tool_choice
                // 裁决与这里 fail-closed。
                if group == "multi_agent_v1" {
                    dropped_optional_capability = true;
                    continue;
                }
                // 合法非空组名 + 空成员是明确 no-op(不缩小、不放宽任何能力)。
                let members = obj.get("tools").and_then(Value::as_array).ok_or_else(|| {
                    AdapterError::InvalidRequest("namespace tools must be an array".into())
                })?;
                // `""` / `functions` 是默认 namespace(与历史 / 显式选择的
                // [`parse_codex_namespace`] 同口径):成员保留原名,不生成别名。
                let default_group = group.is_empty() || group == "functions";
                for member in members {
                    let member = member.as_object().ok_or_else(|| {
                        AdapterError::InvalidRequest(
                            "namespace tool entries must be objects".into(),
                        )
                    })?;
                    if member.get("type").and_then(Value::as_str) != Some("function") {
                        return Err(AdapterError::InvalidRequest(
                            "namespace tools must be function declarations".into(),
                        ));
                    }
                    // 成员级 `namespace` 沿用既有归一化语义:缺省 / `null` /
                    // `""` / `functions` 表示未单独指定并继承组身份;默认组
                    // 成员不接受显式非默认值,非默认组成员的显式值必须等于
                    // 组名;非字符串或与组不一致一律 fail-closed。
                    if let Some(member_namespace) = parse_codex_namespace(member.get("namespace"))?
                    {
                        if default_group || member_namespace != group {
                            return Err(AdapterError::InvalidRequest(
                                "namespace tool member namespace must match its group".into(),
                            ));
                        }
                    }
                    // 成员身份必须非空;与组名类型错误的诊断分开。
                    let name = member.get("name").and_then(Value::as_str).unwrap_or("");
                    if name.is_empty() {
                        return Err(AdapterError::InvalidRequest(
                            "empty namespaced tool identity".into(),
                        ));
                    }
                    if default_group {
                        // 默认组成员与顶层普通 function 同口径:原名占位,
                        // 显式 apply_patch 参与既有唯一性闸。
                        if name == "apply_patch" {
                            plain_apply_patch = true;
                        }
                        map.reserve_default(name)?;
                        out.push(json!({
                            "type": "function",
                            "function": codex_chat_function(Value::String(name.to_string()), member),
                        }));
                        continue;
                    }
                    let chat_name = map.register_declaration(group, name)?;
                    out.push(json!({
                        "type": "function",
                        "function": codex_chat_function(Value::String(chat_name), member),
                    }));
                }
            }
            Some("custom") => {
                if obj.get("name").and_then(Value::as_str) != Some("apply_patch") {
                    return Err(AdapterError::InvalidRequest(
                        "custom tool other than apply_patch has no chat.completions equivalent"
                            .into(),
                    ));
                }
                custom_apply_patch += 1;
                let description = match obj.get("description").and_then(Value::as_str) {
                    Some(desc) if !desc.is_empty() => {
                        format!("{desc} {APPLY_PATCH_DESCRIPTION_NOTE}")
                    }
                    _ => APPLY_PATCH_DESCRIPTION_NOTE.to_string(),
                };
                let parameters: Value = serde_json::from_str(APPLY_PATCH_PARAMETERS)
                    .expect("apply_patch wrapper parameters 是常量 JSON");
                out.push(json!({
                    "type": "function",
                    "function": {
                        "name": "apply_patch",
                        "description": description,
                        "parameters": parameters,
                    },
                }));
            }
            _ => {
                // 无 type 视同 function(与通用入口同口径)。
                if kind.is_some_and(|k| k != "function") {
                    return Err(AdapterError::InvalidRequest(format!(
                        "tool type {} has no chat.completions equivalent",
                        kind.unwrap_or("")
                    )));
                }
                if obj.get("name").and_then(Value::as_str) == Some("apply_patch") {
                    plain_apply_patch = true;
                }
                let name = obj.get("name").cloned().unwrap_or_else(|| json!(""));
                // 默认名先占位,namespace 别名不得复用它;非字符串名称沿用
                // 既有透传口径,不参与占位。
                if let Some(name) = name.as_str() {
                    map.reserve_default(name)?;
                }
                out.push(json!({
                    "type": "function",
                    "function": codex_chat_function(name, obj),
                }));
            }
        }
    }
    if custom_apply_patch > 1 || (custom_apply_patch == 1 && plain_apply_patch) {
        return Err(AdapterError::InvalidRequest(
            "custom apply_patch declaration must be unique without a same-named function".into(),
        ));
    }
    Ok((
        Value::Array(out),
        custom_apply_patch == 1,
        dropped_optional_capability,
    ))
}

/// 显式 `tool_choice` 的 namespace 目标(2026-11-25 Task 2)。
pub(in crate::gateway) enum CodexChoiceTarget<'a> {
    Default { name: &'a str },
    Namespaced { namespace: &'a str, name: &'a str },
}

/// 归一化 `tool_choice` 的外层 / 内层 namespace 与名称。
///
/// 两者都存在(非 `null`)且归一化结果不同即拒绝;`""` / `functions` 与
/// 缺省同义。`function: null` 等同未提供嵌套 function(使用外层平铺 name);
/// 非 null 且非 object 的 `function` 是异常形态,整单拒绝;嵌套 function
/// 一旦提供就必须携带字符串 `name`。内外 `name` 同时存在时必须一致,
/// 否则输出会出现两个互相矛盾的目标。
pub(in crate::gateway) fn codex_choice_target<'a>(
    obj: &'a Map<String, Value>,
) -> Result<CodexChoiceTarget<'a>, AdapterError> {
    let outer = parse_codex_namespace(obj.get("namespace"))?;
    let outer_present = obj.get("namespace").is_some_and(|value| !value.is_null());
    let nested = match obj.get("function") {
        None | Some(Value::Null) => None,
        Some(Value::Object(function)) => Some(function),
        Some(_) => {
            return Err(AdapterError::InvalidRequest(
                "tool_choice function must be an object".into(),
            ))
        }
    };
    let inner_namespace = nested.and_then(|function| function.get("namespace"));
    let inner = parse_codex_namespace(inner_namespace)?;
    let inner_present = inner_namespace.is_some_and(|value| !value.is_null());
    let namespace = match (outer, inner) {
        (Some(outer), Some(inner)) => {
            if outer != inner {
                return Err(AdapterError::InvalidRequest(
                    "tool_choice namespaces disagree".into(),
                ));
            }
            Some(outer)
        }
        (Some(_), None) if inner_present => {
            return Err(AdapterError::InvalidRequest(
                "tool_choice namespaces disagree".into(),
            ));
        }
        (None, Some(_)) if outer_present => {
            return Err(AdapterError::InvalidRequest(
                "tool_choice namespaces disagree".into(),
            ));
        }
        (Some(outer), None) => Some(outer),
        (None, Some(inner)) => Some(inner),
        (None, None) => None,
    };
    let outer_name = obj.get("name").and_then(Value::as_str);
    let inner_name = nested
        .map(|function| {
            function.get("name").and_then(Value::as_str).ok_or_else(|| {
                AdapterError::InvalidRequest("tool_choice function item needs a name".into())
            })
        })
        .transpose()?;
    if let (Some(outer_name), Some(inner_name)) = (outer_name, inner_name) {
        if outer_name != inner_name {
            return Err(AdapterError::InvalidRequest(
                "tool_choice function names disagree".into(),
            ));
        }
    }
    let name = inner_name.or(outer_name).ok_or_else(|| {
        AdapterError::InvalidRequest("tool_choice function item needs a name".into())
    })?;
    let Some(namespace) = namespace else {
        return Ok(CodexChoiceTarget::Default { name });
    };
    Ok(CodexChoiceTarget::Namespaced { namespace, name })
}

/// 阶段一:登记 `tool_choice` 的 namespaced 身份或默认名占位。
///
/// 只登记引用,不加入本轮声明集合;未声明目标的拒绝发生在转换阶段。
fn codex_collect_choice_identity(
    choice: &Value,
    map: &mut CodexToolMap,
) -> Result<(), AdapterError> {
    let Some(obj) = choice.as_object() else {
        return Ok(());
    };
    if obj.get("type").and_then(Value::as_str) != Some("function") {
        return Ok(());
    }
    match codex_choice_target(obj)? {
        CodexChoiceTarget::Default { name } => {
            map.reserve_default(name)?;
            Ok(())
        }
        CodexChoiceTarget::Namespaced { namespace, name } => {
            if namespace == "multi_agent_v1" {
                return Err(AdapterError::InvalidRequest(
                    "multi_agent_v1 tool_choice is not convertible on the adapter path".into(),
                ));
            }
            map.register(namespace, name)?;
            Ok(())
        }
    }
}

/// Codex `tool_choice` → Chat `tool_choice`(2026-11-21 Task 3;2026-11-23 泛化;
/// 2026-11-25 Task 2 namespaced function 选择)。
///
/// 字符串档:`auto` / `none` 直通;`required` 仅当没有省略可选能力声明时直通
/// (省略时拒绝,以免缩小可选工具集合);其余未知档拒绝。
/// 对象档按 **type** 精确分派:`function` 兼容平铺与已嵌套的 Chat 形态,
/// 内外 namespace 归一化后必须一致;非默认 namespace 的目标必须是本轮
/// **已声明**工具,改写为固定别名并删除内外 `namespace`;未声明目标拒绝。
/// `custom apply_patch` 仅在桥接声明有效时改写为对应 Chat function;其余
/// 形态(custom 其他名 / 搜索类 / `namespace` 整组选择 / 未知类型,含混杂
/// `function` 键)拒绝,`contains_key` 不得绕过 type 校验。
fn codex_convert_tool_choice(
    choice: &Value,
    apply_patch_bridge: bool,
    dropped_optional_capability: bool,
    map: &CodexToolMap,
) -> Result<Value, AdapterError> {
    match choice {
        Value::String(s) => match s.as_str() {
            "auto" | "none" => Ok(choice.clone()),
            "required" if !dropped_optional_capability => Ok(choice.clone()),
            _ => Err(AdapterError::InvalidRequest(format!(
                "tool_choice {s} is not convertible on the adapter path"
            ))),
        },
        Value::Object(obj) => {
            // 按 **type** 精确分派:`contains_key("function")` 不得绕过 type
            // 校验 —— `{"type":"tool_search","function":{…}}` 之类混杂形态
            // 必须拒绝(零上游),不能当 Chat 形状透传。
            match obj.get("type").and_then(Value::as_str) {
                Some("function") => match codex_choice_target(obj)? {
                    CodexChoiceTarget::Default { name } => {
                        // 规范 Chat 形状:不残留外层平铺 name、`function:null`
                        // 或其它异常键。
                        Ok(json!({"type": "function", "function": {"name": name}}))
                    }
                    CodexChoiceTarget::Namespaced { namespace, name } => {
                        // 显式选择只认本轮**已声明**工具:历史引用不授权。
                        let chat_name = map.registered_alias(namespace, name)?;
                        if map.declared_identity_for(&chat_name).is_none() {
                            return Err(AdapterError::InvalidRequest(
                                "tool_choice targets an undeclared namespaced function".into(),
                            ));
                        }
                        Ok(json!({"type": "function", "function": {"name": chat_name}}))
                    }
                },
                Some("custom") => {
                    // custom 仍只支持默认 namespace(内外归一化后一致)。
                    if matches!(
                        codex_choice_target(obj)?,
                        CodexChoiceTarget::Namespaced { .. }
                    ) {
                        return Err(AdapterError::InvalidRequest(
                            "tool_choice object is not convertible on the adapter path".into(),
                        ));
                    }
                    if apply_patch_bridge
                        && obj.get("name").and_then(Value::as_str) == Some("apply_patch")
                    {
                        return Ok(
                            json!({"type": "function", "function": {"name": "apply_patch"}}),
                        );
                    }
                    Err(AdapterError::InvalidRequest(
                        "tool_choice custom is only convertible for a declared apply_patch".into(),
                    ))
                }
                // 其余对象形态(搜索类 / **namespace** / 未知类型 / custom 混杂
                // function 键)无可转换目标,拒绝不吞 —— 明确索取被省略的
                // 可选能力(含已声明的 multi_agent_v1)同样 fail-closed。
                _ => Err(AdapterError::InvalidRequest(
                    "tool_choice object is not convertible on the adapter path".into(),
                )),
            }
        }
        _ => Err(AdapterError::InvalidRequest(
            "tool_choice must be a string or an object".into(),
        )),
    }
}

/// Responses `tool_choice` → Chat `tool_choice`:字符串档(`auto` / `none` /
/// `required`)同名直通;对象档 `{"type":"function","name":…}` 嵌成 Chat 的
/// `{"type":"function","function":{"name":…}}`。
fn convert_tool_choice(choice: &Value) -> Result<Value, AdapterError> {
    match choice {
        Value::String(_) => Ok(choice.clone()),
        Value::Object(obj) => {
            if obj.get("type").and_then(Value::as_str) == Some("function")
                && !obj.contains_key("function")
            {
                let name = obj.get("name").and_then(Value::as_str).ok_or_else(|| {
                    AdapterError::InvalidRequest("tool_choice function item needs a name".into())
                })?;
                return Ok(json!({"type": "function", "function": {"name": name}}));
            }
            Ok(choice.clone())
        }
        _ => Err(AdapterError::InvalidRequest(
            "tool_choice must be a string or an object".into(),
        )),
    }
}

/// Responses `text.format` → Chat `response_format`。Codex 送平铺 json_schema
/// (`type` / `name` / `schema` / `strict` 同级),Chat 要求嵌在 `json_schema`
/// 键下;其它形态(如 `{"type":"text"}`)原样透传。
fn convert_text_format(format: &Value, options: ChatAdapterOptions) -> Result<Value, AdapterError> {
    let Some(obj) = format.as_object() else {
        return Ok(format.clone());
    };
    if obj.get("type").and_then(Value::as_str) != Some("json_schema") {
        return Ok(format.clone());
    }
    // DeepSeek Chat 只提供普通文本与 JSON mode；不能等价保证 Schema。
    if options.deepseek_chat {
        return Err(AdapterError::Unsupported("text.format.json_schema".into()));
    }
    if obj.contains_key("schema") && !obj.contains_key("json_schema") {
        let mut inner = Map::new();
        for key in ["name", "schema", "strict", "description"] {
            if let Some(v) = obj.get(key) {
                inner.insert(key.into(), v.clone());
            }
        }
        return Ok(json!({"type": "json_schema", "json_schema": Value::Object(inner)}));
    }
    Ok(format.clone())
}

/// 非流式 Chat 响应体 → Responses 响应体。`model` = 入站别名(回写,让客户端
/// 看到自己请求的名字)。缺 `choices[0]` / 非法 JSON → [`AdapterError::Upstream`]。
///
/// **不带请求级 namespace 映射**:Codex 的 Responses→Chat 回程必须走
/// `chat_response_to_responses_with_context`(crate 内部入口),否则本轮声明的
/// namespaced 工具无法恢复 `(namespace, name)`。本入口保留旧行为给非 Codex
/// 调用方,可见性不变,不是 Codex 回程的合法入口。
pub fn chat_response_to_responses(body: &[u8], model: &str) -> Result<Vec<u8>, AdapterError> {
    chat_response_to_responses_with_bridge(body, model, false)
}

/// 非流式回程(2026-11-21 Task 3):`apply_patch_bridge` 为请求级桥接标记
/// (仅 Codex 入口在唯一 custom apply_patch 声明时置位,见
/// [`codex_responses_request_to_chat`];旧 API [`chat_response_to_responses`]
/// 默认 false)。开启时上游工具名精确 `apply_patch` 的 function call 从
/// `{ "input": <string> }` 严格反序列化,变 `custom_tool_call` item 交回
/// 客户端做其原生权限判断;坏 wrapper(多字段 / 非字符串 / 缺 call_id)
/// 返回 [`AdapterError::Upstream`],绝不产生可执行 custom item。其余工具 /
/// 文本与旧行为逐字节一致。
///
/// 与 [`chat_response_to_responses`] 相同:**不携带请求级 namespace 映射**,
/// Codex 回程必须走 `chat_response_to_responses_with_context`,否则 namespaced
/// 工具身份无法恢复。
pub fn chat_response_to_responses_with_bridge(
    body: &[u8],
    model: &str,
    apply_patch_bridge: bool,
) -> Result<Vec<u8>, AdapterError> {
    chat_response_to_responses_with_options(body, model, apply_patch_bridge, false)
}

/// 可配置回程的旧入口(桥接 + reasoning replay)。同样是**无 namespace 映射**
/// 的形态:Codex 回程必须走 `chat_response_to_responses_with_context`;本入口
/// 以空 [`CodexToolMap`] 委托,namespaced 别名不会被恢复。
pub fn chat_response_to_responses_with_options(
    body: &[u8],
    model: &str,
    apply_patch_bridge: bool,
    codex_reasoning_replay: bool,
) -> Result<Vec<u8>, AdapterError> {
    chat_response_to_responses_with_context(
        body,
        model,
        apply_patch_bridge,
        codex_reasoning_replay,
        &CodexToolMap::default(),
    )
}

/// 带请求级 namespace 映射的非流式回程(2026-11-25 Task 3)。
///
/// 回程只恢复**本轮声明**的 namespaced 工具:仅历史引用产生的别名由
/// [`CodexToolMap::response_identity`] 返回 [`AdapterError::Upstream`],
/// 未登记的普通 function 与原行为逐字一致。旧入口
/// [`chat_response_to_responses_with_options`] 用空映射委托到这里。
pub(crate) fn chat_response_to_responses_with_context(
    body: &[u8],
    model: &str,
    apply_patch_bridge: bool,
    codex_reasoning_replay: bool,
    tool_map: &CodexToolMap,
) -> Result<Vec<u8>, AdapterError> {
    let chat: Value = serde_json::from_slice(body)
        .map_err(|e| AdapterError::Upstream(format!("upstream body is not valid JSON: {e}")))?;
    let response = chat_value_to_responses_with_context(
        &chat,
        model,
        apply_patch_bridge,
        codex_reasoning_replay,
        tool_map,
    )?;
    serde_json::to_vec(&response)
        .map_err(|e| AdapterError::Upstream(format!("cannot encode responses body: {e}")))
}

pub(in crate::gateway) fn chat_value_to_responses_with_context(
    chat: &Value,
    model: &str,
    apply_patch_bridge: bool,
    codex_reasoning_replay: bool,
    tool_map: &CodexToolMap,
) -> Result<Value, AdapterError> {
    if chat.get("error").is_some_and(|v| !v.is_null())
        || chat
            .get("status")
            .filter(|v| !v.is_null())
            .is_some_and(|v| v.as_str() != Some("completed"))
        || chat
            .get("end_turn")
            .filter(|v| !v.is_null())
            .is_some_and(|v| v.as_bool() != Some(true))
        || chat.get("incomplete_details").is_some_and(|v| !v.is_null())
        || chat
            .get("code")
            .filter(|v| !v.is_null())
            .is_some_and(|v| v.as_i64() != Some(0))
    {
        return Err(AdapterError::Upstream(
            "upstream chat response reported error or non-completed status".into(),
        ));
    }
    let choice = chat
        .get("choices")
        .and_then(|choices| choices.get(0))
        .ok_or_else(|| AdapterError::Upstream("upstream response has no choices".into()))?;

    let terminal = chat_finish_reason(&choice["finish_reason"])?
        .ok_or_else(|| AdapterError::Upstream("upstream response has no finish_reason".into()))?;
    let incomplete = terminal.incomplete_reason();

    let message = choice
        .get("message")
        .filter(|value| value.is_object())
        .ok_or_else(|| AdapterError::Upstream("upstream response has no message".into()))?;
    let calls = match message.get("tool_calls") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(calls)) => calls.as_slice(),
        _ => return Err(AdapterError::Upstream("tool_calls must be an array".into())),
    };
    if !terminal.agrees_with_tool_calls(!calls.is_empty()) {
        return Err(AdapterError::Upstream(
            "Chat tool calls contradict finish_reason".into(),
        ));
    }
    let mut call_ids = std::collections::HashSet::with_capacity(calls.len());
    let mut output: Vec<Value> = Vec::new();
    if codex_reasoning_replay {
        if let Some(text) = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            output.push(responses_reasoning_item(
                &format!("rs_kaya_{}", RESPONSE_SEQ.fetch_add(1, Ordering::Relaxed)),
                text,
            ));
        }
    }
    let refusal = message["refusal"].as_str().filter(|text| !text.is_empty());
    if refusal.is_some() && !calls.is_empty() {
        return Err(AdapterError::Upstream(
            "Chat refusal accompanies tool calls".into(),
        ));
    }
    let mut content = Vec::new();
    if let Some(text) = message["content"]
        .as_str()
        .filter(|text| !text.is_empty() || refusal.is_none())
    {
        content.push(AssistantPartKind::Text.part(text));
    }
    if let Some(refusal) = refusal {
        let kind = if codex_reasoning_replay {
            AssistantPartKind::Text
        } else {
            AssistantPartKind::Refusal
        };
        content.push(kind.part(refusal));
    }
    if !content.is_empty() {
        output.push(json!({
            "type": "message",
            "role": "assistant",
            "content": content,
        }));
    }
    for call in calls {
        let function = call.get("function").unwrap_or(&Value::Null);
        let name = function.get("name").and_then(Value::as_str).unwrap_or("");
        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
        if incomplete.is_none() && !call_ids.insert(call_id) {
            return Err(AdapterError::Upstream("duplicate Chat tool call id".into()));
        }
        if apply_patch_bridge && name == "apply_patch" {
            // 可执行 custom item 的交付纪律与非流式无关:明确的
            // `finish_reason:"tool_calls"` 正向终局 + 非空白 call_id +
            // 字符串形态的严格 `{input}` 包装。stop / length / 缺终局 /
            // 对象形态 arguments 一律拒绝,绝不交付半成品 patch 或假成功。
            if terminal != ChatFinish::ToolCalls {
                return Err(AdapterError::Upstream(
                    "apply_patch 缺明确的 tool_calls 终局".into(),
                ));
            }
            if call_id.trim().is_empty() {
                return Err(AdapterError::Upstream("apply_patch call 缺 call_id".into()));
            }
            let arguments = function
                .get("arguments")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    AdapterError::Upstream("apply_patch arguments 必须是字符串".into())
                })?;
            let input = unwrap_apply_patch_arguments(arguments)?;
            output.push(json!({
                "type": "custom_tool_call",
                "id": call_id,
                "call_id": call_id,
                "name": "apply_patch",
                "input": input,
            }));
            continue;
        }
        if incomplete.is_some() {
            continue;
        }
        let arguments = json_string(function.get("arguments"));
        let identity = tool_map.response_identity(name)?;
        if !valid_function_call(call_id, name, &arguments) {
            return Err(AdapterError::Upstream(
                "incomplete or ambiguous Chat tool call".into(),
            ));
        }
        match identity {
            Some(identity) => {
                let mut item = json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": identity.name.clone(),
                    "arguments": arguments,
                });
                item["namespace"] = json!(identity.namespace.clone());
                output.push(item);
            }
            None => output.push(json!({
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
            })),
        }
    }

    let usage = chat.get("usage").cloned().unwrap_or_else(|| json!({}));
    let mut response = json!({
        "id": chat.get("id").and_then(Value::as_str).unwrap_or("resp_kaya"),
        "object": "response",
        "created_at": chat.get("created").and_then(Value::as_i64).unwrap_or(0),
        "model": model,
        "status": if incomplete.is_some() { "incomplete" } else { "completed" },
        "output": output,
        "usage": usage_to_responses(&usage),
    });
    if let Some(reason) = incomplete {
        response["incomplete_details"] = json!({"reason":reason});
    }
    Ok(response)
}

fn responses_reasoning_item(id: &str, text: &str) -> Value {
    json!({"type":"reasoning", "id":id, "summary":[],
        "content":[{"type":"reasoning_text", "text":text}]})
}

/// 校验完整 JSON 对象，同时保留参数原文，不复制解析后的 payload。
fn valid_function_call(id: &str, name: &str, arguments: &str) -> bool {
    !id.trim().is_empty()
        && !name.trim().is_empty()
        && arguments.trim_start().starts_with('{')
        && serde_json::from_str::<serde::de::IgnoredAny>(arguments).is_ok()
}

/// Chat function `apply_patch` 的 `{ "input": <string> }` 包装 —— typed
/// serde 严格反序列化:`deny_unknown_fields` 拒多字段,derive 默认拒重复
/// 键,`String` 拒非字符串。任何偏差都是上游载荷不可信。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyPatchArguments {
    input: String,
}

/// 严格反序列化 Chat function `apply_patch` 的 `{ "input": <string> }` 包装
/// (恰好单键、字符串值;多字段 / 重复键 / 非字符串 / 非 JSON 一律拒绝)。
/// 不得用 `serde_json::Value` 解析 —— 它会静默吞掉重复键;也不得把对象
/// 形态二次编码成字符串冒充包装。
///
/// 先显式要求 **JSON 对象**(trim 后首字符必须是 `{`):serde 派生 struct
/// 会顺带接受位置数组形态(`["fixture text"]` 按序列赋给单字段),与严格
/// 单键对象契约冲突;其余校验仍交给 typed serde(重复键 / 额外字段 /
/// 非字符串)。
fn unwrap_apply_patch_arguments(arguments: &str) -> Result<String, AdapterError> {
    if !arguments.trim_start().starts_with('{') {
        return Err(AdapterError::Upstream(
            "apply_patch arguments 必须是单键 JSON 对象 {\"input\": string}".into(),
        ));
    }
    let parsed: ApplyPatchArguments = serde_json::from_str(arguments).map_err(|e| {
        AdapterError::Upstream(format!(
            "apply_patch arguments 不是严格的 {{\"input\": string}}: {e}"
        ))
    })?;
    Ok(parsed.input)
}

/// 个别兼容端点把 `arguments` 直接给成对象;Responses 侧要求字符串,非字符串
/// 形态序列化回 JSON 文本。
fn json_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

/// Chat `usage` → Responses `usage`(缺字段按 0;细节字段有才给)。
fn usage_to_responses(usage: &Value) -> Value {
    let input = usage
        .get("prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(input + output);
    let mut out = json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": total,
    });
    if let Some(cached) = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_i64)
    {
        out["input_tokens_details"] = json!({"cached_tokens": cached});
    }
    if let Some(reasoning) = usage
        .get("completion_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_i64)
    {
        out["output_tokens_details"] = json!({"reasoning_tokens": reasoning});
    }
    out
}

/// 进程内响应 id 序号(响应 id 只需唯一,不要求可预测)。
static RESPONSE_SEQ: AtomicU64 = AtomicU64::new(1);

struct AssistantItem {
    item_id: String,
    output_index: u64,
    parts: Vec<AssistantPart>,
}

struct AssistantPart {
    kind: AssistantPartKind,
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AssistantPartKind {
    Text,
    Refusal,
}

impl AssistantPartKind {
    fn part(self, text: &str) -> Value {
        match self {
            Self::Text => {
                json!({"type":"output_text", "text":text, "annotations":[], "logprobs":[]})
            }
            Self::Refusal => json!({"type":"refusal", "refusal":text}),
        }
    }

    fn delta_event(self) -> &'static str {
        match self {
            Self::Text => "response.output_text.delta",
            Self::Refusal => "response.refusal.delta",
        }
    }

    fn done_event(self) -> &'static str {
        match self {
            Self::Text => "response.output_text.done",
            Self::Refusal => "response.refusal.done",
        }
    }
}

/// 一个已宣告但未收口的 function_call item。
struct ToolCallItem {
    index: u64,
    call_id: String,
    /// 上游 Chat function 名(原始身份):后续 delta 的一致性检查与
    /// `valid_function_call` 都以它为准。
    chat_name: String,
    /// 回程恢复后的原始名称(namespaced 工具的首个 delta 即由
    /// [`CodexToolMap::response_identity`] 固定;普通工具与上游名相同)。
    name: String,
    /// 仅 namespaced 工具携带;其余 item 不写该字段。
    namespace: Option<String>,
    arguments: String,
    /// 仅在已宣告时分配。Codex 的工具项等到助手正文结束才依次宣告。
    output_index: Option<u64>,
    /// 2026-11-21 Task 3:本 item 是 Codex 桥接的 `apply_patch` custom call
    /// (仅当请求级桥接开启且上游工具名精确是 apply_patch)。这类 item
    /// 完成前**不宣告**(SSE 等完成信号才交付),参数 delta 只累积不上
    /// 线;收口时从 `{input}` 严格反序列化,added / done / completed 携带
    /// 同一个完整 custom item。
    custom_apply_patch: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatFinish {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
}

impl ChatFinish {
    fn incomplete_reason(self) -> Option<&'static str> {
        match self {
            Self::Length => Some("max_output_tokens"),
            Self::ContentFilter => Some("content_filter"),
            _ => None,
        }
    }

    fn agrees_with_tool_calls(self, has_tool_calls: bool) -> bool {
        self.incomplete_reason().is_some() || (self == Self::ToolCalls) == has_tool_calls
    }
}

fn chat_finish_reason(value: &Value) -> Result<Option<ChatFinish>, AdapterError> {
    let terminal = match value.as_str() {
        Some("stop") => ChatFinish::Stop,
        Some("tool_calls") => ChatFinish::ToolCalls,
        Some("length") => ChatFinish::Length,
        Some("content_filter") => ChatFinish::ContentFilter,
        None if value.is_null() => return Ok(None),
        _ => {
            return Err(AdapterError::Upstream(
                "unknown or failed Chat finish_reason".into(),
            ))
        }
    };
    Ok(Some(terminal))
}

/// Chat SSE → Responses SSE 流式转换器。
///
/// 上游按 TCP 分块投喂,可以任意切开 SSE 事件与多字节 UTF-8 字符,所以 `push`
/// 只做字节级累积,凑齐空行(`\n\n` / `\r\n\r\n`)才转换一个事件;`finish` 冲刷
/// 残余完整事件(末事件可能缺结尾空行)。已选 choice 的标准 `finish_reason`
/// 提供终局证据；收到 `[DONE]` 或干净 EOF 时校验该证据并收口。
///
/// 事件序列刻意保持 Responses 客户端的消费前提:文本 delta 之前先发 message
/// item 的 `output_item.added`(客户端按活动 item 归并 delta),工具调用按
/// `delta.tool_calls[].id` 首次出现补发 `output_item.added`,结束时每个工具
/// emit `output_item.done`(携带累积完整的 arguments,客户端据此执行)。
///
/// 失败纪律:`push` / `finish` 撞上不可解析的上游载荷时向调用方返回 `Err`(该次
/// 转换出的字节随错误丢弃),同时把转换器标成不可信态 —— 之后只有 `finish` 补一帧
/// `response.failed` 是允许的,**永远不会**再产出 `response.completed`。
pub struct ChatSseToResponses {
    model: String,
    response_id: String,
    created_at: u64,
    pending: Vec<u8>,
    framer: SseFramer,
    received_bytes: usize,
    progress: bool,
    assistant_item: Option<AssistantItem>,
    reasoning: String,
    codex_reasoning_replay: bool,
    refused: bool,
    tool_calls: Vec<ToolCallItem>,
    output_index: u64,
    sequence_number: u64,
    usage: Option<Value>,
    finish_reason: Option<ChatFinish>,
    terminal: bool,
    /// 2026-11-21 Task 3:请求级 Codex `apply_patch` 桥接(仅网关转发层在
    /// 「已认证 codex + ResponsesToChat + 本次 tools 唯一 custom
    /// apply_patch 声明」时开启;默认 false,旧行为逐字节不变)。
    apply_patch_bridge: bool,
    /// 请求级 namespace 映射(2026-11-25 Task 3):首个工具 delta 用它裁决
    /// 上游 Chat 别名,并固定恢复后的 `(namespace, name)`;默认空映射。
    codex_tool_map: CodexToolMap,
    /// `push` / `finish` 曾因不可解析载荷返回 `Err`(字节已从缓冲区摘除、部分
    /// 状态可能已变,`out` 被调用方丢弃):状态不再可信,收口只许发
    /// `response.failed`(见 [`ChatSseToResponses::finish`])。
    poisoned: bool,
    /// 已产出 `response.failed`:流内上游 `error`、poison 或缺终局证据的
    /// EOF 都会置位。转发层据此将 HTTP 200 下的失败记为 `upstream_error`。
    upstream_failed: bool,
}

impl ChatSseToResponses {
    pub fn new(model: String) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            model,
            response_id: format!(
                "resp_kaya_{}_{}",
                now.as_secs(),
                RESPONSE_SEQ.fetch_add(1, Ordering::Relaxed)
            ),
            created_at: now.as_secs(),
            pending: Vec::new(),
            framer: SseFramer::default(),
            received_bytes: 0,
            progress: false,
            assistant_item: None,
            reasoning: String::new(),
            codex_reasoning_replay: false,
            refused: false,
            tool_calls: Vec::new(),
            output_index: 0,
            sequence_number: 0,
            usage: None,
            finish_reason: None,
            terminal: false,
            apply_patch_bridge: false,
            codex_tool_map: CodexToolMap::default(),
            poisoned: false,
            upstream_failed: false,
        }
    }

    /// 2026-11-21 Task 3:开启 / 关闭请求级 Codex `apply_patch` 桥接(只在
    /// 转换器实例上生效,无全局状态)。
    pub fn set_apply_patch_bridge(&mut self, on: bool) {
        self.apply_patch_bridge = on;
    }

    pub(crate) fn set_codex_reasoning_replay(&mut self, on: bool) {
        self.codex_reasoning_replay = on;
    }

    /// 2026-11-25 Task 3:请求级 namespace 映射。首个工具 delta 用它恢复
    /// 原始 `(namespace, name)`,只在转换器实例上生效。
    pub(crate) fn set_codex_tool_map(&mut self, map: CodexToolMap) {
        self.codex_tool_map = map;
    }

    pub(super) fn take_progress(&mut self) -> bool {
        std::mem::take(&mut self.progress)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub(in crate::gateway) fn responses_position(
        &self,
    ) -> crate::gateway::usage_parse::ResponsesStreamPosition<'_> {
        let Some(last_sequence) = self.sequence_number.checked_sub(1) else {
            return Default::default();
        };
        crate::gateway::usage_parse::ResponsesStreamPosition {
            response_id: Some(&self.response_id),
            model: Some(&self.model),
            created_at: Some(self.created_at),
            last_sequence: Some(last_sequence),
        }
    }

    /// 是否曾向客户端发过 `response.failed`(2026-10-28;只回布尔)。
    pub fn upstream_failed(&self) -> bool {
        self.upstream_failed
    }

    /// 投喂一段上游字节,返回可转发的 Responses SSE 字节(可能为空 —— 事件未凑齐
    /// 或 chunk 不含可转换内容)。已到终态 / 已标失败的转换器直接丢弃输入。
    ///
    /// 事件无法解析(非 UTF-8 / 非 JSON)时返回 `Err` 并标失败:本次已转换的
    /// 字节随错误丢弃,调用方不得把该流当作成功收口 —— 后续 `finish` 只会补
    /// `response.failed`。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, AdapterError> {
        let mut out = Vec::new();
        if self.terminal || self.poisoned {
            return Ok(out);
        }
        let sequence_number = self.sequence_number;
        // 全流预算同时约束为 done 帧累计的正文、工具参数与工具元数据。
        if chunk.len() > MAX_STREAM_BYTES.saturating_sub(self.received_bytes) {
            return self.limit_exceeded();
        }
        self.received_bytes += chunk.len();
        let mut remaining = chunk;
        while !remaining.is_empty() && !self.terminal {
            let room = MAX_SSE_EVENT_BYTES - self.pending.len();
            if room == 0 {
                self.sequence_number = sequence_number;
                return self.limit_exceeded();
            }
            let take = room.min(remaining.len());
            self.pending.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            // 按事件消耗有界缓冲,不能把含多个合法事件的大 HTTP chunk 误杀。
            while !self.terminal {
                let Some(event) = self.framer.take_event(&mut self.pending) else {
                    break;
                };
                if self
                    .framer
                    .over_limit_with_following_lf(&event, &self.pending, remaining)
                {
                    self.sequence_number = sequence_number;
                    return self.limit_exceeded();
                }
                if let Err(err) = self.handle_event(&event, &mut out) {
                    self.poisoned = true;
                    self.sequence_number = sequence_number;
                    self.pending.clear();
                    return Err(err);
                }
            }
        }
        if self.terminal {
            self.pending.clear();
        }
        Ok(out)
    }

    fn limit_exceeded(&mut self) -> Result<Vec<u8>, AdapterError> {
        self.poisoned = true;
        self.pending.clear();
        // 超限后不再需要构造正常 done 帧,立即释放累计内容。
        self.assistant_item = None;
        self.reasoning = String::new();
        self.tool_calls.clear();
        Err(AdapterError::Upstream("stream size limit exceeded".into()))
    }

    /// 收口时先处理残余事件，再按已观察到的终局交付完整 item。
    /// 缺终局证据或已失信时仅发失败帧，并在首次发帧时建立响应身份。
    /// 残余事件不可解析时返回 `Err`，下次调用交付失败帧。已收口时返回空。
    pub fn finish(&mut self) -> Result<Vec<u8>, AdapterError> {
        let mut out = Vec::new();
        if self.terminal {
            return Ok(out);
        }
        if self.poisoned {
            self.emit_failed(&mut out);
            return Ok(out);
        }
        let remainder = std::mem::take(&mut self.pending);
        let sequence_number = self.sequence_number;
        if let Err(err) = self.handle_event(&remainder, &mut out) {
            self.poisoned = true;
            self.sequence_number = sequence_number;
            return Err(err);
        }
        self.flush_terminal(&mut out);
        Ok(out)
    }

    /// 流式过程中收集到的**上游 Chat** 用量(2026-10-21 用量统计挂账用;
    /// spec §3.2e「适配分支已有解析,暴露 getter 直接挂记账」)。
    ///
    /// 口径说明:上游是 **Chat** 协议,故字段是 `prompt_tokens` /
    /// `completion_tokens` / `total_tokens`(不是 Responses 的
    /// `input_tokens` / `output_tokens`)—— 返回值已归一到网关统一口径
    /// (prompt / completion / total);total 缺失且两侧齐全时按两侧之和补。
    /// 上游没给 usage → None(不造数)。
    pub fn parsed_usage(&self) -> Option<crate::gateway::usage_parse::ParsedUsage> {
        crate::gateway::usage_parse::parse_usage_object(
            self.usage.as_ref()?,
            crate::gateway::pipeline::Protocol::OpenAiChat,
        )
    }

    /// 处理一个完整 SSE 事件(空行已剥离)。
    fn handle_event(&mut self, event: &[u8], out: &mut Vec<u8>) -> Result<(), AdapterError> {
        let text = std::str::from_utf8(event)
            .map_err(|e| AdapterError::Upstream(format!("stream event is not valid UTF-8: {e}")))?;
        let mut data_lines: Vec<&str> = Vec::new();
        let mut explicit_error = false;
        let mut keepalive = false;
        for line in text.trim_start_matches('\u{feff}').split(['\r', '\n']) {
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
            } else if let Some(rest) = line.strip_prefix("event:") {
                explicit_error = rest.trim() == "error";
                keepalive = sse_keepalive(rest.trim());
            }
        }
        if explicit_error {
            self.emit_failed(out);
            return Ok(());
        }
        if data_lines.is_empty() {
            // 注释行(`:` 心跳)/ `event:` 行:没有 data 载荷,跳过
            return Ok(());
        }
        // 同一事件的多条 data 行按 SSE 规则以换行拼接
        let data = data_lines.join("\n");
        if data.trim() == "[DONE]" {
            self.flush_terminal(out);
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(&data)
            .map_err(|e| AdapterError::Upstream(format!("stream chunk is not valid JSON: {e}")))?;
        if !chunk.is_object() {
            return Err(AdapterError::Upstream(
                "stream chunk must be an object".into(),
            ));
        }
        use crate::gateway::usage_parse::{advances_stream, sse_keepalive};
        self.progress |= !keepalive && advances_stream(&chunk);
        if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
            self.usage = Some(Value::Object(usage.clone()));
        }
        if chunk.get("error").is_some_and(|error| !error.is_null())
            || chunk.get("type").and_then(Value::as_str) == Some("error")
        {
            self.emit_failed(out);
            return Ok(());
        }
        // choices 缺失(纯 usage chunk)时按 Null 索引,下面各取值为空、自然跳过
        let choice = &chunk["choices"][0];
        let delta = &choice["delta"];
        if self.finish_reason.is_some()
            && (["content", "refusal", "reasoning_content"]
                .iter()
                .any(|field| delta[*field].as_str().is_some_and(|text| !text.is_empty()))
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty()))
        {
            // finish_reason 之后只等用量与 [DONE]。迟到内容不能补全早已结束的工具。
            self.emit_failed(out);
            return Ok(());
        }
        match chat_finish_reason(&choice["finish_reason"]) {
            Ok(Some(reason)) if self.finish_reason.is_none_or(|earlier| earlier == reason) => {
                self.finish_reason = Some(reason);
            }
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => {
                self.emit_failed(out);
                return Ok(());
            }
        }
        if self.codex_reasoning_replay {
            if let Some(text) = delta["reasoning_content"]
                .as_str()
                .filter(|text| !text.is_empty())
            {
                self.reasoning.push_str(text);
            }
        }
        if let Some(text) = delta["content"].as_str() {
            if !text.is_empty() {
                self.emit_assistant_delta(AssistantPartKind::Text, text, out);
            }
        }
        if let Some(text) = delta["refusal"].as_str().filter(|text| !text.is_empty()) {
            self.refused = true;
            if !self.tool_calls.is_empty() {
                self.emit_failed(out);
                return Ok(());
            }
            // Codex 的 ContentItem 只接受 output_text，标准 Responses 客户端保留 refusal。
            let kind = if self.codex_reasoning_replay {
                AssistantPartKind::Text
            } else {
                AssistantPartKind::Refusal
            };
            self.emit_assistant_delta(kind, text, out);
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            if self.refused && !calls.is_empty() {
                self.emit_failed(out);
                return Ok(());
            }
            for (position, call) in calls.iter().enumerate() {
                self.emit_tool_call_delta(position, call, out)?;
            }
        }
        Ok(())
    }

    fn ensure_started(&mut self, out: &mut Vec<u8>) {
        if self.sequence_number == 0 {
            emit_numbered(
                &mut self.sequence_number,
                "response.created",
                json!({
                    "type":"response.created",
                    "response":{
                        "id":self.response_id, "object":"response", "created_at":self.created_at,
                        "model":self.model, "status":"in_progress", "output":[],
                    },
                }),
                out,
            );
        }
    }

    fn emit_assistant_delta(&mut self, kind: AssistantPartKind, delta: &str, out: &mut Vec<u8>) {
        if self.assistant_item.is_none() {
            self.ensure_started(out);
            let output_index = self.output_index;
            self.output_index += 1;
            let item_id = format!("msg_{}", self.response_id);
            emit_numbered(
                &mut self.sequence_number,
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": {
                        "type": "message",
                        "id": item_id,
                        "status": "in_progress",
                        "role": "assistant",
                        "content": [],
                    },
                }),
                out,
            );
            self.assistant_item = Some(AssistantItem {
                item_id,
                output_index,
                parts: Vec::new(),
            });
        }
        let item = self
            .assistant_item
            .as_mut()
            .expect("assistant item just ensured");
        let index = item.parts.iter().position(|part| part.kind == kind).unwrap_or_else(|| {
            let index = item.parts.len();
            emit_numbered(&mut self.sequence_number, "response.content_part.added", json!({
                "type":"response.content_part.added", "item_id":item.item_id,
                "output_index":item.output_index, "content_index":index, "part":kind.part(""),
            }), out);
            item.parts.push(AssistantPart { kind, text: String::new() });
            index
        });
        item.parts[index].text.push_str(delta);
        let event = kind.delta_event();
        let mut payload = json!({
            "type":event, "item_id":item.item_id, "output_index":item.output_index,
            "content_index":index, "delta":delta,
        });
        if kind == AssistantPartKind::Text {
            payload["logprobs"] = json!([]);
        }
        emit_numbered(&mut self.sequence_number, event, payload, out);
    }

    fn emit_tool_call_delta(
        &mut self,
        position: usize,
        call: &Value,
        out: &mut Vec<u8>,
    ) -> Result<(), AdapterError> {
        // OpenAI 兼容端点在首片给 index/id/name,后续片只给 index + arguments
        let index = call["index"].as_u64().unwrap_or(position as u64);
        let slot = match self.tool_calls.iter().position(|item| item.index == index) {
            Some(found) => found,
            None => {
                let call_id = call["id"].as_str().unwrap_or("").to_string();
                let chat_name = call["function"]["name"].as_str().unwrap_or("").to_string();
                // 桥接只认上游工具名精确的 apply_patch;缺 call_id 的 custom
                // call 到收口时按不可信载荷走失败终帧(不在中途宣告)。
                let custom_apply_patch = self.apply_patch_bridge && chat_name == "apply_patch";
                // 首个 delta 即固定恢复身份:只有本轮声明过的 namespaced 工具
                // 才可恢复,仅历史引用产生的别名直接 Upstream。
                let (name, namespace) = if custom_apply_patch {
                    (chat_name.clone(), None)
                } else {
                    match self.codex_tool_map.response_identity(&chat_name)? {
                        Some(identity) => (identity.name.clone(), Some(identity.namespace.clone())),
                        None => (chat_name.clone(), None),
                    }
                };
                let mut item = ToolCallItem {
                    index,
                    call_id,
                    chat_name,
                    name,
                    namespace,
                    arguments: String::new(),
                    output_index: None,
                    custom_apply_patch,
                };
                if !custom_apply_patch && !self.codex_reasoning_replay {
                    self.ensure_started(out);
                    let output_index = self.output_index;
                    self.output_index += 1;
                    self.emit_function_added(output_index, &item, out);
                    item.output_index = Some(output_index);
                }
                self.tool_calls.push(item);
                self.tool_calls.len() - 1
            }
        };
        let item = &mut self.tool_calls[slot];
        let id = call["id"].as_str().filter(|id| !id.is_empty());
        let chat_name = call["function"]["name"]
            .as_str()
            .filter(|name| !name.is_empty());
        if id.is_some_and(|id| id != item.call_id)
            || chat_name.is_some_and(|name| name != item.chat_name)
        {
            return Err(super::invalid_tool_identity());
        }
        if let Some(arguments) = call["function"]["arguments"].as_str() {
            if !arguments.is_empty() {
                item.arguments.push_str(arguments);
                if let Some(output_index) = item.output_index {
                    emit_numbered(
                        &mut self.sequence_number,
                        "response.function_call_arguments.delta",
                        json!({
                            "type": "response.function_call_arguments.delta",
                            "item_id": item.call_id,
                            "output_index": output_index,
                            "delta": arguments,
                        }),
                        out,
                    );
                }
            }
        }
        Ok(())
    }

    fn emit_function_added(&mut self, output_index: u64, call: &ToolCallItem, out: &mut Vec<u8>) {
        let mut item = json!({
            "type":"function_call", "id":call.call_id, "call_id":call.call_id,
            "name":call.name, "arguments":"", "status":"in_progress",
        });
        if let Some(namespace) = &call.namespace {
            item["namespace"] = json!(namespace);
        }
        emit_numbered(
            &mut self.sequence_number,
            "response.output_item.added",
            json!({
                "type":"response.output_item.added", "output_index":output_index,
                "item": item,
            }),
            out,
        );
    }

    /// 上游流失败 → `response.failed`(不透传错误细节)并进入终态。
    fn emit_failed(&mut self, out: &mut Vec<u8>) {
        if self.terminal {
            return;
        }
        self.ensure_started(out);
        self.terminal = true;
        self.reasoning = String::new();
        self.assistant_item = None;
        self.tool_calls.clear();
        // 2026-10-28:失败结局要如实上报给转发层(poison 收口同样经这里)。
        self.upstream_failed = true;
        emit_numbered(
            &mut self.sequence_number,
            "response.failed",
            json!({
                "type": "response.failed",
                "response": {"id":self.response_id, "object":"response", "created_at":self.created_at,
                    "model":self.model, "status":"failed", "output":[],
                    "error":{"code":"server_error", "message":"upstream stream interrupted"}},
            }),
            out,
        );
    }

    /// 有明确终局才交付完整 item，非正常收尾不会交付部分工具调用。
    fn flush_terminal(&mut self, out: &mut Vec<u8>) {
        if self.terminal {
            return;
        }
        let Some(reason) = self.finish_reason else {
            self.emit_failed(out);
            return;
        };
        let incomplete = reason.incomplete_reason();
        let mut call_ids = std::collections::HashSet::with_capacity(self.tool_calls.len());
        if !reason.agrees_with_tool_calls(!self.tool_calls.is_empty())
            || (incomplete.is_none()
                && self.tool_calls.iter().any(|call| {
                    !valid_function_call(&call.call_id, &call.chat_name, &call.arguments)
                        || !call_ids.insert(call.call_id.as_str())
                }))
        {
            self.emit_failed(out);
            return;
        }
        // 2026-11-21 Task 3:桥接 custom call 的收口纪律 —— 完成前已按
        // index 累积完整 arguments(不切半截 JSON);可执行 patch item 只有
        // 同时满足:① 流内终局证据是**干净的** `tool_calls`(缺失 / null /
        // 矛盾 / 负向终局都不可交付,已拒绝的流不可被后到的正向信号或
        // 真实 [DONE] 翻案);② 非空白 call_id;③ 严格 `{input}` 反序列化
        // 成功。任何偏差都按不可信上游载荷处理:只发错误终帧,绝不补成功
        // 终帧。
        if self.apply_patch_bridge
            && self.tool_calls.iter().any(|call| {
                call.custom_apply_patch
                    && (reason != ChatFinish::ToolCalls
                        || call.call_id.trim().is_empty()
                        || unwrap_apply_patch_arguments(&call.arguments).is_err())
            })
        {
            self.emit_failed(out);
            return;
        }
        self.terminal = true;
        self.ensure_started(out);
        let mut output: Vec<(u64, Value)> = Vec::new();
        if let Some(assistant) = self.assistant_item.take() {
            let mut content = Vec::with_capacity(assistant.parts.len());
            for (index, part) in assistant.parts.into_iter().enumerate() {
                let event = part.kind.done_event();
                let mut payload = json!({
                    "type":event, "item_id":assistant.item_id,
                    "output_index":assistant.output_index, "content_index":index,
                });
                match part.kind {
                    AssistantPartKind::Text => {
                        payload["text"] = json!(part.text);
                        payload["logprobs"] = json!([]);
                    }
                    AssistantPartKind::Refusal => payload["refusal"] = json!(part.text),
                }
                emit_numbered(&mut self.sequence_number, event, payload, out);
                let part = part.kind.part(&part.text);
                emit_numbered(
                    &mut self.sequence_number,
                    "response.content_part.done",
                    json!({
                        "type":"response.content_part.done", "item_id":assistant.item_id,
                        "output_index":assistant.output_index, "content_index":index, "part":part,
                    }),
                    out,
                );
                content.push(part);
            }
            let item = json!({
                "type": "message",
                "id": assistant.item_id,
                "status": if incomplete.is_some() { "incomplete" } else { "completed" },
                "role": "assistant",
                "content": content,
            });
            emit_numbered(
                &mut self.sequence_number,
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": assistant.output_index,
                    "item": item,
                }),
                out,
            );
            output.push((assistant.output_index, item));
        }
        // Codex 只维护一个活动 item，先结束直播正文，再交付推理和工具。
        if !self.reasoning.is_empty() {
            let output_index = self.output_index;
            self.output_index += 1;
            let id = format!("rs_{}", self.response_id);
            let item = responses_reasoning_item(&id, &std::mem::take(&mut self.reasoning));
            emit_numbered(
                &mut self.sequence_number,
                "response.output_item.added",
                json!({
                    "type":"response.output_item.added", "output_index":output_index,
                    "item":{"type":"reasoning", "id":id, "summary":[]},
                }),
                out,
            );
            emit_numbered(
                &mut self.sequence_number,
                "response.output_item.done",
                json!({
                    "type":"response.output_item.done", "output_index":output_index, "item":item,
                }),
                out,
            );
            output.push((output_index, item));
        }
        for call in std::mem::take(&mut self.tool_calls) {
            if incomplete.is_some() {
                break;
            }
            let output_index = call.output_index.unwrap_or_else(|| {
                let index = self.output_index;
                self.output_index += 1;
                index
            });
            let item = if call.custom_apply_patch {
                // 收口校验已在上方统一通过;unwrap 只可能成功。
                let input = unwrap_apply_patch_arguments(&call.arguments)
                    .expect("flush 前已校验 custom wrapper");
                let item = json!({
                    "type": "custom_tool_call",
                    "id": call.call_id,
                    "call_id": call.call_id,
                    "name": "apply_patch",
                    "input": input,
                });
                // custom call 完成前未宣告:added 与 done 一起交付同一个
                // 完整 item。
                emit_numbered(
                    &mut self.sequence_number,
                    "response.output_item.added",
                    json!({
                        "type": "response.output_item.added",
                        "output_index": output_index,
                        "item": item,
                    }),
                    out,
                );
                item
            } else {
                if call.output_index.is_none() {
                    self.emit_function_added(output_index, &call, out);
                }
                emit_numbered(
                    &mut self.sequence_number,
                    "response.function_call_arguments.done",
                    json!({
                        "type":"response.function_call_arguments.done", "item_id":call.call_id,
                        "output_index":output_index, "name":call.name, "arguments":call.arguments,
                    }),
                    out,
                );
                {
                    let mut item = json!({
                        "type": "function_call",
                        "id": call.call_id,
                        "call_id": call.call_id,
                        "name": call.name,
                        "arguments": call.arguments,
                        "status": "completed",
                    });
                    if let Some(namespace) = &call.namespace {
                        item["namespace"] = json!(namespace);
                    }
                    item
                }
            };
            emit_numbered(
                &mut self.sequence_number,
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item,
                }),
                out,
            );
            output.push((output_index, item));
        }
        output.sort_unstable_by_key(|(index, _)| *index);
        let output: Vec<Value> = output.into_iter().map(|(_, item)| item).collect();
        let mut response = json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "model": self.model,
            "status": if incomplete.is_some() { "incomplete" } else { "completed" },
            "output": output,
        });
        if let Some(usage) = &self.usage {
            response["usage"] = usage_to_responses(usage);
        }
        let event = if let Some(reason) = incomplete {
            response["incomplete_details"] = json!({"reason":reason});
            "response.incomplete"
        } else {
            "response.completed"
        };
        emit_numbered(
            &mut self.sequence_number,
            event,
            json!({"type": event, "response": response}),
            out,
        );
    }
}

/// 增量识别 SSE 的 CR、LF 和 CRLF，跨 chunk 的 CRLF 只算一个换行。
/// 事件结束于 CR 时立即派发，后续可选 LF 不计入下一个事件。
pub(crate) struct SseFramer {
    scan_from: usize,
    line_start: bool,
    after_cr: bool,
    skip_leading_lf: bool,
}

impl Default for SseFramer {
    fn default() -> Self {
        Self {
            scan_from: 0,
            line_start: true,
            after_cr: false,
            skip_leading_lf: false,
        }
    }
}

impl SseFramer {
    pub(crate) fn take_event(&mut self, pending: &mut Vec<u8>) -> Option<Vec<u8>> {
        if self.skip_leading_lf {
            if pending.is_empty() {
                return None;
            }
            if pending[0] == b'\n' {
                pending.drain(..1);
            }
            self.skip_leading_lf = false;
        }
        while self.scan_from < pending.len() {
            let i = self.scan_from;
            let byte = pending[i];
            self.scan_from += 1;
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if matches!(byte, b'\r' | b'\n') {
                if self.line_start {
                    let event = pending[..i].to_vec();
                    pending.drain(..i + 1);
                    *self = Self::default();
                    self.skip_leading_lf = byte == b'\r';
                    return Some(event);
                }
                self.line_start = true;
                self.after_cr = byte == b'\r';
            } else {
                self.line_start = false;
            }
        }
        None
    }

    /// 末尾 CR 占满预算时，已收到的可选 LF 仍属于本事件。若 LF 尚未
    /// 到达则先派发裸 CR；迟到 LF 虽超过单事件原始预算一字节，仍计入
    /// 全流预算且不占下一个事件的缓冲，不能事后撤回已派发事件。
    pub(crate) fn over_limit_with_following_lf(
        &self,
        event: &[u8],
        pending: &[u8],
        remaining: &[u8],
    ) -> bool {
        self.skip_leading_lf
            && event.len() + 1 == MAX_SSE_EVENT_BYTES
            && pending.first().or_else(|| remaining.first()) == Some(&b'\n')
    }
}

/// 追加一个 Responses SSE 事件。
pub(crate) fn sse_event(name: &str, data: &Value, out: &mut Vec<u8>) {
    out.extend_from_slice(format!("event: {name}\ndata: {data}\n\n").as_bytes());
}

fn emit_numbered(sequence: &mut u64, name: &str, mut data: Value, out: &mut Vec<u8>) {
    data["sequence_number"] = json!(*sequence);
    *sequence += 1;
    sse_event(name, &data, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_options_omit_empty_model_and_preserve_explicit_model() {
        let options = ChatAdapterOptions {
            omit_empty_model: true,
            ..Default::default()
        };
        let default_req = br#"{"model":"","input":"hi"}"#;
        let (codex_default, _) =
            codex_responses_request_to_chat_with_options(default_req, options).unwrap();
        assert!(json_of(&codex_default).get("model").is_none());
        let generic_default = responses_request_to_chat_with_options(default_req, options).unwrap();
        assert!(json_of(&generic_default).get("model").is_none());

        let explicit_req = br#"{"model":"kimi-k2","input":"hi"}"#;
        let (codex_explicit, _) =
            codex_responses_request_to_chat_with_options(explicit_req, options).unwrap();
        assert_eq!(json_of(&codex_explicit)["model"], "kimi-k2");
        let generic_explicit =
            responses_request_to_chat_with_options(explicit_req, options).unwrap();
        assert_eq!(json_of(&generic_explicit)["model"], "kimi-k2");
    }

    #[test]
    fn builtin_options_flatten_system_assistant_text_while_preserving_multimodal_user_and_json_schema(
    ) {
        let request = json!({
            "model": "",
            "input": [
                {"type":"message","role":"developer","content":[{"type":"input_text","text":"Project rules"}]},
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"Look at this image"},
                    {"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}
                ]},
                {"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"Checking "},
                    {"type":"output_text","text":"screenshot."}
                ]}
            ],
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "memory_phase1",
                    "strict": true,
                    "schema": {"type": "object", "properties": {"summary": {"type": "string"}}}
                }
            }
        });
        let options = ChatAdapterOptions {
            omit_empty_model: true,
            flatten_text_only_system_assistant: true,
            multimodal_tool_output: true,
            developer_role: DeveloperRolePolicy::System,
            deepseek_chat: false,
            ..Default::default()
        };
        let (out, _) = codex_responses_request_to_chat_with_options(
            &serde_json::to_vec(&request).unwrap(),
            options,
        )
        .unwrap();
        let out = json_of(&out);
        assert!(out.get("model").is_none());
        assert_eq!(
            out["messages"][0],
            json!({"role": "system", "content": "Project rules"})
        );
        assert_eq!(out["messages"][1]["role"], "user");
        assert_eq!(out["messages"][1]["content"][0]["type"], "text");
        assert_eq!(
            out["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(
            out["messages"][2],
            json!({"role": "assistant", "content": "Checking screenshot."})
        );
        assert_eq!(out["response_format"]["type"], "json_schema");
        assert_eq!(
            out["response_format"]["json_schema"]["name"],
            "memory_phase1"
        );
    }

    #[test]
    fn deepseek_chat_uses_text_history_and_supported_instruction_roles() {
        let body = br#"{"input":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"Project rules"}]},
            {"role":"user","content":"Inspect this change"},
            {"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"Reading "},{"type":"output_text","text":"the change."}
            ]},
            {"type":"function_call","call_id":"call-1","name":"inspect","arguments":"{}"},
            {"type":"function_call_output","call_id":"call-1","output":"done"}
        ]}"#;
        let options = ChatAdapterOptions {
            deepseek_chat: true,
            developer_role: DeveloperRolePolicy::System,
            ..Default::default()
        };
        let (out, _) = codex_responses_request_to_chat_with_options(body, options).unwrap();
        let messages = json_of(&out)["messages"].clone();
        assert_eq!(
            messages[0],
            json!({"role":"system","content":"Project rules"})
        );
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[2]["content"], "Reading the change.");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call-1");
        assert_eq!(messages[3]["tool_call_id"], "call-1");
        let generic = json_of(&responses_request_to_chat_with_options(body, options).unwrap());
        assert_eq!(generic["messages"][0], messages[0]);
        assert_eq!(generic["messages"][2]["content"], messages[2]["content"]);
        let (out, _) = codex_responses_request_to_chat(body).unwrap();
        let default_messages = json_of(&out)["messages"].clone();
        assert_eq!(default_messages[0]["role"], "developer");
        assert_eq!(default_messages[2]["content"][0]["text"], "Reading ");
    }

    #[test]
    fn deepseek_chat_rejects_a_json_schema_without_downgrading_it() {
        let body = br#"{"input":"review","text":{"format":{"type":"json_schema","name":"review","strict":true,"schema":{"type":"object"}}}}"#;
        let options = ChatAdapterOptions {
            deepseek_chat: true,
            developer_role: DeveloperRolePolicy::System,
            ..Default::default()
        };
        assert!(
            matches!(codex_responses_request_to_chat_with_options(body, options),
            Err(AdapterError::Unsupported(field)) if field == "text.format.json_schema")
        );
        assert!(
            matches!(responses_request_to_chat_with_options(body, options),
            Err(AdapterError::Unsupported(field)) if field == "text.format.json_schema")
        );
        assert_eq!(
            json_of(&responses_request_to_chat(body).unwrap())["response_format"]["type"],
            "json_schema"
        );
    }

    #[test]
    fn chat_adaptation_rejects_compacted_responses_history() {
        for kind in ["compaction", "compaction_summary", "context_compaction"] {
            let request = json!({"input":[
                {"type":kind,"id":"cmp_synthetic","encrypted_content":"sealed-summary-fixture"},
                {"role":"user","content":"continue"}
            ]});
            let body = serde_json::to_vec(&request).unwrap();
            assert!(matches!(responses_request_to_chat(&body),
                Err(AdapterError::Unsupported(field)) if field == "input.compaction"));
            assert!(matches!(codex_responses_request_to_chat(&body),
                Err(AdapterError::Unsupported(field)) if field == "input.compaction"));
        }
    }

    #[test]
    fn official_openai_chat_preserves_fast_tier_and_verbosity() {
        let options = ChatAdapterOptions {
            openai_chat: true,
            ..Default::default()
        };
        for tier in ["fast", "priority"] {
            let request = json!({"input":"review", "service_tier":tier,
                "text":{"verbosity":"low","format":{"type":"json_object"}}});
            let body = serde_json::to_vec(&request).unwrap();
            let (out, _) = codex_responses_request_to_chat_with_options(&body, options).unwrap();
            let out = json_of(&out);
            assert_eq!(out["service_tier"], tier);
            assert_eq!(out["verbosity"], "low");
            assert_eq!(out["response_format"]["type"], "json_object");
            let unknown = json_of(&responses_request_to_chat(&body).unwrap());
            assert!(unknown.get("service_tier").is_none());
            assert!(unknown.get("verbosity").is_none());
        }
        let body =
            br#"{"input":"review","service_tier":"ultrafast","text":{"verbosity":"unexpected"}}"#;
        let out = json_of(&responses_request_to_chat_with_options(body, options).unwrap());
        assert!(out.get("service_tier").is_none());
        assert!(out.get("verbosity").is_none());
    }

    #[test]
    fn codex_replays_plain_reasoning_with_its_tool_calls() {
        let request = json!({"model":"m", "reasoning":{"effort":"xhigh"}, "input":[
            {"role":"user","content":"task"},
            {"type":"reasoning","content":[{"type":"reasoning_text","text":"思考"}],
             "summary":[{"type":"summary_text","text":"not raw"}],"encrypted_content":null},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"note"}]},
            {"type":"function_call","call_id":"call_1","name":"inspect","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"done"},
            {"type":"reasoning","encrypted_content":"foreign-opaque","content":[{"type":"reasoning_text","text":"not portable"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"final"}]}
        ]});
        let (out, _) =
            codex_responses_request_to_chat(&serde_json::to_vec(&request).unwrap()).unwrap();
        let out = json_of(&out);
        assert_eq!(out["reasoning_effort"], "xhigh");
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1]["reasoning_content"], "思考");
        assert_eq!(messages[1]["content"][0]["text"], "note");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_1");
        assert!(messages[3].get("reasoning_content").is_none());
    }

    #[test]
    fn chat_stream_requires_a_semantic_finish_before_done_or_eof() {
        for suffix in [b"".as_slice(), b"data: [DONE]\n\n"] {
            let mut converter = ChatSseToResponses::new("m".into());
            let mut out = converter
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{"content":"partial"}}]}),
                ))
                .unwrap();
            out.extend(converter.push(suffix).unwrap());
            out.extend(converter.finish().unwrap());
            let names = event_names(&out);
            assert_eq!(names.last().map(String::as_str), Some("response.failed"));
            assert!(!names.iter().any(|name| name == "response.completed"));
        }
    }

    #[test]
    fn explicit_chat_sse_error_is_terminal_even_without_data() {
        let mut converter = ChatSseToResponses::new("m".into());
        let out = converter.push(b"event: error\n\n").unwrap();
        let events = sse_events(&out);
        assert_eq!(event_names(&out), ["response.created", "response.failed"]);
        assert_eq!(events[0].1["response"]["id"], events[1].1["response"]["id"]);
        assert_eq!(events[0].1["sequence_number"], 0);
        assert_eq!(events[1].1["sequence_number"], 1);
        assert!(converter.upstream_failed());
    }

    #[test]
    fn chat_refusal_round_trips_with_assistant_text() {
        let chat = json!({"choices":[{"message":{"role":"assistant","content":"Status. ",
            "refusal":"I can’t do that."},"finish_reason":"stop"}]});
        let output =
            json_of(&chat_response_to_responses(&serde_json::to_vec(&chat).unwrap(), "m").unwrap());
        let parts = &output["output"][0]["content"];
        assert_eq!(parts[0]["text"], "Status. ");
        assert_eq!(
            parts[1],
            json!({"type":"refusal","refusal":"I can’t do that."})
        );
        let request = json!({"input":output["output"]});
        let replay =
            json_of(&responses_request_to_chat(&serde_json::to_vec(&request).unwrap()).unwrap());
        assert_eq!(
            replay["messages"][0]["content"],
            json!([{"type":"text","text":"Status. "}])
        );
        assert_eq!(replay["messages"][0]["refusal"], "I can’t do that.");
    }

    #[test]
    fn chat_stream_declares_and_closes_text_and_refusal_parts() {
        let mut stream = ChatSseToResponses::new("m".into());
        let mut out = Vec::new();
        for delta in [
            json!({"content":"Status. "}),
            json!({"refusal":"I can’t"}),
            json!({"refusal":" do that."}),
        ] {
            out.extend(
                stream
                    .push(&chat_chunk(json!({"choices":[{"delta":delta}]})))
                    .unwrap(),
            );
        }
        out.extend(
            stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                ))
                .unwrap(),
        );
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.content_part.added",
                "response.refusal.delta",
                "response.refusal.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.refusal.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        for (sequence, (_, payload)) in events.iter().enumerate() {
            assert_eq!(payload["sequence_number"], sequence);
        }
        assert_eq!(events[3].1["logprobs"], json!([]));
        assert_eq!(events[5].1["content_index"], 1);
        assert_eq!(events[5].1["delta"], "I can’t");
        assert_eq!(events[9].1["refusal"], "I can’t do that.");
        assert_eq!(
            events[0].1["response"]["id"],
            events[12].1["response"]["id"]
        );
        assert_eq!(
            events[12].1["response"]["output"][0]["content"][1],
            json!({"type":"refusal","refusal":"I can’t do that."})
        );
    }

    #[test]
    fn codex_receives_refusal_in_its_supported_text_shape() {
        let chat = json!({"choices":[{"message":{"role":"assistant","content":null,
            "refusal":"I can’t do that."},"finish_reason":"stop"}]});
        let output = json_of(
            &chat_response_to_responses_with_options(
                &serde_json::to_vec(&chat).unwrap(),
                "m",
                false,
                true,
            )
            .unwrap(),
        );
        assert_eq!(output["output"][0]["content"][0]["type"], "output_text");
        assert_eq!(
            output["output"][0]["content"][0]["text"],
            "I can’t do that."
        );

        let mut stream = ChatSseToResponses::new("m".into());
        stream.set_codex_reasoning_replay(true);
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{
                "delta":{"refusal":"I can’t do that."},"finish_reason":"stop"
            }]})))
            .unwrap();
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        assert!(events
            .iter()
            .any(|(event, payload)| event == "response.output_text.delta"
                && payload["delta"] == "I can’t do that."));
        let output = &events.last().unwrap().1["response"]["output"][0];
        assert_eq!(output["content"][0]["type"], "output_text");
        assert_eq!(output["content"][0]["text"], "I can’t do that.");
    }

    #[test]
    fn codex_stream_keeps_assistant_active_until_done_then_delivers_tools() {
        let context = cua_context();
        let mut stream = ChatSseToResponses::new("m".into());
        stream.set_codex_reasoning_replay(true);
        stream.set_codex_tool_map(context.tool_map.clone());
        let mut out = Vec::new();
        for delta in [
            json!({"reasoning_content":"Planning", "content":"Checking "}),
            json!({"tool_calls":[{"index":0,"id":"call_read","function":{"name":NAMESPACED_JS_ALIAS,"arguments":"{}"}}]}),
            json!({"content":"the report."}),
        ] {
            out.extend(
                stream
                    .push(&chat_chunk(json!({"choices":[{"delta":delta}]})))
                    .unwrap(),
            );
        }
        let live = sse_events(&out);
        assert_eq!(
            live.iter()
                .filter(|(name, _)| name == "response.output_item.added")
                .map(|(_, part)| part["item"]["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["message"]
        );
        out.extend(
            stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        let mut active_id = None;
        for (name, item) in &events {
            match name.as_str() {
                "response.output_item.added" => {
                    assert!(active_id.replace(&item["item"]["id"]).is_none());
                }
                "response.output_item.done" => {
                    assert_eq!(active_id.take().unwrap(), &item["item"]["id"])
                }
                "response.output_text.delta" => assert_eq!(active_id.unwrap(), &item["item_id"]),
                _ => {}
            }
        }
        assert!(active_id.is_none());
        // flush 期才补发的 function_call `output_item.added` 也必须携带恢复后的
        // name+namespace,不能只在 completed 快照里正确(真实 Codex SSE 形状)。
        let added_call = events
            .iter()
            .find(|(name, payload)| {
                name == "response.output_item.added" && payload["item"]["type"] == "function_call"
            })
            .expect("flush 期必须补发 function_call 的 output_item.added");
        assert_eq!(added_call.1["item"]["name"], "js");
        assert_eq!(added_call.1["item"]["namespace"], "mcp__cua_repl");
        assert_eq!(added_call.1["item"]["call_id"], "call_read");
        assert!(
            !added_call.1["item"]
                .as_object()
                .unwrap()
                .values()
                .any(|part| part.as_str() == Some(NAMESPACED_JS_ALIAS)),
            "added item 不得泄露 Chat 别名"
        );
        let completed_call = events.last().unwrap().1["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .expect("completed 快照必须含同一个 function_call");
        assert_eq!(completed_call["name"], "js");
        assert_eq!(completed_call["namespace"], "mcp__cua_repl");
        assert_eq!(completed_call["call_id"], "call_read");
        let mut replay = events.last().unwrap().1["response"]["output"]
            .as_array()
            .unwrap()
            .clone();
        replay.push(
            json!({"type":"function_call_output","call_id":"call_read","output":"Found it."}),
        );
        let (body, _) =
            codex_responses_request_to_chat(&serde_json::to_vec(&json!({"input":replay})).unwrap())
                .unwrap();
        let replay = json_of(&body);
        assert_eq!(replay["messages"][0]["reasoning_content"], "Planning");
        assert_eq!(
            replay["messages"][0]["content"][0]["text"],
            "Checking the report."
        );
        assert_eq!(replay["messages"][0]["tool_calls"][0]["id"], "call_read");
        assert_eq!(replay["messages"][1]["tool_call_id"], "call_read");
    }

    #[test]
    fn chat_stream_never_completes_tools_with_arguments_added_after_semantic_finish() {
        let mut stream = ChatSseToResponses::new("m".into());
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{"index":0, "delta":{
            "tool_calls":[{"index":0,"id":"call_1","function":{"name":"inspect","arguments":"{"}}]
        },"finish_reason":"tool_calls"}]})))
            .unwrap();
        out.extend(
            stream
                .push(&chat_chunk(json!({"choices":[{"index":0,"delta":{
                    "tool_calls":[{"index":0,"function":{"arguments":"}"}}]
                }}]})))
                .unwrap(),
        );
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let names = event_names(&out);
        assert_eq!(names.last().map(String::as_str), Some("response.failed"));
        assert!(!names.iter().any(|name| name == "response.output_item.done"));
    }

    #[test]
    fn chat_stream_message_ids_are_unique_across_turns() {
        let first_item_id = || {
            let mut stream = ChatSseToResponses::new("m".into());
            let out = stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{"content":"text"}}]}),
                ))
                .unwrap();
            sse_events(&out)
                .into_iter()
                .find(|(name, _)| name == "response.output_item.added")
                .unwrap()
                .1["item"]["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_ne!(first_item_id(), first_item_id());
    }

    #[test]
    fn chat_tool_items_require_coherent_finish_and_complete_json() {
        for (reason, arguments) in [
            (Value::Null, "{}"),
            (json!("stop"), "{}"),
            (json!("tool_calls"), "{"),
            (json!("tool_calls"), "[]"),
        ] {
            let calls =
                json!([{"id":"call_1","function":{"name":"inspect","arguments":arguments}}]);
            let body =
                json!({"choices":[{"message":{"tool_calls":calls}, "finish_reason":reason}]});
            assert!(matches!(
                chat_response_to_responses(&serde_json::to_vec(&body).unwrap(), "m"),
                Err(AdapterError::Upstream(_))
            ));
            let mut stream = ChatSseToResponses::new("m".into());
            let mut out = stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{"tool_calls":calls}, "finish_reason":reason}]}),
                ))
                .unwrap();
            out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
            let names = event_names(&out);
            assert_eq!(names.last().map(String::as_str), Some("response.failed"));
            assert!(!names.iter().any(|name| name == "response.output_item.done"));
        }
    }

    #[test]
    fn chat_stream_rejects_a_changed_tool_call_identity_before_completion() {
        for second in [
            json!({"index":0,"id":"call_other","function":{"arguments":"1}"}}),
            json!({"index":0,"function":{"name":"different","arguments":"1}"}}),
        ] {
            let mut stream = ChatSseToResponses::new("m".into());
            let output = stream
                .push(&chat_chunk(json!({"choices":[{"delta":{
                    "tool_calls":[{"index":0,"id":"call_first","type":"function",
                                   "function":{"name":"inspect","arguments":"{\"limit\":"}}]
                }}]})))
                .unwrap();
            assert!(event_names(&output)
                .iter()
                .any(|name| name == "response.output_item.added"));

            let output = stream
                .push(&chat_chunk(json!({"choices":[{
                    "delta":{"tool_calls":[second]},"finish_reason":"tool_calls"
                }]})))
                .unwrap_or_default();
            let mut events = event_names(&output);
            events.extend(event_names(&stream.push(b"data: [DONE]\n\n").unwrap()));
            events.extend(event_names(&stream.finish().unwrap()));
            assert_eq!(events.last().map(String::as_str), Some("response.failed"));
            assert!(!events
                .iter()
                .any(|name| name == "response.output_item.done"));
        }
    }

    #[test]
    fn codex_replays_reasoning_emitted_by_the_stream_adapter() {
        let mut converter = ChatSseToResponses::new("m".into());
        converter.set_codex_reasoning_replay(true);
        let mut out = converter
            .push(&chat_chunk(
                json!({"choices":[{"delta":{"reasoning_content":"先"}}]}),
            ))
            .unwrap();
        out.extend(converter.push(&chat_chunk(json!({"choices":[{
            "delta":{"reasoning_content":"检查", "tool_calls":[{"id":"call-1","function":{"name":"inspect","arguments":"{}"}}]},
            "finish_reason":"tool_calls"
        }]}))).unwrap());
        out.extend(
            converter
                .push(&chat_chunk(
                    json!({"choices":[],"usage":{"prompt_tokens":2}}),
                ))
                .unwrap(),
        );
        assert!(!converter.is_terminal(), "仍可接收工具终局后的计量帧");
        out.extend(converter.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        let mut replay: Vec<Value> = events
            .iter()
            .filter(|(name, _)| name == "response.output_item.done")
            .map(|(_, event)| event["item"].clone())
            .collect();
        assert_eq!(replay[0]["type"], "reasoning");
        assert!(replay[0].get("encrypted_content").is_none());
        assert_eq!(
            events.last().unwrap().1["response"]["usage"]["input_tokens"],
            2
        );
        replay.push(json!({"type":"function_call_output", "call_id":"call-1", "output":"ok"}));
        let (out, _) =
            codex_responses_request_to_chat(&serde_json::to_vec(&json!({"input":replay})).unwrap())
                .unwrap();
        assert_eq!(json_of(&out)["messages"][0]["reasoning_content"], "先检查");
        assert_eq!(json_of(&out)["messages"][1]["tool_call_id"], "call-1");
    }

    #[test]
    fn codex_replays_streamed_tool_followed_by_assistant_text_with_adjacent_result() {
        let mut stream = ChatSseToResponses::new("m".into());
        stream
            .push(&chat_chunk(json!({"choices":[{"delta":{
                "tool_calls":[{"index":0,"id":"call_read","type":"function",
                               "function":{"name":"read","arguments":"{}"}}]
            }}]})))
            .unwrap();
        stream
            .push(&chat_chunk(json!({"choices":[{
                "delta":{"content":"Checking the report."},"finish_reason":"tool_calls"
            }]})))
            .unwrap();
        let close = stream.push(b"data: [DONE]\n\n").unwrap();
        let events = sse_events(&close);
        let output = events.last().unwrap().1["response"]["output"]
            .as_array()
            .unwrap();
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[1]["type"], "message");
        let mut input = vec![json!({"role":"user","content":"Check the report."})];
        input.extend(output.iter().cloned());
        input.push(
            json!({"type":"function_call_output","call_id":"call_read","output":"Found it."}),
        );
        input.push(json!({"role":"user","content":"Summarize it."}));

        let body = serde_json::to_vec(&json!({"input":input})).unwrap();
        let deepseek = ChatAdapterOptions {
            deepseek_chat: true,
            developer_role: DeveloperRolePolicy::System,
            ..ChatAdapterOptions::default()
        };
        for (adapted, content) in [
            (
                codex_responses_request_to_chat(&body).unwrap().0,
                json!([{"type":"text","text":"Checking the report."}]),
            ),
            (
                codex_responses_request_to_chat_with_options(&body, deepseek)
                    .unwrap()
                    .0,
                json!("Checking the report."),
            ),
            (
                responses_request_to_chat(&body).unwrap(),
                json!([{"type":"text","text":"Checking the report."}]),
            ),
        ] {
            let out = json_of(&adapted);
            assert_eq!(out["messages"][1]["tool_calls"][0]["id"], "call_read");
            assert_eq!(out["messages"][1]["content"], content);
            assert_eq!(out["messages"][2]["tool_call_id"], "call_read");
            assert_eq!(out["messages"][3]["content"], "Summarize it.");
        }
    }

    #[test]
    fn codex_non_stream_reasoning_is_opt_in_and_separate_from_text() {
        let reply = br#"{"choices":[{"message":{"content":"Done.","reasoning_content":"checked"},"finish_reason":"stop"}]}"#;
        let adapted =
            json_of(&chat_response_to_responses_with_options(reply, "m", false, true).unwrap());
        assert_eq!(
            adapted["output"][0]["content"][0],
            json!({"type":"reasoning_text","text":"checked"})
        );
        assert_eq!(adapted["output"][1]["content"][0]["text"], "Done.");
        let generic = json_of(&chat_response_to_responses(reply, "m").unwrap());
        assert_eq!(generic["output"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn chat_options_select_budget_and_cache_without_sending_both_limits() {
        let raw = br#"{"max_output_tokens":1234,"prompt_cache_key":"key","prompt_cache_retention":"in_memory"}"#;
        let adapted = json_of(
            &responses_request_to_chat_with_options(
                raw,
                ChatAdapterOptions {
                    max_completion_tokens: true,
                    prompt_cache: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        assert_eq!(adapted["max_completion_tokens"], 1234);
        assert_eq!(adapted["prompt_cache_key"], "key");
        assert_eq!(adapted["prompt_cache_retention"], "in_memory");
        assert!(adapted.get("max_tokens").is_none());
        let generic = json_of(&responses_request_to_chat(raw).unwrap());
        assert_eq!(generic["max_tokens"], 1234);
        assert!(generic.get("prompt_cache_key").is_none());
    }

    #[test]
    fn tool_image_output_is_preserved_only_on_the_supported_chat_contract() {
        let raw = br#"{"input":[{"type":"function_call_output","call_id":"call-1","output":[
            {"type":"input_text","text":"image follows"},
            {"type":"input_image","image_url":"https://example.com/a.png","detail":"high"}
        ]}]}"#;
        assert!(matches!(
            codex_responses_request_to_chat(raw),
            Err(AdapterError::Unsupported(_))
        ));
        let (adapted, _) = codex_responses_request_to_chat_with_options(
            raw,
            ChatAdapterOptions {
                multimodal_tool_output: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            json_of(&adapted)["messages"][0]["content"],
            json!([
                {"type":"text","text":"image follows"},
                {"type":"image_url","image_url":{"url":"https://example.com/a.png","detail":"high"}}
            ])
        );
    }
    use serde_json::json;

    fn json_of(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).expect("adapter output must be valid JSON")
    }

    /// 把 Responses SSE 输出切成 (event 名, data JSON) 序列便于断言。
    fn sse_events(bytes: &[u8]) -> Vec<(String, Value)> {
        let text = std::str::from_utf8(bytes).expect("adapter SSE output must be UTF-8");
        text.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                let mut name = String::new();
                let mut data = String::new();
                for line in block.split('\n') {
                    if let Some(rest) = line.strip_prefix("event:") {
                        name = rest.trim().to_string();
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        data = rest.trim().to_string();
                    }
                }
                (
                    name,
                    serde_json::from_str(&data).expect("SSE data must be valid JSON"),
                )
            })
            .collect()
    }

    fn event_names(bytes: &[u8]) -> Vec<String> {
        sse_events(bytes)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// Chat 流的一个 data 事件(含结尾空行)。
    fn chat_chunk(payload: Value) -> Vec<u8> {
        format!("data: {payload}\n\n").into_bytes()
    }

    #[test]
    fn streaming_limits_unterminated_events_and_never_completes_after_failure() {
        let mut adapter = ChatSseToResponses::new("kaya/test".into());
        let chunk = vec![b'x'; 1024];
        for _ in 0..MAX_SSE_EVENT_BYTES / chunk.len() {
            assert!(adapter.push(&chunk).unwrap().is_empty());
        }
        assert!(adapter.push(b"x").is_err());
        assert!(adapter.pending.is_empty());
        let tail = String::from_utf8(adapter.finish().unwrap()).unwrap();
        assert!(tail.contains("response.failed"));
        assert!(!tail.contains("response.completed"));
        assert!(adapter.finish().unwrap().is_empty());
    }

    #[test]
    fn streaming_accepts_large_chunks_of_separate_events_but_caps_total_bytes() {
        let mut adapter = ChatSseToResponses::new("kaya/test".into());
        let event = format!(": {}\n\n", "x".repeat(1024));
        let chunk = event
            .repeat(MAX_SSE_EVENT_BYTES / event.len() + 1)
            .into_bytes();
        assert!(chunk.len() > MAX_SSE_EVENT_BYTES);
        // 合并的正常事件不应按 HTTP chunk 大小被误拒;总流量最终受有界预算约束。
        for _ in 0..MAX_STREAM_BYTES / chunk.len() {
            assert!(adapter.push(&chunk).unwrap().is_empty());
        }
        assert!(adapter.push(&chunk).is_err());
        let tail = String::from_utf8(adapter.finish().unwrap()).unwrap();
        assert!(tail.contains("response.failed"));
        assert!(!tail.contains("response.completed"));
    }

    #[test]
    fn converts_basic_responses_request_to_chat() {
        // 适配器收到的是网关已完成别名重写的 body:model 已是上游模型 id。
        let body = br#"{
          "model":"deepseek",
          "instructions":"You are helpful.",
          "input":"hi",
          "max_output_tokens":128,
          "temperature":0.2,
          "stream":false
        }"#;
        let chat = json_of(&responses_request_to_chat(body).unwrap());
        assert_eq!(chat["model"], "deepseek");
        assert_eq!(chat["messages"][0]["role"], "system");
        assert_eq!(chat["messages"][0]["content"], "You are helpful.");
        assert_eq!(chat["messages"][1]["role"], "user");
        assert_eq!(chat["messages"][1]["content"], "hi");
        assert_eq!(chat["max_tokens"], 128);
        assert_eq!(chat["temperature"], 0.2);
        assert_eq!(chat["stream"], false);
    }

    #[test]
    fn preserves_easy_input_messages_without_type() {
        let body = serde_json::to_vec(&json!({"model": "m", "input": [
            {"role": "developer", "content": "Follow these instructions."},
            {"role": "user", "content": [{"type": "input_text", "text": "hello"}]}
        ]}))
        .unwrap();
        let converted = json_of(&responses_request_to_chat(&body).unwrap());
        assert_eq!(
            converted["messages"][0]["content"],
            "Follow these instructions."
        );
        assert_eq!(converted["messages"][1]["content"][0]["text"], "hello");
    }

    #[test]
    fn parallel_function_calls_share_one_assistant_message() {
        let body = serde_json::to_vec(&json!({"model": "m", "input": [
            {"type": "function_call", "call_id": "a", "name": "read", "arguments": "{}"},
            {"type": "reasoning", "summary": []},
            {"type": "function_call", "call_id": "b", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "a", "output": "first"},
            {"type": "function_call_output", "call_id": "b", "output": "second"}
        ]}))
        .unwrap();
        let converted = json_of(&responses_request_to_chat(&body).unwrap());
        let messages = converted["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[1]["tool_call_id"], "a");
        assert_eq!(messages[2]["tool_call_id"], "b");
    }

    #[test]
    fn drops_reasoning_store_and_include_without_failing() {
        let body = br#"{
          "model":"deepseek",
          "input":"hi",
          "reasoning":{"effort":"medium"},
          "store":false,
          "include":["reasoning.encrypted_content"],
          "stream":true
        }"#;
        let chat = json_of(&responses_request_to_chat(body).unwrap());
        assert!(chat.get("reasoning").is_none(), "reasoning 必须静默丢弃");
        assert!(chat.get("store").is_none(), "store 必须静默忽略");
        assert!(chat.get("include").is_none());
        assert_eq!(chat["stream"], true);
        assert_eq!(chat["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn previous_response_id_is_unsupported() {
        let body = br#"{"model":"kaya/deepseek","input":"hi","previous_response_id":"resp_1"}"#;
        assert!(matches!(
            responses_request_to_chat(body),
            Err(AdapterError::Unsupported(field)) if field == "previous_response_id"
        ));
        // 显式 null = 无链式意图,不拒绝。
        let ok = br#"{"model":"deepseek","input":"hi","previous_response_id":null}"#;
        assert!(responses_request_to_chat(ok).is_ok());
    }

    #[test]
    fn converts_tools_and_function_items_to_chat() {
        let body = br#"{
          "model":"deepseek",
          "input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"run ls"}]},
            {"type":"function_call","call_id":"call_1","name":"run_shell","arguments":"{\"cmd\":\"ls\"}"},
            {"type":"function_call_output","call_id":"call_1","output":"total 0"},
            {"type":"reasoning","summary":[]}
          ],
          "tools":[{"type":"function","name":"run_shell","description":"run a shell command",
                    "parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}],
          "tool_choice":{"type":"function","name":"run_shell"},
          "parallel_tool_calls":false
        }"#;
        let chat = json_of(&responses_request_to_chat(body).unwrap());
        assert_eq!(
            chat["messages"].as_array().unwrap().len(),
            3,
            "reasoning 项被丢弃"
        );
        assert_eq!(chat["messages"][0]["role"], "user");
        assert_eq!(
            chat["messages"][0]["content"][0],
            json!({"type":"text","text":"run ls"})
        );
        assert_eq!(chat["messages"][1]["role"], "assistant");
        assert_eq!(chat["messages"][1]["content"], Value::Null);
        assert_eq!(chat["messages"][1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(chat["messages"][1]["tool_calls"][0]["type"], "function");
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["name"],
            "run_shell"
        );
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["arguments"],
            "{\"cmd\":\"ls\"}"
        );
        assert_eq!(chat["messages"][2]["role"], "tool");
        assert_eq!(chat["messages"][2]["tool_call_id"], "call_1");
        assert_eq!(chat["messages"][2]["content"], "total 0");
        assert_eq!(chat["tools"][0]["type"], "function");
        assert_eq!(chat["tools"][0]["function"]["name"], "run_shell");
        assert_eq!(
            chat["tools"][0]["function"]["description"],
            "run a shell command"
        );
        assert_eq!(chat["tools"][0]["function"]["parameters"]["type"], "object");
        assert_eq!(
            chat["tool_choice"],
            json!({"type":"function","function":{"name":"run_shell"}})
        );
        assert_eq!(chat["parallel_tool_calls"], false);
    }

    #[test]
    fn converts_image_input_item_and_text_format() {
        let body = r#"{
          "model":"deepseek",
          "input":[{"type":"message","role":"user","content":[
            {"type":"input_text","text":"看这张图"},
            {"type":"input_image","image_url":"data:image/png;base64,AAA"}
          ]}],
          "text":{"format":{"type":"json_schema","name":"codex_output_schema","strict":true,
                            "schema":{"type":"object"}}}
        }"#;
        let chat = json_of(&responses_request_to_chat(body.as_bytes()).unwrap());
        assert_eq!(
            chat["messages"][0]["content"][0],
            json!({"type":"text","text":"看这张图"})
        );
        assert_eq!(
            chat["messages"][0]["content"][1],
            json!({"type":"image_url","image_url":{"url":"data:image/png;base64,AAA"}})
        );
        // Responses 的 text.format 是平铺 json_schema,Chat 要求嵌在 json_schema 键下
        assert_eq!(chat["response_format"]["type"], "json_schema");
        assert_eq!(
            chat["response_format"]["json_schema"]["name"],
            "codex_output_schema"
        );
        assert_eq!(chat["response_format"]["json_schema"]["strict"], true);
        assert_eq!(
            chat["response_format"]["json_schema"]["schema"]["type"],
            "object"
        );
    }

    #[test]
    fn rejects_unmappable_request_shapes() {
        assert!(matches!(
            responses_request_to_chat(b"[]"),
            Err(AdapterError::InvalidRequest(_))
        ));
        assert!(matches!(
            responses_request_to_chat(b"not json"),
            Err(AdapterError::InvalidRequest(_))
        ));
        assert!(matches!(
            responses_request_to_chat(br#"{"model":"m","input":42}"#),
            Err(AdapterError::InvalidRequest(_))
        ));
        assert!(matches!(
            responses_request_to_chat(br#"{"model":"m","input":[7]}"#),
            Err(AdapterError::InvalidRequest(_))
        ));
        assert!(matches!(
            responses_request_to_chat(br#"{"model":"m","input":"hi","tools":{}}"#),
            Err(AdapterError::InvalidRequest(_))
        ));
        assert!(matches!(
            responses_request_to_chat(
                br#"{"model":"m","input":"hi","tools":[{"type":"web_search"}]}"#
            ),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    #[test]
    fn converts_basic_chat_response_to_responses() {
        let chat = br#"{"id":"chatcmpl-1","object":"chat.completion","created":42,"model":"deepseek",
          "choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],
          "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,
            "prompt_tokens_details":{"cached_tokens":4},
            "completion_tokens_details":{"reasoning_tokens":2}}}"#;
        let resp = json_of(&chat_response_to_responses(chat, "kaya/deepseek").unwrap());
        assert_eq!(resp["id"], "chatcmpl-1");
        assert_eq!(resp["object"], "response");
        assert_eq!(resp["model"], "kaya/deepseek");
        assert_eq!(resp["status"], "completed");
        assert_eq!(resp["created_at"], 42);
        assert_eq!(resp["output"][0]["type"], "message");
        assert_eq!(resp["output"][0]["role"], "assistant");
        assert_eq!(
            resp["output"][0]["content"][0],
            json!({"type":"output_text","text":"hello","annotations":[],"logprobs":[]})
        );
        assert_eq!(resp["usage"]["input_tokens"], 10);
        assert_eq!(resp["usage"]["output_tokens"], 5);
        assert_eq!(resp["usage"]["total_tokens"], 15);
        assert_eq!(resp["usage"]["input_tokens_details"]["cached_tokens"], 4);
        assert_eq!(
            resp["usage"]["output_tokens_details"]["reasoning_tokens"],
            2
        );
    }

    #[test]
    fn converts_tool_calls_back_to_responses_items() {
        let chat = br#"{"id":"x","object":"chat.completion","created":0,"model":"deepseek",
          "choices":[{"index":0,"message":{"role":"assistant","content":null,
          "tool_calls":[{"id":"call_1","type":"function","function":{"name":"run_shell","arguments":"{\"cmd\":\"ls\"}"}}]},
          "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let resp = json_of(&chat_response_to_responses(chat, "kaya/deepseek").unwrap());
        assert_eq!(resp["object"], "response");
        assert_eq!(resp["model"], "kaya/deepseek");
        assert_eq!(resp["status"], "completed");
        assert_eq!(resp["output"][0]["type"], "function_call");
        assert_eq!(resp["output"][0]["name"], "run_shell");
        assert_eq!(resp["output"][0]["call_id"], "call_1");
        assert_eq!(resp["output"][0]["arguments"], "{\"cmd\":\"ls\"}");
        assert_eq!(resp["usage"]["input_tokens"], 10);
    }

    #[test]
    fn length_finish_reason_maps_to_incomplete_status() {
        let chat =
            br#"{"choices":[{"message":{"content":"x"},"finish_reason":"length"}],"usage":{}}"#;
        let resp = json_of(&chat_response_to_responses(chat, "kaya/m").unwrap());
        assert_eq!(resp["status"], "incomplete");
    }

    #[test]
    fn malformed_chat_response_is_upstream_error() {
        assert!(matches!(
            chat_response_to_responses(b"***", "m"),
            Err(AdapterError::Upstream(_))
        ));
        assert!(matches!(
            chat_response_to_responses(br#"{"usage":{}}"#, "m"),
            Err(AdapterError::Upstream(_))
        ));
        assert!(matches!(
            chat_response_to_responses(br#"{"choices":[]}"#, "m"),
            Err(AdapterError::Upstream(_))
        ));
    }

    #[test]
    fn stream_converts_text_deltas_and_completes() {
        let mut conv = ChatSseToResponses::new("kaya/deepseek".into());
        let mut out = Vec::new();
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"}}]}),
            ))
            .unwrap(),
        );
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":"stop"}]}),
            ))
            .unwrap(),
        );
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());

        let events = sse_events(&out);
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        // 文本 delta 之前必须先有 message item(Responses 客户端按 active item 归并 delta)
        assert_eq!(events[1].1["item"]["type"], "message");
        assert_eq!(events[1].1["item"]["role"], "assistant");
        assert_eq!(events[1].1["item"]["content"], json!([]));
        assert_eq!(events[3].1["delta"], "Hel");
        assert_eq!(events[4].1["delta"], "lo");
        assert_eq!(
            events[7].1["item"]["content"][0],
            json!({"type":"output_text","text":"Hello","annotations":[],"logprobs":[]})
        );
        assert_eq!(events[8].1["response"]["model"], "kaya/deepseek");
        assert_eq!(events[8].1["response"]["status"], "completed");
        assert!(events[8].1["response"]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_kaya")));
        // [DONE] 已收口:finish 幂等,不再补 completed
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_buffers_events_split_across_pushes() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let event = chat_chunk(
            json!({"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":"stop"}]}),
        );
        let last = event.len() - 1;

        // 同一事件切三片(切在 JSON 中间),只有凑齐结尾空行才产出
        assert!(conv.push(&event[..10]).unwrap().is_empty());
        assert!(conv.push(&event[10..last]).unwrap().is_empty());
        let out = conv.push(&event[last..]).unwrap();
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta"
            ]
        );

        // [DONE] 也切两片
        assert!(conv.push(b"data: [DO").unwrap().is_empty());
        assert!(conv.push(b"NE]\n").unwrap().is_empty());
        let out = conv.push(b"\n").unwrap();
        assert_eq!(
            event_names(&out),
            [
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed"
            ]
        );

        // 完整事件跨 push 到达后内容不丢
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let mut out = Vec::new();
        for byte in event.iter().chain(b"data: [DONE]\n\n") {
            out.extend(conv.push(std::slice::from_ref(byte)).unwrap());
        }
        let events = sse_events(&out);
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        assert_eq!(events[3].1["delta"], "Hello");
        assert_eq!(
            events[6].1["item"]["content"][0],
            json!({"type":"output_text","text":"Hello","annotations":[],"logprobs":[]})
        );
    }

    #[test]
    fn stream_handles_multibyte_utf8_split_across_pushes() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let event = chat_chunk(json!({"choices":[{"index":0,"delta":{"content":"你好"}}]}));
        let text = std::str::from_utf8(&event).unwrap();
        let first = text.find('你').unwrap();
        let second = text.find('好').unwrap();

        // 切在「你」的 UTF-8 序列中间,再切在「好」的序列中间
        assert!(conv.push(&event[..first + 1]).unwrap().is_empty());
        assert!(conv.push(&event[first + 1..second + 2]).unwrap().is_empty());
        let out = conv.push(&event[second + 2..]).unwrap();
        let events = sse_events(&out);
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta"
            ]
        );
        assert_eq!(events[3].1["delta"], "你好");
    }

    /// 工具调用参数与 SSE 事件在**每个字节边界**被切开都必须得到同一份
    /// Responses SSE(2026-11-15,台账 #144 后续复审:此前只有手挑的三段
    /// 正文切分,工具参数的字节切分没有回归)。
    ///
    /// 归一化去掉实例自生成的 `response.id` / `created_at`;`item_id` /
    /// `call_id` 来自上游,必须逐字稳定(切分不得改变下标或顺序)。
    #[test]
    fn tool_argument_multibyte_survives_every_byte_boundary() {
        let wire = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
            "{\"index\":0,\"id\":\"call_你好\",\"type\":\"function\",",
            "\"function\":{\"name\":\"run_shell\",\"arguments\":\"{\\\"命令\\\":\\\"echo 你好🌍\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
            "{\"index\":0,\"function\":{\"arguments\":\" && ls\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],",
            "\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":5,\"total_tokens\":12}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes();

        fn run(chunks: Vec<&[u8]>) -> String {
            let mut conv = ChatSseToResponses::new("kaya/m".into());
            let mut out = Vec::new();
            for chunk in chunks {
                out.extend(conv.push(chunk).unwrap());
            }
            out.extend(conv.finish().unwrap());
            assert!(!conv.upstream_failed());
            let text = std::str::from_utf8(&out).expect("adapter SSE output must be UTF-8");
            assert!(text.contains("🌍"), "{text}");
            let normalized: Vec<Value> = sse_events(&out)
                .into_iter()
                .map(|(name, mut data)| {
                    if let Some(o) = data.as_object_mut() {
                        o.remove("id");
                        o.remove("created_at");
                    }
                    if let Some(inner) = data.get_mut("response").and_then(|r| r.as_object_mut()) {
                        inner.remove("id");
                        inner.remove("created_at");
                    }
                    json!({ "event": name, "data": data })
                })
                .collect();
            serde_json::to_string(&normalized).unwrap()
        }

        let expected = run(vec![wire]);
        assert_eq!(run(wire.chunks(1).collect()), expected);
        for split in 0..=wire.len() {
            assert_eq!(
                run(vec![&wire[..split], &wire[split..]]),
                expected,
                "split {split}"
            );
        }

        // 参数增量逐字拼接 = 上游给的完整 JSON;done 事件携带完整参数。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let mut out = conv.push(wire).unwrap();
        out.extend(conv.finish().unwrap());
        let events = sse_events(&out);
        let partial: String = events
            .iter()
            .filter(|(n, _)| n == "response.function_call_arguments.delta")
            .filter_map(|(_, d)| d["delta"].as_str())
            .collect();
        let parsed: Value = serde_json::from_str(&partial).expect("delta 拼接后必须是完整 JSON");
        assert_eq!(parsed["命令"], "echo 你好🌍 && ls");
        let done = events
            .iter()
            .find(|(n, d)| n == "response.output_item.done" && d["item"]["type"] == "function_call")
            .expect("必须有 function_call 的 done 事件");
        assert_eq!(done.1["item"]["call_id"], "call_你好");
        assert_eq!(done.1["item"]["arguments"], partial);
        assert_eq!(
            event_names(&out)
                .iter()
                .filter(|n| **n == "response.output_item.added")
                .count(),
            1,
            "工具项只宣告一次(切分不得重复 added)"
        );
    }

    #[test]
    fn stream_tool_call_deltas_emit_item_events() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let mut out = Vec::new();
        // 首片带 id / name,参数为空
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_1","type":"function",
                 "function":{"name":"run_shell","arguments":""}}]}}]}),
            ))
            .unwrap(),
        );
        // 后续片只带 index 与参数分片
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"{\"cmd\""}}]}}]}),
            ))
            .unwrap(),
        );
        // 末片带 usage(部分端点在收尾 chunk 里给用量)
        out.extend(
            conv.push(&chat_chunk(json!({
                "choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"function":{"arguments":":\"ls\"}"}}]},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10}})))
                .unwrap(),
        );
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());

        let events = sse_events(&out);
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "response.created",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        assert_eq!(events[1].1["item"]["type"], "function_call");
        assert_eq!(events[1].1["item"]["call_id"], "call_1");
        assert_eq!(events[1].1["item"]["name"], "run_shell");
        assert_eq!(events[2].1["item_id"], "call_1");
        assert_eq!(events[2].1["delta"], "{\"cmd\"");
        assert_eq!(events[3].1["delta"], ":\"ls\"}");
        // done 事件携带累积完整的 arguments(客户端据此执行工具)
        assert_eq!(events[5].1["item"]["arguments"], "{\"cmd\":\"ls\"}");
        assert_eq!(events[5].1["item"]["name"], "run_shell");
        assert_eq!(events[6].1["response"]["usage"]["input_tokens"], 3);
        assert_eq!(events[6].1["response"]["usage"]["output_tokens"], 7);
        assert_eq!(events[6].1["response"]["usage"]["total_tokens"], 10);
        assert_eq!(
            events[6].1["response"]["output"][0]["type"],
            "function_call"
        );
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_finish_flushes_tail_with_terminal_once() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        // 最后一条事件有终局证据，但没有结尾空行或 [DONE]。
        let out = conv
            .push(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tail\"},\"finish_reason\":\"stop\"}]}")
            .unwrap();
        assert!(out.is_empty(), "缺结尾空行时不得提前产出");

        let out = conv.finish().unwrap();
        let events = sse_events(&out);
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        assert_eq!(events[3].1["delta"], "tail");
        assert_eq!(
            events[6].1["item"]["content"][0],
            json!({"type":"output_text","text":"tail","annotations":[],"logprobs":[]})
        );
        assert!(!conv.upstream_failed());
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_finish_flushes_tail_delta_but_fails_without_terminal() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let out = conv
            .push(br#"data: {"choices":[{"index":0,"delta":{"content":"tail"}}]}"#)
            .unwrap();
        assert!(out.is_empty(), "缺结尾空行时不得提前产出");

        let out = conv.finish().unwrap();
        let events = sse_events(&out);
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.failed",
            ]
        );
        assert_eq!(events[3].1["delta"], "tail");
        assert_eq!(events[4].1["response"]["status"], "failed");
        assert!(conv.upstream_failed());
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_finish_flushes_terminal_tail_with_crlf_once() {
        for (reason, event, status) in [
            ("stop", "response.completed", "completed"),
            ("length", "response.incomplete", "incomplete"),
            ("content_filter", "response.incomplete", "incomplete"),
        ] {
            let mut conv = ChatSseToResponses::new("kaya/m".into());
            let payload = json!({"choices":[{"index":0,"delta":{"content":"tail"},
                "finish_reason":reason}]});
            let frame = format!("data: {payload}\r\n");
            assert!(conv.push(frame.as_bytes()).unwrap().is_empty());

            let out = conv.finish().unwrap();
            let events = sse_events(&out);
            assert_eq!(events[3].1["delta"], "tail");
            let (terminal, payload) = events.last().unwrap();
            assert_eq!(terminal, event, "{reason}");
            assert_eq!(payload["response"]["status"], status, "{reason}");
            assert!(!conv.upstream_failed());
            assert!(conv.finish().unwrap().is_empty());
        }
    }

    #[test]
    fn stream_finish_rejects_unrecognized_or_unselected_finish_reason() {
        for choice in [
            json!({"finish_reason":"other"}),
            json!({"finish_reason":""}),
            json!({"finish_reason":"stop "}),
            json!({"finish_reason":"function_call"}),
            json!({"finish_reason":null}),
            json!({"finish_reason":42}),
            json!({}),
        ] {
            let mut conv = ChatSseToResponses::new("kaya/m".into());
            let mut out = conv
                .push(&chat_chunk(json!({
                    "choices":[choice,{"index":1,"finish_reason":"stop"}]
                })))
                .unwrap();
            out.extend(conv.finish().unwrap());
            assert_eq!(
                event_names(&out),
                ["response.created", "response.failed"],
                "{choice}"
            );
            assert!(conv.upstream_failed());
        }
    }

    #[test]
    fn stream_finish_does_not_treat_usage_only_as_terminal() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        assert!(conv
            .push(&chat_chunk(json!({
                "choices":[],
                "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
            })))
            .unwrap()
            .is_empty());
        assert_eq!(
            event_names(&conv.finish().unwrap()),
            ["response.created", "response.failed"]
        );
        assert!(conv.upstream_failed());
        assert_eq!(conv.parsed_usage().unwrap().total_tokens, Some(5));
    }

    #[test]
    fn stream_finish_reason_allows_trailing_usage() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        assert!(conv
            .push(&chat_chunk(json!({"choices":[{"finish_reason":"stop"}]})))
            .unwrap()
            .is_empty());
        assert!(conv
            .push(&chat_chunk(json!({
                "choices":[],
                "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
            })))
            .unwrap()
            .is_empty());
        let out = conv.finish().unwrap();
        assert_eq!(
            event_names(&out),
            ["response.created", "response.completed"]
        );
        assert_eq!(
            sse_events(&out)[1].1["response"]["usage"],
            json!({"input_tokens":3,"output_tokens":2,"total_tokens":5})
        );
        assert_eq!(conv.parsed_usage().unwrap().total_tokens, Some(5));
        assert!(!conv.upstream_failed());
    }

    #[test]
    fn stream_finish_does_not_finalize_partial_tool_arguments_without_terminal() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let mut out = conv
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"test_tool","arguments":"{\"a\":"}}
            ]}}]})))
            .unwrap();
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.function_call_arguments.delta",
            ]
        );
        assert_eq!(sse_events(&out)[2].1["delta"], "{\"a\":");
        out.extend(conv.finish().unwrap());
        assert_failed_without_tool_items_from_bytes(&out);
        assert!(conv.upstream_failed());
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_finish_reason_does_not_mask_explicit_error_in_tail() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        assert!(conv
            .push(&chat_chunk(json!({"choices":[{"finish_reason":"stop"}]})))
            .unwrap()
            .is_empty());
        assert!(conv
            .push(br#"data: {"error":{"message":"synthetic details"}}"#)
            .unwrap()
            .is_empty());
        let out = conv.finish().unwrap();
        assert_eq!(event_names(&out), ["response.created", "response.failed"]);
        assert!(!String::from_utf8(out)
            .unwrap()
            .contains("synthetic details"));
        assert!(conv.upstream_failed());
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_error_event_emits_failed_without_details() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let out = conv
            .push(&chat_chunk(
                json!({"error":{"type":"server_error","message":"boom secret"}}),
            ))
            .unwrap();
        let events = sse_events(&out);
        assert_eq!(event_names(&out), ["response.created", "response.failed"]);
        assert_eq!(events[1].1["type"], "response.failed");
        // 上游错误细节不透传
        assert!(!String::from_utf8(out).unwrap().contains("boom secret"));
        // 已终态:finish 不补 completed
        assert!(conv.finish().unwrap().is_empty());
        // 终态后的 push 直接丢弃
        assert!(conv.push(b"data: [DONE]\n\n").unwrap().is_empty());
    }

    #[test]
    fn push_error_poisons_converter_and_finish_never_completes() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        // 先正常转出一段文本(切片的 out 会转发给客户端)
        let out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"content":"partial"}}]}),
            ))
            .unwrap();
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta"
            ]
        );

        // 下一事件坏掉:push 返回 Err,该次 out 丢弃,但状态里已留下 "partial"
        let err = conv.push(b"data: {not json}\n\n").unwrap_err();
        assert!(matches!(err, AdapterError::Upstream(_)));

        // 收口绝不产生 completed / 也绝不把未送达客户端的 item 当 done 补发:
        // 只见一帧 response.failed
        let out = conv.finish().unwrap();
        assert_eq!(event_names(&out), ["response.failed"]);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("response.completed"), "{text}");
        assert!(!text.contains("partial"), "{text}");

        // 幂等:再一次 finish / push 都为空
        assert!(conv.finish().unwrap().is_empty());
        assert!(conv.push(b"data: [DONE]\n\n").unwrap().is_empty());
    }

    #[test]
    fn finish_with_malformed_remainder_never_completes() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        // 残片:完整 data 行但 JSON 被截断
        assert!(conv
            .push(b"data: {\"choices\":[{\"index\":0")
            .unwrap()
            .is_empty());

        assert!(matches!(conv.finish(), Err(AdapterError::Upstream(_))));
        // 首帧建立响应身份，再发失败终局
        let out = conv.finish().unwrap();
        assert_eq!(event_names(&out), ["response.created", "response.failed"]);
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn stream_ignores_comments_and_empty_lines() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        assert!(conv.push(b": keep-alive\n\n").unwrap().is_empty());
        assert!(conv.push(b"\n\n").unwrap().is_empty());
        assert!(conv
            .push(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")
            .unwrap()
            .is_empty());
    }

    // ── 2026-10-21 用量统计:parsed_usage getter ─────────────────────────

    /// 上游 Chat 的 usage 按 **Chat 口径** 归一(prompt/completion/total);
    /// total 缺失且两侧齐全时补和;上游没给 usage → None(不造数)。
    #[test]
    fn parsed_usage_uses_chat_field_names() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        assert!(conv.parsed_usage().is_none(), "还没收到 usage");
        conv.push(&chat_chunk(json!({
            "choices": [{"index": 0, "delta": {"content": "hi"}}]
        })))
        .unwrap();
        assert!(
            conv.parsed_usage().is_none(),
            "无 usage 的 chunk 不产出用量"
        );
        conv.push(&chat_chunk(json!({
            "choices": [],
            "usage": {"prompt_tokens": 6, "completion_tokens": 2, "total_tokens": 8}
        })))
        .unwrap();
        let u = conv.parsed_usage().expect("usage chunk 应产出用量");
        assert_eq!(u.prompt_tokens, Some(6));
        assert_eq!(u.completion_tokens, Some(2));
        assert_eq!(u.total_tokens, Some(8));
    }

    // ── 2026-11-21 Task 3:Codex 首轮真实形状的请求级 apply_patch 桥接 ────

    /// 隔离 Codex 0.169.0 实采的首轮请求形状:`stream:true` +
    /// `tool_choice:"auto"`、普通 function + custom `apply_patch`(grammar)
    /// + `tool_search`(client execution)+ `web_search`,不带 previous ID。
    fn codex_first_turn_body() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "model": "gpt-fixture",
            "stream": true,
            "tool_choice": "auto",
            "input": [{"role": "user", "content": "work on the fixture"}],
            "tools": [
                {"type": "function", "name": "noop", "parameters": {"type": "object"}},
                {"type": "custom", "name": "apply_patch",
                 "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}},
                {"type": "tool_search", "execution": "client"},
                {"type": "web_search"}
            ]
        }))
        .unwrap()
    }

    /// 首轮形状:custom apply_patch 被精确包成 Chat function(严格
    /// `{input: string}` schema),两个可选搜索声明被省略,`format` 不上游,
    /// 桥接标记置位;普通 function 原样保留。
    #[test]
    fn codex_first_turn_wraps_apply_patch_and_drops_optional_search_tools() {
        let (chat_bytes, bridge) =
            codex_responses_request_to_chat(&codex_first_turn_body()).unwrap();
        assert!(bridge, "唯一 custom apply_patch 声明应激活请求级桥接");
        let chat = json_of(&chat_bytes);
        let tools = chat["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            2,
            "tool_search / web_search 不得出现在上游 tools"
        );
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "noop");
        assert_eq!(tools[1]["type"], "function");
        assert_eq!(tools[1]["function"]["name"], "apply_patch");
        assert_eq!(
            tools[1]["function"]["parameters"],
            json!({
                "type": "object",
                "properties": {"input": {"type": "string"}},
                "required": ["input"],
                "additionalProperties": false
            })
        );
        let desc = tools[1]["function"]["description"].as_str().unwrap_or("");
        assert!(
            desc.contains("input") && desc.contains("patch"),
            "描述必须说明 input 是完整原始 patch 文本: {desc}"
        );
        assert!(
            !chat_bytes.windows(7).any(|w| w == b"\"format\"".as_slice()),
            "custom 的 format 不得进上游 Chat 请求"
        );
        assert!(!chat_bytes
            .windows(11)
            .any(|w| w == b"tool_search".as_slice()));
        assert!(!chat_bytes
            .windows(10)
            .any(|w| w == b"web_search".as_slice()));
        assert_eq!(chat["tool_choice"], "auto");
        assert_eq!(chat["stream"], true);
    }

    /// 桥接只在「恰好一个 custom apply_patch 且无普通同名 function」时激活。
    #[test]
    fn codex_bridge_requires_unique_custom_apply_patch_declaration() {
        // 普通 function 与 custom 同名 → 形状冲突,拒绝。
        let mut body: Value = serde_json::from_slice(&codex_first_turn_body()).unwrap();
        body["tools"].as_array_mut().unwrap().insert(
            1,
            json!({"type": "function", "name": "apply_patch", "parameters": {"type": "object"}}),
        );
        let raw = serde_json::to_vec(&body).unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&raw),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 两个 custom apply_patch → 拒绝。
        let mut body: Value = serde_json::from_slice(&codex_first_turn_body()).unwrap();
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "custom", "name": "apply_patch"}));
        let raw = serde_json::to_vec(&body).unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&raw),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 普通 function 名为 apply_patch(custom 缺席)→ 不桥接,原样转换。
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi",
            "tools": [{"type": "function", "name": "apply_patch",
                       "parameters": {"type": "object"}}]
        }))
        .unwrap();
        let (chat_bytes, bridge) = codex_responses_request_to_chat(&body).unwrap();
        assert!(!bridge, "普通 function 不激活桥接");
        let chat = json_of(&chat_bytes);
        assert_eq!(chat["tools"][0]["function"]["name"], "apply_patch");
        assert_eq!(
            chat["tools"][0]["function"]["parameters"],
            json!({"type": "object"})
        );
    }

    /// tool_choice:`custom apply_patch` 仅在声明有效时改写为对应 Chat
    /// function;未知类型 / 明确索取不可用搜索一律拒绝,不吞。
    #[test]
    fn codex_tool_choice_custom_apply_patch_rewrites_and_others_reject() {
        let mut body: Value = serde_json::from_slice(&codex_first_turn_body()).unwrap();
        body["tool_choice"] = json!({"type": "custom", "name": "apply_patch"});
        let raw = serde_json::to_vec(&body).unwrap();
        let (chat_bytes, bridge) = codex_responses_request_to_chat(&raw).unwrap();
        assert!(bridge);
        assert_eq!(
            json_of(&chat_bytes)["tool_choice"],
            json!({"type": "function", "function": {"name": "apply_patch"}})
        );
        // 声明缺失时要求 custom apply_patch → 拒绝。
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi", "tool_choice": {"type": "custom", "name": "apply_patch"}
        }))
        .unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&body),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 其他 custom 名 → 拒绝。
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi", "tool_choice": {"type": "custom", "name": "other"}
        }))
        .unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&body),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 明确索取 web_search → 拒绝。
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi", "tool_choice": {"type": "web_search"}
        }))
        .unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&body),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 混杂形态:`type` 是搜索类却带 `function` 键 —— `contains_key`
        // 不得绕过 type 校验,零上游拒绝。
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi",
            "tool_choice": {"type": "tool_search", "function": {"name": "noop"}}
        }))
        .unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&body),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// v3.3.5 回归:真实 Codex 请求还带 `{type:"namespace",name:"multi_agent_v1"}`
    /// 声明。适配路径不提供多 Agent 能力:tool_choice 缺省 / auto / none 时整组
    /// 视为可选能力省略(不拍平内嵌 tools,不声明支持多 Agent);普通 function
    /// 与 custom apply_patch 桥接保持不变。
    #[test]
    fn codex_multi_agent_v1_namespace_dropped_under_defaultable_choice() {
        for choice in [json!("auto"), json!("none"), Value::Null] {
            let tools = vec![
                json!({"type": "function", "name": "noop", "parameters": {"type": "object"}}),
                json!({"type": "custom", "name": "apply_patch",
                       "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}}),
                json!({"type": "namespace", "name": "multi_agent_v1",
                       "tools": [{"type": "function", "name": "agent",
                                  "parameters": {"type": "object"}}]}),
                json!({"type": "web_search"}),
            ];
            let mut body = json!({
                "model": "gpt-fixture",
                "stream": true,
                "input": [{"role": "user", "content": "work on the fixture"}],
                "tools": Value::Array(tools),
            });
            if !choice.is_null() {
                body["tool_choice"] = choice.clone();
            }
            let raw = serde_json::to_vec(&body).unwrap();
            let (chat_bytes, bridge) = codex_responses_request_to_chat(&raw)
                .unwrap_or_else(|e| panic!("tool_choice={choice}: multi_agent_v1 应可省略: {e}"));
            assert!(bridge, "custom apply_patch 桥接不受 namespace 省略影响");
            let chat = json_of(&chat_bytes);
            let tools = chat["tools"].as_array().unwrap();
            assert_eq!(
                tools.len(),
                2,
                "namespace 与 web_search 都不得出现在上游 tools: {chat}"
            );
            assert_eq!(tools[0]["type"], "function");
            assert_eq!(tools[0]["function"]["name"], "noop");
            assert_eq!(tools[1]["type"], "function");
            assert_eq!(tools[1]["function"]["name"], "apply_patch");
            assert_eq!(
                tools[1]["function"]["parameters"],
                json!({
                    "type": "object",
                    "properties": {"input": {"type": "string"}},
                    "required": ["input"],
                    "additionalProperties": false
                })
            );
            assert!(
                !chat_bytes
                    .windows("multi_agent_v1".len())
                    .any(|w| w == b"multi_agent_v1"),
                "namespace 名称不得进上游请求"
            );
            assert!(
                !chat_bytes
                    .windows("\"agent\"".len())
                    .any(|w| w == b"\"agent\""),
                "namespace 内嵌工具不得被拍平进上游"
            );
            assert!(
                !chat_bytes
                    .windows("web_search".len())
                    .any(|w| w == b"web_search"),
                "web_search 仍按既有语义省略"
            );
            if choice.is_null() {
                assert!(
                    chat.get("tool_choice").is_none(),
                    "缺省不得补写 tool_choice"
                );
            } else {
                assert_eq!(chat["tool_choice"], choice);
            }
        }
    }

    /// 明确索取 / 要求被省略的 multi_agent_v1 仍 fail-closed;良构的未知
    /// namespace 名现在是支持的(2026-11-25 Task 2 起不再整组拒绝),只有缺
    /// `tools` 等异常结构继续拒绝。
    #[test]
    fn codex_multi_agent_v1_choice_rejects_but_unknown_namespace_names_flatten() {
        let with_namespace = |tool_choice: Value| {
            serde_json::to_vec(&json!({
                "model": "m",
                "input": "hi",
                "tool_choice": tool_choice,
                "tools": [
                    {"type": "function", "name": "noop", "parameters": {"type": "object"}},
                    {"type": "namespace", "name": "multi_agent_v1",
                     "tools": [{"type": "function", "name": "agent",
                                "parameters": {"type": "object"}}]}
                ]
            }))
            .unwrap()
        };
        // 明确选择 namespace(即使已声明)→ 拒绝。
        assert!(matches!(
            codex_responses_request_to_chat(&with_namespace(json!({
                "type": "namespace", "name": "multi_agent_v1"
            }))),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 具名选择 multi_agent_v1 的内嵌工具 → 仍拒绝(整组已省略)。
        assert!(matches!(
            codex_responses_request_to_chat(&with_namespace(json!({
                "type": "function", "name": "agent", "namespace": "multi_agent_v1"
            }))),
            Err(AdapterError::InvalidRequest(_))
        ));
        // required 但已省略 namespace → 可选工具集合缩小,拒绝。
        assert!(matches!(
            codex_responses_request_to_chat(&with_namespace(json!("required"))),
            Err(AdapterError::InvalidRequest(_))
        ));
        // 良构未知 namespace 名 → 展平为固定别名,不再 502。
        let raw = serde_json::to_vec(&json!({
            "model": "m",
            "input": "hi",
            "tool_choice": "auto",
            "tools": [{"type": "namespace", "name": "custom_agents",
                       "tools": [{"type": "function", "name": "read",
                                  "parameters": {"type": "object"}}]}]
        }))
        .unwrap();
        let (chat_bytes, _) = codex_responses_request_to_chat(&raw)
            .expect("良构未知 namespace 必须可转换,而不是 502");
        assert_eq!(
            json_of(&chat_bytes)["tools"][0]["function"]["name"],
            "read_kns_990641de1e38d8d491f62a0e712e1ffe"
        );
        // 缺 tools 的未知 namespace 组仍拒绝。
        let raw = serde_json::to_vec(&json!({
            "model": "m",
            "input": "hi",
            "tool_choice": "auto",
            "tools": [{"type": "namespace", "name": "custom_agents"}]
        }))
        .unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&raw),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// required 与省略搜索声明的冲突:required 但工具只剩搜索声明可
    /// 「要求」→ 不可转换,拒绝;无搜索声明的 required 照常直通。
    #[test]
    fn codex_required_with_only_search_declarations_rejects() {
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi", "tool_choice": "required",
            "tools": [{"type": "web_search"}, {"type": "tool_search", "execution": "client"}]
        }))
        .unwrap();
        assert!(matches!(
            codex_responses_request_to_chat(&body),
            Err(AdapterError::InvalidRequest(_))
        ));
        let body = serde_json::to_vec(&json!({
            "model": "m", "input": "hi", "tool_choice": "required",
            "tools": [{"type": "function", "name": "noop", "parameters": {"type": "object"}}]
        }))
        .unwrap();
        let (chat_bytes, _) = codex_responses_request_to_chat(&body).unwrap();
        assert_eq!(json_of(&chat_bytes)["tool_choice"], "required");
    }

    /// Codex 历史:`custom_tool_call` 名称必须精确是 apply_patch,原始
    /// input 字符串包进同一个 JSON `{input}` 并与普通 function call 共用
    /// 同轮 tool_calls 分组;匹配的 `custom_tool_call_output` 变 Chat
    /// `role:tool`。仅历史存在**不**激活回程桥接。
    #[test]
    fn codex_history_wraps_custom_tool_call_and_output() {
        let body = serde_json::to_vec(&json!({
            "model": "m",
            "input": [
                {"role": "user", "content": "work on the fixture"},
                {"type": "custom_tool_call", "call_id": "call_c1", "name": "apply_patch",
                 "input": "*** Begin Patch\n*** End Patch"},
                {"type": "custom_tool_call_output", "call_id": "call_c1",
                 "output": "patch applied"}
            ],
            "tools": [{"type": "function", "name": "noop", "parameters": {"type": "object"}}]
        }))
        .unwrap();
        let (chat_bytes, bridge) = codex_responses_request_to_chat(&body).unwrap();
        assert!(!bridge, "历史项不得激活回程桥接(只认本次 tools 声明)");
        let chat = json_of(&chat_bytes);
        let messages = chat["messages"].as_array().unwrap();
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_c1");
        assert_eq!(messages[1]["tool_calls"][0]["type"], "function");
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["name"],
            "apply_patch"
        );
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["arguments"],
            "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
        );
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_c1");
        assert_eq!(messages[2]["content"], "patch applied");
    }

    /// 历史纪律:非 apply_patch 的 custom_tool_call、无匹配 call_id 的
    /// custom_tool_call_output、缺 call_id / 非字符串 input → 一律拒绝,
    /// 不得丢串、补 ID 或错配其它调用。
    #[test]
    fn codex_history_rejects_unknown_custom_calls_and_orphan_outputs() {
        for input in [
            json!([{"type": "custom_tool_call", "call_id": "c1", "name": "browser", "input": "{}"}]),
            json!([{"type": "custom_tool_call_output", "call_id": "c9", "output": "ok"}]),
            json!([{"type": "custom_tool_call", "name": "apply_patch", "input": "x"}]),
            json!([{"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch", "input": 7}]),
        ] {
            let body = serde_json::to_vec(&json!({"model": "m", "input": input})).unwrap();
            assert!(
                matches!(
                    codex_responses_request_to_chat(&body),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "input={input}"
            );
        }
    }

    // ── 2026-11-25 Task 1:namespace function 声明拍平与固定别名 ──────────

    /// 非默认 namespace 的 function 声明被拍平成 `<净化名>_kns_<32 hex>`
    /// 固定别名,不再整组拒绝;搜索声明仍按既有语义省略。
    #[test]
    fn codex_namespace_function_declarations_flatten_with_fixed_aliases() {
        let namespace_js = json!({
            "type": "namespace", "name": "mcp__cua_repl",
            "description": "fixture namespace",
            "tools": [{"type":"function", "name":"js", "description":"run fixture",
                       "strict":false, "parameters":{"type":"object"}}]
        });
        let body = json!({
            "model": "gpt-fixture",
            "stream": true,
            "tool_choice": "auto",
            "input": [{"role": "user", "content": "work on the fixture"}],
            "tools": [
                {"type": "function", "name": "noop", "parameters": {"type": "object"}},
                {"type": "custom", "name": "apply_patch"},
                {"type": "tool_search", "execution": "client"},
                {"type": "web_search"},
                namespace_js,
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let (chat_bytes, bridge) = codex_responses_request_to_chat(&raw)
            .expect("合法 namespace function 必须展平，而不是 502");
        assert!(bridge);
        let chat = json_of(&chat_bytes);
        let tools = chat["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            3,
            "noop + apply_patch + js；搜索声明仍省略: {chat}"
        );
        assert_eq!(
            tools[2]["function"]["name"],
            "js_kns_d9c1e506970f45602cc4e3c923cf86d2"
        );
        assert_eq!(tools[2]["function"]["description"], "run fixture");
        assert_eq!(tools[2]["function"]["strict"], false);
        assert_eq!(tools[2]["function"]["parameters"], json!({"type":"object"}));
        assert!(tools.iter().all(|tool| tool["type"] == "function"));

        // 两个 namespace 的同名内嵌工具各自独立映射,不串。
        let body = json!({
            "model": "m", "input": "hi", "tool_choice": "auto",
            "tools": [
                {"type": "namespace", "name": "mcp__alpha", "tools": [
                    {"type":"function", "name":"read", "description":"alpha read",
                     "parameters":{"type":"object"}}]},
                {"type": "namespace", "name": "mcp__beta", "tools": [
                    {"type":"function", "name":"read", "description":"beta read",
                     "parameters":{"type":"object"}}]}
            ]
        });
        let (chat_bytes, _) =
            codex_responses_request_to_chat(&serde_json::to_vec(&body).unwrap()).unwrap();
        let chat = json_of(&chat_bytes);
        assert_eq!(
            chat["tools"][0]["function"]["name"],
            "read_kns_11f8202d3cd2aff9f14637772aafcce6"
        );
        assert_eq!(chat["tools"][0]["function"]["description"], "alpha read");
        assert_eq!(
            chat["tools"][1]["function"]["name"],
            "read_kns_a2e92f6a145a66d61ee6139ba0715a89"
        );
        assert_eq!(chat["tools"][1]["function"]["description"], "beta read");

        // 超长 / Unicode 混合名称:别名仍是 ASCII、非空、不超过 64 字节。
        let long_name = format!("{}{}", "long_name_".repeat(21), "工具名");
        assert!(long_name.chars().count() > 200, "名称必须是超长混合样本");
        let body = json!({
            "model": "m", "input": "hi", "tool_choice": "auto",
            "tools": [{"type": "namespace", "name": "mcp__cua_repl", "tools": [
                {"type":"function", "name": long_name, "parameters":{"type":"object"}}]}]
        });
        let (chat_bytes, _) =
            codex_responses_request_to_chat(&serde_json::to_vec(&body).unwrap()).unwrap();
        let chat = json_of(&chat_bytes);
        let alias = chat["tools"][0]["function"]["name"].as_str().unwrap();
        assert!(!alias.is_empty());
        assert!(alias.is_ascii(), "别名必须是 ASCII: {alias}");
        // 恰好 64 字节 + 精确锁定的 27 字符可读前缀,防止前缀预算被无声改动。
        let sanitized: String = long_name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let prefix: String = sanitized.chars().take(27).collect();
        assert_eq!(alias.len(), 64, "别名必须恰好 64 字节: {alias}");
        assert_eq!(
            &alias[..27],
            prefix,
            "别名必须精确锁定 27 字符可读前缀: {alias}"
        );
        assert!(alias[27..].starts_with("_kns_"), "别名中缀固定: {alias}");
    }

    /// 别名冲突闸:默认 function 名与固定别名相撞、重复声明同一身份、
    /// 空工具名、非对象内嵌工具、非数组工具组、嵌套 custom 与未知内嵌
    /// 类型一律拒绝,不吞。
    #[test]
    fn codex_namespace_alias_conflicts_are_fail_closed() {
        const FIXED_ALIAS: &str = "js_kns_d9c1e506970f45602cc4e3c923cf86d2";
        let namespace_js = || {
            json!({
                "type": "namespace", "name": "mcp__cua_repl",
                "description": "fixture namespace",
                "tools": [{"type":"function", "name":"js", "description":"run fixture",
                           "strict":false, "parameters":{"type":"object"}}]
            })
        };
        let convert = |tools: Value| {
            let body = json!({
                "model": "m", "input": "hi", "tool_choice": "auto", "tools": tools
            });
            codex_responses_request_to_chat(&serde_json::to_vec(&body).unwrap())
        };

        // 正样本先成功,后续拒绝才有意义。
        let (chat_bytes, _) = convert(json!([
            {"type": "function", "name": "noop", "parameters": {"type": "object"}},
            namespace_js(),
        ]))
        .expect("合法 namespaced 请求必须先成功");
        assert_eq!(
            json_of(&chat_bytes)["tools"][1]["function"]["name"],
            FIXED_ALIAS
        );

        // 默认 function 名恰好等于固定别名 → 拒绝(声明先后两个方向都查)。
        for tools in [
            vec![
                json!({"type":"function", "name": FIXED_ALIAS, "parameters":{"type":"object"}}),
                namespace_js(),
            ],
            vec![
                namespace_js(),
                json!({"type":"function", "name": FIXED_ALIAS, "parameters":{"type":"object"}}),
            ],
        ] {
            assert!(
                matches!(
                    convert(Value::Array(tools)),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "默认名与固定别名冲突必须 fail-closed"
            );
        }

        // 同一 namespace + name 重复声明 → 拒绝。
        assert!(matches!(
            convert(json!([namespace_js(), namespace_js()])),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 空工具名 → 拒绝。
        assert!(matches!(
            convert(
                json!([{"type":"namespace", "name":"mcp__cua_repl", "tools": [
                {"type":"function", "name":"", "parameters":{"type":"object"}}]}])
            ),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 空组名是默认 namespace(2026-11-25 Task 2 口径),不再当空身份:
        // 成员保留原名,不生成 _kns_ 别名。
        let (chat_bytes, _) = convert(json!([{"type":"namespace", "name":"", "tools": [
            {"type":"function", "name":"js", "parameters":{"type":"object"}}]}]))
        .expect("空组名是默认 namespace,成员保留原名");
        assert_eq!(json_of(&chat_bytes)["tools"][0]["function"]["name"], "js");

        // 非对象内嵌工具 / 非数组工具组 / 嵌套 custom / 未知内嵌类型 /
        // 缺 tools 的 namespace 组 → 拒绝。
        for tools in [
            json!([{"type":"namespace", "name":"mcp__cua_repl", "tools": [7]}]),
            json!([{"type":"namespace", "name":"mcp__cua_repl", "tools": {"type":"function"}}]),
            json!([{"type":"namespace", "name":"mcp__cua_repl", "tools": [
                {"type":"custom", "name":"apply_patch"}]}]),
            json!([{"type":"namespace", "name":"mcp__cua_repl", "tools": [
                {"type":"web_search"}]}]),
            json!([{"type":"namespace", "name":"mcp__cua_repl"}]),
        ] {
            assert!(
                matches!(convert(tools.clone()), Err(AdapterError::InvalidRequest(_))),
                "必须拒绝: {tools}"
            );
        }
    }

    // ── 2026-11-25 Task 2:namespaced 历史与显式 tool_choice ──────────────

    const NAMESPACED_JS_ALIAS: &str = "js_kns_d9c1e506970f45602cc4e3c923cf86d2";

    fn cua_namespace_tool() -> Value {
        json!({
            "type": "namespace", "name": "mcp__cua_repl",
            "tools": [{"type": "function", "name": "js", "parameters": {"type": "object"}}]
        })
    }

    fn codex_convert_json(body: &Value) -> Result<(Vec<u8>, bool), AdapterError> {
        codex_responses_request_to_chat(&serde_json::to_vec(body).unwrap())
    }

    /// 声明的 namespaced 工具、历史 `function_call` / 输出与显式平铺
    /// `tool_choice` 共用同一固定别名;call_id、arguments、结果与 assistant
    /// 分组原样保留,上游 wire 不出现 `namespace`。
    #[test]
    fn codex_namespaced_history_and_named_choice_use_declaration_alias() {
        let body = json!({
            "model":"m", "stream":true,
            "tool_choice":{"type":"function", "name":"js", "namespace":"mcp__cua_repl"},
            "input":[
                {"role":"user", "content":"continue"},
                {"type":"function_call", "call_id":"c1", "namespace":"mcp__cua_repl",
                 "name":"js", "arguments":"{\"text\":\"fixture\"}"},
                {"type":"function_call_output", "call_id":"c1",
                 "namespace":"mcp__cua_repl", "output":"fixture result"}
            ],
            "tools":[{"type":"namespace", "name":"mcp__cua_repl", "tools":[
                {"type":"function", "name":"js", "parameters":{"type":"object"}}
            ]}]
        });
        let (bytes, _) = codex_responses_request_to_chat(&serde_json::to_vec(&body).unwrap())
            .expect("namespaced 历史与选择必须可转换");
        let chat = json_of(&bytes);
        assert_eq!(
            chat["tool_choice"],
            json!({
                "type":"function",
                "function":{"name":"js_kns_d9c1e506970f45602cc4e3c923cf86d2"}
            })
        );
        let messages = chat["messages"].as_array().unwrap();
        assert_eq!(messages[1]["tool_calls"][0]["id"], "c1");
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["name"],
            "js_kns_d9c1e506970f45602cc4e3c923cf86d2"
        );
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["arguments"],
            "{\"text\":\"fixture\"}"
        );
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "c1");
        assert_eq!(messages[2]["content"], "fixture result");
        assert!(!bytes.windows(9).any(|w| w == b"namespace"));

        // 结构化上下文与旧 tuple 入口同源:body / bridge 一致,且本轮
        // namespaced 目标确实进入声明集合(而非仅历史引用)。
        let raw = serde_json::to_vec(&body).unwrap();
        let context =
            codex_responses_request_to_chat_context(&raw, ChatAdapterOptions::default()).unwrap();
        assert_eq!(context.body, bytes);
        assert!(!context.apply_patch_bridge);
        assert_eq!(
            CodexToolMap::chat_name("mcp__cua_repl", "js"),
            NAMESPACED_JS_ALIAS
        );
        assert!(context
            .tool_map
            .declared_identity_for(NAMESPACED_JS_ALIAS)
            .is_some());
        let (legacy_body, legacy_bridge) =
            codex_responses_request_to_chat_with_options(&raw, ChatAdapterOptions::default())
                .unwrap();
        assert_eq!(legacy_body, context.body);
        assert_eq!(legacy_bridge, context.apply_patch_bridge);
    }

    #[test]
    fn codex_namespace_default_member_and_choice_name_shapes() {
        for member_namespace in [json!("functions"), json!(""), Value::Null] {
            let body = json!({
                "model":"m", "input":"hi",
                "tools":[{"type":"namespace","name":"mcp__cua_repl","tools":[{
                    "type":"function","name":"js","namespace":member_namespace,
                    "parameters":{"type":"object"}
                }]}]
            });
            let (bytes, _) = codex_convert_json(&body)
                .unwrap_or_else(|e| panic!("非默认组接受默认成员 namespace: {e}"));
            assert_eq!(
                json_of(&bytes)["tools"][0]["function"]["name"],
                NAMESPACED_JS_ALIAS
            );
        }
        let body = json!({
            "model":"m", "input":"hi",
            "tools":[{"type":"namespace","name":"mcp__cua_repl","tools":[{
                "type":"function","name":"js","parameters":{"type":"object"}
            }]}]
        });
        let (bytes, _) = codex_convert_json(&body).unwrap();
        assert_eq!(
            json_of(&bytes)["tools"][0]["function"]["name"],
            NAMESPACED_JS_ALIAS
        );

        for choice in [
            json!({"type":"function","function":{}}),
            json!({"type":"function","function":{"name":7}}),
        ] {
            let body = json!({"model":"m","input":"hi","tool_choice":choice,"tools":[]});
            assert!(matches!(
                codex_convert_json(&body),
                Err(AdapterError::InvalidRequest(_))
            ));
        }

        let body = json!({
            "model":"m", "input":"hi",
            "tool_choice":{"type":"function","name":"js","function":{"name":"js"}},
            "tools":[{"type":"function","name":"js","parameters":{"type":"object"}}]
        });
        let (bytes, _) = codex_convert_json(&body).unwrap();
        assert_eq!(
            json_of(&bytes)["tool_choice"],
            json!({"type":"function","function":{"name":"js"}})
        );
    }

    /// 每个异常形态都先有合法正样本,再只改一个字段:内外 namespace 冲突、
    /// 输出配对不符、call_id 复用、整组 namespace 选择、未声明目标、
    /// multi_agent_v1 与嵌套 custom 一律 fail-closed。
    #[test]
    fn codex_namespaced_history_choice_and_pairing_reject_ambiguity() {
        let tools = || {
            json!([
                cua_namespace_tool(),
                {"type":"namespace","name":"mcp__fixture_tools","tools":[
                    {"type":"function","name":"js","parameters":{"type":"object"}}]}
            ])
        };
        let history = || {
            json!([
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"},
                {"type":"function_call_output","call_id":"c1","namespace":"mcp__cua_repl","output":"ok"}
            ])
        };
        let body = |choice: Value| {
            json!({
                "model":"m", "tool_choice":choice, "input":history(), "tools":tools()
            })
        };

        // 正样本:平铺与嵌套形态都使用声明别名。
        for choice in [
            json!({"type":"function","name":"js","namespace":"mcp__cua_repl"}),
            json!({"type":"function","function":{"name":"js","namespace":"mcp__cua_repl"}}),
        ] {
            let (bytes, _) = codex_convert_json(&body(choice.clone()))
                .unwrap_or_else(|e| panic!("正样本必须成功: {choice}: {e}"));
            assert_eq!(
                json_of(&bytes)["tool_choice"],
                json!({"type":"function","function":{"name":NAMESPACED_JS_ALIAS}})
            );
        }

        // 外层 / 内层 namespace 同时存在但不一致 → 拒绝。
        for choice in [
            json!({"type":"function","name":"js","namespace":"mcp__cua_repl",
                   "function":{"name":"js","namespace":"mcp__fixture_tools"}}),
            json!({"type":"function","namespace":"mcp__cua_repl",
                   "function":{"name":"js","namespace":"mcp__fixture_tools"}}),
            json!({"type":"function","namespace":"functions",
                   "function":{"name":"js","namespace":"mcp__cua_repl"}}),
        ] {
            assert!(
                matches!(
                    codex_convert_json(&body(choice.clone())),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "namespace 冲突必须拒绝: {choice}"
            );
        }

        // 输出 namespace 与同 call_id 的调用不符 → 拒绝。
        let mismatched = json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"},
                {"type":"function_call_output","call_id":"c1",
                 "namespace":"mcp__fixture_tools","output":"ok"}
            ],
            "tools": tools()
        });
        assert!(matches!(
            codex_convert_json(&mismatched),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 输出出现在对应调用之前 → 不构成「此前同 call_id 调用」,拒绝。
        let out_of_order = json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call_output","call_id":"c1",
                 "namespace":"mcp__cua_repl","output":"ok"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"}
            ],
            "tools": tools()
        });
        assert!(matches!(
            codex_convert_json(&out_of_order),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 同一 call_id 被两个不同 namespaced 身份复用 → 拒绝;不同 call_id 正常。
        let reused = json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__fixture_tools",
                 "name":"js","arguments":"{}"}
            ],
            "tools": tools()
        });
        assert!(matches!(
            codex_convert_json(&reused),
            Err(AdapterError::InvalidRequest(_))
        ));
        let distinct = json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"},
                {"type":"function_call","call_id":"c2","namespace":"mcp__fixture_tools",
                 "name":"js","arguments":"{}"}
            ],
            "tools": tools()
        });
        assert!(
            codex_convert_json(&distinct).is_ok(),
            "不同 call_id 的 namespaced 调用必须可共存"
        );

        // 整组 namespace 选择 → 拒绝(即使已声明)。
        assert!(matches!(
            codex_convert_json(&body(json!({"type":"namespace","name":"mcp__cua_repl"}))),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 显式选择未在本轮 tools 声明的 namespaced 目标 → 拒绝。
        let only_cua = json!([cua_namespace_tool()]);
        for choice in [
            json!({"type":"function","name":"js","namespace":"mcp__fixture_tools"}),
            json!({"type":"function","name":"other","namespace":"mcp__cua_repl"}),
        ] {
            let undeclared = json!({
                "model":"m", "input":"hi", "tool_choice":choice, "tools":only_cua
            });
            assert!(
                matches!(
                    codex_convert_json(&undeclared),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "未声明的 namespaced 选择必须拒绝: {choice}"
            );
        }

        // multi_agent_v1 历史与显式选择仍拒绝。
        let multi_agent_history = json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"multi_agent_v1",
                 "name":"agent","arguments":"{}"}
            ]
        });
        assert!(matches!(
            codex_convert_json(&multi_agent_history),
            Err(AdapterError::InvalidRequest(_))
        ));
        assert!(matches!(
            codex_convert_json(&body(
                json!({"type":"function","name":"agent","namespace":"multi_agent_v1"})
            )),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 嵌套 custom 工具仍拒绝。
        let nested_custom = json!({
            "model":"m", "input":"hi", "tool_choice":"auto",
            "tools":[{"type":"namespace","name":"mcp__cua_repl","tools":[
                {"type":"custom","name":"apply_patch"}]}]
        });
        assert!(matches!(
            codex_convert_json(&nested_custom),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// 只含合法 namespaced function 时 `required` 原样保留;一旦省略
    /// multi_agent_v1 / 搜索声明仍按旧规则拒绝。历史中出现但本轮未声明的
    /// namespaced 调用仍按同一固定别名前向转换。
    #[test]
    fn codex_flattened_namespace_allows_required_but_existing_drops_still_reject() {
        let namespaced = json!([cua_namespace_tool()]);
        let body = |tools: Value| json!({"model":"m", "input":"hi", "tool_choice":"required", "tools":tools});
        let (bytes, _) = codex_convert_json(&body(namespaced.clone()))
            .expect("只含合法 namespaced function 时 required 必须可转换");
        assert_eq!(json_of(&bytes)["tool_choice"], "required");

        // 声明集合含该别名,且没有省略可选能力(required 才可放行)。
        let context = codex_responses_request_to_chat_context(
            &serde_json::to_vec(&body(namespaced.clone())).unwrap(),
            ChatAdapterOptions::default(),
        )
        .unwrap();
        assert!(context
            .tool_map
            .declared_identity_for(NAMESPACED_JS_ALIAS)
            .is_some());

        for extra in [
            json!({"type":"namespace","name":"multi_agent_v1","tools":[
                {"type":"function","name":"agent","parameters":{"type":"object"}}]}),
            json!({"type":"web_search"}),
        ] {
            let mut tools = namespaced.clone();
            tools.as_array_mut().unwrap().push(extra.clone());
            assert!(
                matches!(
                    codex_convert_json(&body(tools)),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "省略可选能力后 required 必须拒绝: {extra}"
            );
        }

        // 历史中出现但本轮未声明:仍使用同一固定别名。
        let history_only = json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"}
            ]
        });
        let (bytes, _) =
            codex_convert_json(&history_only).expect("未重新声明的 namespaced 历史仍可前向转换");
        assert_eq!(
            json_of(&bytes)["messages"][1]["tool_calls"][0]["function"]["name"],
            NAMESPACED_JS_ALIAS
        );
        // 历史引用只参与前向转换,绝不加入本轮可执行工具集合。
        let context = codex_responses_request_to_chat_context(
            &serde_json::to_vec(&history_only).unwrap(),
            ChatAdapterOptions::default(),
        )
        .unwrap();
        assert!(
            context
                .tool_map
                .declared_identity_for(NAMESPACED_JS_ALIAS)
                .is_none(),
            "历史引用不得加入本轮声明集合"
        );
    }

    /// 默认 namespace 组(`""` / `functions`)的成员保留原名、不生成 `_kns_`
    /// 别名,与历史 / 显式选择的 `parse_codex_namespace` 同口径。
    #[test]
    fn codex_default_namespace_groups_keep_original_member_names() {
        for group in ["", "functions"] {
            let body = json!({
                "model":"m", "tool_choice":"auto",
                "input":[
                    {"role":"user","content":"continue"},
                    {"type":"function_call","call_id":"c1","namespace":group,
                     "name":"js","arguments":"{}"},
                    {"type":"function_call_output","call_id":"c1","namespace":group,"output":"ok"}
                ],
                "tools":[{"type":"namespace","name":group,"tools":[
                    {"type":"function","name":"js","parameters":{"type":"object"}}]}]
            });
            let (bytes, _) = codex_convert_json(&body)
                .unwrap_or_else(|e| panic!("默认 namespace 组 {group:?} 必须可用: {e}"));
            let chat = json_of(&bytes);
            assert_eq!(chat["tools"][0]["function"]["name"], "js");
            assert_eq!(
                chat["messages"][1]["tool_calls"][0]["function"]["name"], "js",
                "默认 namespace 组必须保留成员原名"
            );
            assert!(
                !bytes.windows(5).any(|w| w == b"_kns_"),
                "默认 namespace 组不得生成别名"
            );
        }

        // 默认组成员与 custom apply_patch 同名 → 与顶层普通 function 同口径拒绝。
        let collision = json!({
            "model":"m", "input":"hi", "tool_choice":"auto",
            "tools":[
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"apply_patch","parameters":{"type":"object"}}]},
                {"type":"custom","name":"apply_patch"}
            ]
        });
        assert!(matches!(
            codex_convert_json(&collision),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// namespace 组名与成员身份的结构闸:合法非空组名 + 空成员是 no-op;
    /// 缺失 / 非字符串组名(即使空成员)拒绝且诊断指向名称类型;空成员
    /// 身份用另一个诊断拒绝。
    #[test]
    fn codex_namespace_group_names_and_empty_members_are_strict() {
        let (bytes, _) = codex_convert_json(&json!({
            "model":"m", "input":"hi", "tool_choice":"auto",
            "tools":[{"type":"namespace","name":"mcp__empty","tools":[]}]
        }))
        .expect("空成员 namespace 组必须是无害 no-op");
        assert_eq!(json_of(&bytes)["tools"], json!([]));

        for tools in [
            json!([{"type":"namespace","tools":[]}]),
            json!([{"type":"namespace","name":7,"tools":[]}]),
            json!([{"type":"namespace","name":null,"tools":[]}]),
        ] {
            match codex_convert_json(&json!({
                "model":"m","input":"hi","tool_choice":"auto","tools":tools
            })) {
                Err(AdapterError::InvalidRequest(message)) => assert!(
                    message.contains("namespace name"),
                    "组名类型错误必须有独立诊断: {message}"
                ),
                other => panic!("缺失 / 非字符串组名必须拒绝: {other:?}"),
            }
        }

        for tools in [
            json!([{"type":"namespace","name":"mcp__cua_repl","tools":[
                {"type":"function","name":"","parameters":{"type":"object"}}]}]),
            json!([{"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"","parameters":{"type":"object"}}]}]),
        ] {
            match codex_convert_json(&json!({
                "model":"m","input":"hi","tool_choice":"auto","tools":tools
            })) {
                Err(AdapterError::InvalidRequest(message)) => {
                    assert!(
                        message.contains("identity"),
                        "空身份必须有独立诊断: {message}"
                    );
                    assert!(
                        !message.contains("namespace name"),
                        "空身份不得与组名类型错误混淆: {message}"
                    );
                }
                other => panic!("空成员身份必须拒绝: {other:?}"),
            }
        }
    }

    /// 默认 function 名与固定别名的冲突覆盖声明、历史与 tool_choice,
    /// `reserve_default`(声明先)与 `register`(引用先)两条路径都有证据。
    #[test]
    fn codex_default_names_collide_with_aliases_across_tools_history_and_choice() {
        let namespaced_tools = json!([cua_namespace_tool()]);
        let default_alias_tools = json!([
            {"type":"function","name":NAMESPACED_JS_ALIAS,"parameters":{"type":"object"}}
        ]);
        let default_history = |name: &str| {
            json!([
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","name":name,"arguments":"{}"}
            ])
        };
        let namespaced_history = || {
            json!([
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"}
            ])
        };

        // 正样本:不同名时两条路径都成功。
        assert!(codex_convert_json(&json!({
            "model":"m","input":default_history("other"),"tools":namespaced_tools
        }))
        .is_ok());
        assert!(codex_convert_json(&json!({
            "model":"m","input":namespaced_history(),
            "tools":[{"type":"function","name":"other","parameters":{"type":"object"}}]
        }))
        .is_ok());

        // 声明别名 + 历史默认名撞别名 → reserve_default 路径拒绝。
        assert!(matches!(
            codex_convert_json(&json!({
                "model":"m","input":default_history(NAMESPACED_JS_ALIAS),
                "tools":namespaced_tools
            })),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 声明默认名撞别名 + 历史 namespaced 引用 → register 路径拒绝。
        assert!(matches!(
            codex_convert_json(&json!({
                "model":"m","input":namespaced_history(),"tools":default_alias_tools
            })),
            Err(AdapterError::InvalidRequest(_))
        ));

        // tool_choice 默认名(平铺与嵌套)撞声明别名 → 拒绝。
        for choice in [
            json!({"type":"function","name":NAMESPACED_JS_ALIAS}),
            json!({"type":"function","function":{"name":NAMESPACED_JS_ALIAS}}),
        ] {
            assert!(matches!(
                codex_convert_json(&json!({
                    "model":"m","input":"hi","tool_choice":choice,"tools":namespaced_tools
                })),
                Err(AdapterError::InvalidRequest(_))
            ));
        }

        // tool_choice 的 namespaced 目标别名撞声明默认名 → register 路径拒绝。
        assert!(matches!(
            codex_convert_json(&json!({
                "model":"m","input":"hi",
                "tool_choice":{"type":"function","name":"js","namespace":"mcp__cua_repl"},
                "tools":default_alias_tools
            })),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// 历史 namespace 语义(2026-11-25 Task 2):默认 namespace(缺省 / null /
    /// `""` / `functions`)保持原名;已声明的非默认 namespace 使用同一固定
    /// 别名并保持配对;`multi_agent_v1`、custom 的非默认 namespace、
    /// 非字符串 namespace 与输出配对不符仍 fail-closed。
    #[test]
    fn codex_history_namespace_semantics_reject_multi_agent_and_bad_shapes() {
        let tools = json!([
            {"type": "function", "name": "spawn_agent", "parameters": {"type": "object"}},
            {"type": "namespace", "name": "multi_agent_v1",
             "tools": [{"type": "function", "name": "spawn_agent", "parameters": {"type": "object"}}]},
            cua_namespace_tool()
        ]);
        let base_input = json!([
            {"role": "user", "content": "continue"},
            {"type": "function_call", "call_id": "c1", "name": "spawn_agent", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "agent done"},
            {"type": "custom_tool_call", "call_id": "c2", "name": "apply_patch", "input": "patch"},
            {"type": "custom_tool_call_output", "call_id": "c2", "output": "patch done"}
        ]);
        let default_body = || {
            json!({
                "model": "m", "tool_choice": "auto",
                "input": base_input.clone(), "tools": tools.clone()
            })
        };

        // 默认 namespace 三形态逐字一致。
        let (default_chat, _) = codex_convert_json(&default_body()).unwrap();
        for namespace in [Value::Null, json!(""), json!("functions")] {
            let mut body = default_body();
            for item in body["input"].as_array_mut().unwrap().iter_mut().skip(1) {
                item["namespace"] = namespace.clone();
            }
            let (chat, _) = codex_convert_json(&body).unwrap();
            assert_eq!(chat, default_chat, "default namespace: {namespace}");
        }

        // 已声明的非默认 namespace:固定别名 + 配对不变。
        let mut body = default_body();
        body["input"][1]["namespace"] = json!("mcp__cua_repl");
        body["input"][1]["name"] = json!("js");
        body["input"][2]["namespace"] = json!("mcp__cua_repl");
        let (chat, _) = codex_convert_json(&body).unwrap();
        let chat = json_of(&chat);
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["name"],
            NAMESPACED_JS_ALIAS
        );
        assert_eq!(chat["messages"][2]["tool_call_id"], "c1");
        assert_eq!(chat["messages"][2]["content"], "agent done");

        // 正样本:namespaced 调用的结果显式带**默认** namespace(`functions`)
        // 仍合法 —— 默认在输出侧只表示"无显式 namespace",按同 call_id 配对。
        let mut body = default_body();
        body["input"][1]["namespace"] = json!("mcp__cua_repl");
        body["input"][1]["name"] = json!("js");
        body["input"][2]["namespace"] = json!("functions");
        let (chat, _) = codex_convert_json(&body).unwrap();
        let chat = json_of(&chat);
        assert_eq!(
            chat["messages"][1]["tool_calls"][0]["function"]["name"],
            NAMESPACED_JS_ALIAS
        );
        assert_eq!(chat["messages"][2]["tool_call_id"], "c1");
        assert_eq!(chat["messages"][2]["content"], "agent done");

        // multi_agent_v1 历史仍拒绝。
        let mut body = default_body();
        body["input"][1]["namespace"] = json!("multi_agent_v1");
        assert!(matches!(
            codex_convert_json(&body),
            Err(AdapterError::InvalidRequest(_))
        ));

        // 非字符串 namespace → 拒绝(含 custom 历史项)。
        for index in 1..=4 {
            let mut body = default_body();
            body["input"][index]["namespace"] = json!(7);
            assert!(
                matches!(
                    codex_convert_json(&body),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "input item {index} 的非字符串 namespace 必须拒绝"
            );
        }

        // custom 只接受默认 namespace。
        for index in [3, 4] {
            let mut body = default_body();
            body["input"][index]["namespace"] = json!("mcp__cua_repl");
            assert!(matches!(
                codex_convert_json(&body),
                Err(AdapterError::InvalidRequest(_))
            ));
        }

        // 输出 namespace 与同 call_id 的调用不符 → 拒绝。
        let mut body = default_body();
        body["input"][1]["namespace"] = json!("mcp__cua_repl");
        body["input"][1]["name"] = json!("js");
        body["input"][2]["namespace"] = json!("mcp__fixture_tools");
        assert!(matches!(
            codex_convert_json(&body),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// 具名 tool_choice 的 namespace 语义(2026-11-25 Task 2):默认 namespace
    /// 保持旧形状;本轮已声明的非默认目标改写为固定别名并删除内外
    /// namespace;未声明目标、multi_agent_v1、非字符串与整组选择仍拒绝。
    #[test]
    fn codex_tool_choice_namespace_semantics_rewrite_declared_and_reject_others() {
        let mut body = json_of(&codex_first_turn_body());
        body["tools"].as_array_mut().unwrap().push(json!({
            "type": "namespace", "name": "multi_agent_v1",
            "tools": [{"type": "function", "name": "agent", "parameters": {"type": "object"}}]
        }));
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(cua_namespace_tool());

        // 默认 namespace 形态:null / "" / functions 与原行为一致。
        for (choice, namespace_in_function, expected) in [
            (
                json!({"type": "function", "name": "noop"}),
                false,
                json!({"type": "function", "function": {"name": "noop"}}),
            ),
            (
                json!({"type": "function", "function": {"name": "noop"}}),
                false,
                json!({"type": "function", "function": {"name": "noop"}}),
            ),
            (
                json!({"type": "function", "function": {"name": "noop"}}),
                true,
                json!({"type": "function", "function": {"name": "noop"}}),
            ),
            (
                json!({"type": "custom", "name": "apply_patch"}),
                false,
                json!({"type": "function", "function": {"name": "apply_patch"}}),
            ),
        ] {
            for namespace in [Value::Null, json!(""), json!("functions")] {
                let mut body = body.clone();
                body["tool_choice"] = choice.clone();
                if namespace_in_function {
                    body["tool_choice"]["function"]["namespace"] = namespace;
                } else {
                    body["tool_choice"]["namespace"] = namespace;
                }
                let (chat, _) = codex_convert_json(&body)
                    .unwrap_or_else(|e| panic!("默认 namespace 必须可转换: {e}"));
                let chat = json_of(&chat);
                assert_eq!(chat["tool_choice"], expected);
                assert_eq!(chat["tools"].as_array().unwrap().len(), 3);
            }
        }

        // 已声明的非默认目标:平铺与嵌套都改写为固定别名,且不出现 namespace。
        for choice in [
            json!({"type": "function", "name": "js", "namespace": "mcp__cua_repl"}),
            json!({"type": "function", "function": {"name": "js", "namespace": "mcp__cua_repl"}}),
        ] {
            let mut body = body.clone();
            body["tool_choice"] = choice.clone();
            let (chat, _) = codex_convert_json(&body)
                .unwrap_or_else(|e| panic!("已声明的 namespaced 选择必须可转换: {choice}: {e}"));
            let chat = json_of(&chat);
            assert_eq!(
                chat["tool_choice"],
                json!({"type": "function", "function": {"name": NAMESPACED_JS_ALIAS}})
            );
            assert!(!serde_json::to_vec(&chat)
                .unwrap()
                .windows(9)
                .any(|w| w == b"namespace"));
        }

        // 未声明目标 / multi_agent_v1 / 非字符串 / 整组选择 → 拒绝。
        for choice in [
            json!({"type": "function", "name": "js", "namespace": "mcp__fixture_tools"}),
            json!({"type": "function", "name": "agent", "namespace": "multi_agent_v1"}),
            json!({"type": "function", "name": "noop", "namespace": 7}),
            json!({"type": "namespace", "name": "mcp__cua_repl"}),
        ] {
            let mut body = body.clone();
            body["tool_choice"] = choice.clone();
            assert!(
                matches!(
                    codex_convert_json(&body),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "tool_choice 必须拒绝: {choice}"
            );
        }
    }

    /// 具名 `tool_choice` 的内外 `name`(2026-11-25 复审):同时存在时必须一致,
    /// 否则拒绝;一致时输出恒为规范 Chat 形状,不残留外层原名。
    #[test]
    fn codex_choice_conflicting_names_are_rejected_and_output_is_canonical() {
        let body = |choice: Value| {
            json!({
                "model":"m", "input":"hi", "tool_choice":choice,
                "tools":[cua_namespace_tool()]
            })
        };
        let namespaced = json!({"type":"function","function":{"name":NAMESPACED_JS_ALIAS}});

        // 正样本:内外 name 一致 → 同一目标,输出只保留规范 Chat 形状。
        let (bytes, _) = codex_convert_json(&body(json!({
            "type":"function", "name":"js",
            "function":{"name":"js", "namespace":"mcp__cua_repl"}
        })))
        .expect("同名内外 name 必须可转换");
        assert_eq!(json_of(&bytes)["tool_choice"], namespaced);

        // 内外 name 不一致(namespaced / 默认)→ 拒绝。
        for choice in [
            json!({"type":"function", "name":"other", "namespace":"mcp__cua_repl",
                   "function":{"name":"js"}}),
            json!({"type":"function", "name":"js",
                   "function":{"name":"other", "namespace":"mcp__cua_repl"}}),
            json!({"type":"function", "name":"noop", "function":{"name":"other"}}),
        ] {
            assert!(
                matches!(
                    codex_convert_json(&body(choice.clone())),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "内外 name 不一致必须拒绝: {choice}"
            );
        }
    }

    /// 具名 `tool_choice` 的 `function` 形状(2026-11-25 复审):`function:null`
    /// 等同未提供嵌套 function,改用外层平铺 name;非 null 的非 object
    /// `function`(含数组)fail-closed。两条路径都不得把 `null` 或异常值原样
    /// 带到输出。
    #[test]
    fn codex_choice_null_function_falls_back_to_flat_name() {
        let body = |choice: Value| {
            json!({
                "model":"m", "input":"hi", "tool_choice":choice,
                "tools":[cua_namespace_tool()]
            })
        };

        // function:null 等同未提供嵌套 function:平铺 name 仍可用。
        let (bytes, _) = codex_convert_json(&body(json!({
            "type":"function", "name":"js", "namespace":"mcp__cua_repl",
            "function":null
        })))
        .expect("function:null 不得遮蔽可用的平铺 name");
        assert_eq!(
            json_of(&bytes)["tool_choice"],
            json!({"type":"function","function":{"name":NAMESPACED_JS_ALIAS}})
        );

        // 默认 namespace 同样:null 不残留,平铺 name 规范输出。
        let (bytes, _) = codex_convert_json(&body(json!({
            "type":"function", "name":"noop", "function":null
        })))
        .expect("默认 namespace 的 function:null 必须可用");
        let choice = json_of(&bytes)["tool_choice"].clone();
        assert_eq!(
            choice,
            json!({"type":"function","function":{"name":"noop"}})
        );
        assert!(choice.get("name").is_none());

        // 非 null 的非 object `function`(含数组)→ 拒绝,不原样带出。
        for choice in [
            json!({"type":"function", "name":"js", "namespace":"mcp__cua_repl",
                   "function":"js"}),
            json!({"type":"function", "name":"noop", "function":7}),
            json!({"type":"function", "name":"noop", "function":["js"]}),
        ] {
            assert!(
                matches!(
                    codex_convert_json(&body(choice.clone())),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "非 object 的 function 必须拒绝: {choice}"
            );
        }
    }

    /// 非默认 namespace 组成员自身的 `namespace`(2026-11-25 复审):缺省 /
    /// null / `""` / `functions` 继承组身份,显式值必须等于组名;匹配值仍按
    /// 组展平且不上行。
    #[test]
    fn codex_namespace_group_member_namespace_must_match_group() {
        let convert = |tools: Value| {
            codex_convert_json(&json!({
                "model":"m", "input":"hi", "tool_choice":"auto", "tools":tools
            }))
        };

        // 正样本:非默认组成员省略 / null / 显式匹配组名 → 同一别名,不上行。
        for member in [
            json!({"type":"function","name":"js","parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":null,
                   "parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":"mcp__cua_repl",
                   "parameters":{"type":"object"}}),
        ] {
            let (bytes, _) = convert(json!([{
                "type":"namespace", "name":"mcp__cua_repl", "tools":[member.clone()]
            }]))
            .unwrap_or_else(|e| panic!("合法成员 namespace 必须可转换: {member}: {e}"));
            let chat = json_of(&bytes);
            assert_eq!(chat["tools"][0]["function"]["name"], NAMESPACED_JS_ALIAS);
            assert!(!bytes.windows(9).any(|w| w == b"namespace"));
        }

        // 显式不同组名 → 拒绝。
        assert!(
            matches!(
                convert(json!([{
                    "type":"namespace", "name":"mcp__cua_repl", "tools":[
                        {"type":"function","name":"js","namespace":"other",
                         "parameters":{"type":"object"}}]
                }])),
                Err(AdapterError::InvalidRequest(_))
            ),
            "非默认组成员与组不一致的 namespace 必须拒绝"
        );
    }

    /// 组成员 `namespace` 的异常形态与默认组边界(2026-11-25 复审):默认组
    /// 成员只接受默认值(缺省 / null / `""` / `functions`);非字符串(含
    /// 数组)一律 fail-closed,默认组的显式非默认值也拒绝。
    #[test]
    fn codex_namespace_group_member_namespace_shapes_are_strict() {
        let convert = |tools: Value| {
            codex_convert_json(&json!({
                "model":"m", "input":"hi", "tool_choice":"auto", "tools":tools
            }))
        };

        // 正样本:默认组成员显式默认值保留原名。
        for member in [
            json!({"type":"function","name":"js","parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":null,
                   "parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":"",
                   "parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":"functions",
                   "parameters":{"type":"object"}}),
        ] {
            let (bytes, _) = convert(json!([{
                "type":"namespace", "name":"functions", "tools":[member.clone()]
            }]))
            .unwrap_or_else(|e| panic!("默认组成员默认 namespace 值必须可转换: {member}: {e}"));
            assert_eq!(json_of(&bytes)["tools"][0]["function"]["name"], "js");
        }

        // 非默认组:非字符串 / 数组 → 拒绝。
        for member in [
            json!({"type":"function","name":"js","namespace":7,
                   "parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":["mcp__cua_repl"],
                   "parameters":{"type":"object"}}),
        ] {
            assert!(
                matches!(
                    convert(json!([{
                        "type":"namespace", "name":"mcp__cua_repl",
                        "tools":[member.clone()]
                    }])),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "非默认组成员非字符串 namespace 必须拒绝: {member}"
            );
        }

        // 默认组:显式非默认 / 非字符串 → 拒绝。
        for member in [
            json!({"type":"function","name":"js","namespace":"mcp__cua_repl",
                   "parameters":{"type":"object"}}),
            json!({"type":"function","name":"js","namespace":7,
                   "parameters":{"type":"object"}}),
        ] {
            assert!(
                matches!(
                    convert(json!([{
                        "type":"namespace", "name":"functions",
                        "tools":[member.clone()]
                    }])),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "默认组成员非法 namespace 必须拒绝: {member}"
            );
        }
    }

    // ── 2026-11-25 Task 3:非流式与 SSE 回程身份恢复 ─────────────────────

    fn cua_context() -> CodexChatRequest {
        let raw = serde_json::to_vec(&json!({
            "model": "m", "input": "hi", "tools": [cua_namespace_tool()]
        }))
        .unwrap();
        codex_responses_request_to_chat_context(&raw, ChatAdapterOptions::default()).unwrap()
    }

    /// 非流式回程:本轮声明的 namespaced 工具恢复原始 `(namespace, name)`,
    /// call_id / arguments 原样保留;未声明的普通 function 走旧 JSON,不加
    /// namespace。
    #[test]
    fn codex_nonstream_restores_namespaced_tool_identity() {
        let context = cua_context();
        let alias = CodexToolMap::chat_name("mcp__cua_repl", "js");
        assert_eq!(alias, NAMESPACED_JS_ALIAS);
        let chat = serde_json::to_vec(&json!({
            "id":"chat_ns", "created":1, "model":"upstream",
            "choices":[{"index":0, "message":{"role":"assistant", "content":null,
                "tool_calls":[{"id":"c1", "type":"function", "function":{
                    "name":alias, "arguments":"{\"text\":\"fixture\"}"}}]},
                "finish_reason":"tool_calls"}]
        }))
        .unwrap();
        let out = chat_response_to_responses_with_context(
            &chat,
            "kaya/fixture",
            context.apply_patch_bridge,
            true,
            &context.tool_map,
        )
        .unwrap();
        let value = json_of(&out);
        assert_eq!(value["output"][0]["type"], "function_call");
        assert_eq!(value["output"][0]["name"], "js");
        assert_eq!(value["output"][0]["namespace"], "mcp__cua_repl");
        assert_eq!(value["output"][0]["call_id"], "c1");
        assert_eq!(value["output"][0]["arguments"], "{\"text\":\"fixture\"}");
        assert!(value["output"][0].get("id").is_none(), "id 投影保持不变");
        assert!(
            !value["output"][0]
                .as_object()
                .unwrap()
                .values()
                .any(|part| part.as_str() == Some(NAMESPACED_JS_ALIAS)),
            "别名不得出现在回程 item"
        );

        // 未映射的普通 function:旧 JSON 逐字一致,不新增 namespace。
        let plain = serde_json::to_vec(&json!({
            "choices":[{"index":0, "message":{"role":"assistant", "content":null,
                "tool_calls":[{"id":"c2", "type":"function", "function":{
                    "name":"inspect", "arguments":"{}"}}]}, "finish_reason":"tool_calls"}]
        }))
        .unwrap();
        let out = chat_response_to_responses_with_context(
            &plain,
            "kaya/fixture",
            false,
            true,
            &context.tool_map,
        )
        .unwrap();
        let value = json_of(&out);
        assert_eq!(value["output"][0]["name"], "inspect");
        assert!(value["output"][0].get("namespace").is_none());
    }

    /// SSE 回程:added / arguments.done / done / completed 使用同一个恢复
    /// 身份。added 合法地是 in_progress + 空 arguments;arguments.done 只写
    /// 恢复后的 name,不新增顶层 namespace。
    #[test]
    fn codex_sse_restores_same_namespace_identity_in_all_items() {
        let context = cua_context();
        let alias = NAMESPACED_JS_ALIAS;
        let mut stream = ChatSseToResponses::new("kaya/fixture".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","type":"function",
                 "function":{"name":alias,"arguments":"{\"text\":"}}
            ]}}]})))
            .unwrap();
        out.extend(
            stream
                .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"function":{"arguments":"\"fixture\"}"}}
                ]}}]})))
                .unwrap(),
        );
        out.extend(
            stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        let event = |name: &str| {
            events
                .iter()
                .find(|(event, _)| event == name)
                .unwrap_or_else(|| panic!("缺少事件 {name}"))
                .1
                .clone()
        };
        let added = event("response.output_item.added");
        let arguments_done = event("response.function_call_arguments.done");
        let done = event("response.output_item.done");
        let completed = event("response.completed");

        assert_eq!(added["item"]["status"], "in_progress");
        assert_eq!(added["item"]["arguments"], "");
        assert_eq!(arguments_done["name"], "js");
        assert!(
            arguments_done.get("namespace").is_none(),
            "arguments.done 不新增顶层 namespace"
        );
        assert_eq!(arguments_done["arguments"], "{\"text\":\"fixture\"}");
        for item in [
            &added["item"],
            &done["item"],
            &completed["response"]["output"][0],
        ] {
            assert_eq!(item["name"], "js");
            assert_eq!(item["namespace"], "mcp__cua_repl");
            assert_eq!(item["call_id"], "c1");
        }
        assert_eq!(done["item"], completed["response"]["output"][0]);
        assert!(!event_names(&out)
            .iter()
            .any(|name| name == "response.failed"));
    }

    /// 两个不同 namespace 的同名 `js` 各自恢复;交替 converter 不共享状态;
    /// 普通 function 与 apply_patch 不带 namespace。
    #[test]
    fn codex_sse_restores_identity_per_namespace_and_leaves_plain_tools() {
        let fixture_tool = json!({
            "type":"namespace","name":"mcp__fixture_tools",
            "tools":[{"type":"function","name":"js","parameters":{"type":"object"}}]
        });
        let raw = serde_json::to_vec(&json!({
            "model":"m", "input":"hi", "tools":[cua_namespace_tool(), fixture_tool]
        }))
        .unwrap();
        let context =
            codex_responses_request_to_chat_context(&raw, ChatAdapterOptions::default()).unwrap();
        let alias_cua = CodexToolMap::chat_name("mcp__cua_repl", "js");
        let alias_fixture = CodexToolMap::chat_name("mcp__fixture_tools", "js");
        assert_ne!(alias_cua, alias_fixture);

        let raw_fixture = serde_json::to_vec(&json!({
            "model":"m", "input":"hi", "tools":[fixture_tool]
        }))
        .unwrap();
        let fixture_context =
            codex_responses_request_to_chat_context(&raw_fixture, ChatAdapterOptions::default())
                .unwrap();

        let mut first = ChatSseToResponses::new("kaya/m".into());
        let mut second = ChatSseToResponses::new("kaya/m".into());
        first.set_codex_tool_map(context.tool_map.clone());
        // 第二个 converter 使用**独立请求上下文**:只声明 mcp__fixture_tools。
        second.set_codex_tool_map(fixture_context.tool_map.clone());
        let mut out = first
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","type":"function",
                 "function":{"name":alias_cua,"arguments":"{}"}},
                {"index":1,"id":"c2","type":"function",
                 "function":{"name":"inspect","arguments":"{}"}}
            ]}}]})))
            .unwrap();
        out.extend(
            first
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(first.push(b"data: [DONE]\n\n").unwrap());
        let output = sse_events(&out).last().unwrap().1["response"]["output"].clone();
        assert_eq!(output[0]["name"], "js");
        assert_eq!(output[0]["namespace"], "mcp__cua_repl");
        assert_eq!(output[1]["name"], "inspect");
        assert!(
            output[1].get("namespace").is_none(),
            "普通 function 不得带 namespace"
        );

        let mut other = second
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","type":"function",
                 "function":{"name":alias_fixture,"arguments":"{}"}}
            ]}}]})))
            .unwrap();
        other.extend(
            second
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        other.extend(second.push(b"data: [DONE]\n\n").unwrap());
        let output = sse_events(&other).last().unwrap().1["response"]["output"].clone();
        assert_eq!(output[0]["name"], "js");
        assert_eq!(output[0]["namespace"], "mcp__fixture_tools");

        // 独立上下文不能恢复第一个请求的 mcp__cua_repl 别名:该名字不在本
        // 请求映射里,按未知普通 function 透传,绝不恢复成 js / mcp__cua_repl。
        assert!(fixture_context
            .tool_map
            .response_identity(&alias_cua)
            .unwrap()
            .is_none());
        let mut isolated = ChatSseToResponses::new("kaya/m".into());
        isolated.set_codex_tool_map(fixture_context.tool_map.clone());
        let mut foreign = isolated
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","type":"function",
                 "function":{"name":alias_cua,"arguments":"{}"}}
            ]}}]})))
            .unwrap();
        foreign.extend(
            isolated
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        foreign.extend(isolated.push(b"data: [DONE]\n\n").unwrap());
        let output = sse_events(&foreign).last().unwrap().1["response"]["output"].clone();
        assert_eq!(output[0]["name"], alias_cua);
        assert_ne!(output[0]["name"], "js");
        assert!(output[0].get("namespace").is_none());

        // 第一个 converter 的输出与终态不受第二个实例影响。
        let first_output = sse_events(&out).last().unwrap().1["response"]["output"].clone();
        assert_eq!(first_output[0]["name"], "js");
        assert_eq!(first_output[0]["namespace"], "mcp__cua_repl");
        assert_eq!(first_output[1]["name"], "inspect");
        assert!(first
            .push(&chat_chunk(
                json!({"choices":[{"delta":{"content":"late"}}]})
            ))
            .unwrap()
            .is_empty());
        assert!(first.finish().unwrap().is_empty());

        // apply_patch:桥接分支不变,不新增 namespace。
        let raw = codex_first_turn_body();
        let context =
            codex_responses_request_to_chat_context(&raw, ChatAdapterOptions::default()).unwrap();
        assert!(context.apply_patch_bridge);
        let mut patch = ChatSseToResponses::new("kaya/m".into());
        patch.set_codex_tool_map(context.tool_map.clone());
        patch.set_apply_patch_bridge(true);
        let mut out = patch
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c3","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":\"patch\"}"}}
            ]}}]})))
            .unwrap();
        out.extend(
            patch
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(patch.push(b"data: [DONE]\n\n").unwrap());
        let output = sse_events(&out).last().unwrap().1["response"]["output"].clone();
        assert_eq!(output[0]["type"], "custom_tool_call");
        assert_eq!(output[0]["name"], "apply_patch");
        assert!(output[0].get("namespace").is_none());

        // 统一接口:Responses 形态转发映射,非 Responses 形态 no-op。
        let context = cua_context();
        let mut wrapper = super::super::AdapterStreamConverter::for_kind(
            crate::gateway::state::AdapterKind::ResponsesToChat,
            "kaya/m".into(),
        );
        wrapper.set_codex_tool_map(context.tool_map.clone());
        let mut out = wrapper
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","type":"function",
                 "function":{"name":alias_cua,"arguments":"{}"}}
            ]}}]})))
            .unwrap();
        out.extend(
            wrapper
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(wrapper.finish().unwrap());
        let output = sse_events(&out).last().unwrap().1["response"]["output"].clone();
        assert_eq!(output[0]["name"], "js");
        assert_eq!(output[0]["namespace"], "mcp__cua_repl");
        let mut other_kind = super::super::AdapterStreamConverter::for_kind(
            crate::gateway::state::AdapterKind::ChatToResponses,
            "kaya/m".into(),
        );
        other_kind.set_codex_tool_map(context.tool_map.clone());
    }

    /// 只在历史引用中出现的 namespaced 别名:非流式返回 Upstream,SSE 进入
    /// 失败终帧,绝不恢复成可执行 item —— 历史引用不能激活新调用。
    #[test]
    fn codex_history_only_namespaced_alias_never_restores_a_call() {
        let raw = serde_json::to_vec(&json!({
            "model":"m",
            "input":[
                {"role":"user","content":"continue"},
                {"type":"function_call","call_id":"c1","namespace":"mcp__cua_repl",
                 "name":"js","arguments":"{}"}
            ]
        }))
        .unwrap();
        let context =
            codex_responses_request_to_chat_context(&raw, ChatAdapterOptions::default()).unwrap();
        assert!(context
            .tool_map
            .response_identity(NAMESPACED_JS_ALIAS)
            .is_err());

        let chat = serde_json::to_vec(&json!({
            "choices":[{"index":0, "message":{"role":"assistant", "content":null,
                "tool_calls":[{"id":"c1", "type":"function", "function":{
                    "name":NAMESPACED_JS_ALIAS, "arguments":"{}"}}]},
                "finish_reason":"tool_calls"}]
        }))
        .unwrap();
        assert!(matches!(
            chat_response_to_responses_with_context(
                &chat,
                "kaya/m",
                false,
                true,
                &context.tool_map,
            ),
            Err(AdapterError::Upstream(_))
        ));

        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        assert!(matches!(
            stream.push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","type":"function",
                 "function":{"name":NAMESPACED_JS_ALIAS,"arguments":"{}"}}
            ]}}]}))),
            Err(AdapterError::Upstream(_))
        ));
        let tail = stream.finish().unwrap();
        let names = event_names(&tail);
        assert_eq!(names.last().map(String::as_str), Some("response.failed"));
        assert!(!names.iter().any(|name| name == "response.completed"));
        assert!(!names.iter().any(|name| name == "response.output_item.done"));
    }

    /// namespaced 身份漂移、重复 call id、截断与非法终局沿用既有纪律:
    /// 全部失败收尾,不产出 completed 工具项。
    #[test]
    fn codex_namespaced_stream_failures_never_complete_tools() {
        let context = cua_context();
        let alias = NAMESPACED_JS_ALIAS;

        // (a) 后续 delta 复用同一 Chat 别名、只推进 arguments:必须成功,
        // done item 仍是恢复后的 `js` / `mcp__cua_repl`。
        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":alias,"arguments":"{\"text\":"}}
            ]}}]})))
            .unwrap();
        out.extend(
            stream
                .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"function":{"name":alias,"arguments":"\"fixture\"}"}}
                ]}}]})))
                .unwrap(),
        );
        out.extend(
            stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        let event = |name: &str| {
            events
                .iter()
                .find(|(event, _)| event == name)
                .unwrap_or_else(|| panic!("缺少事件 {name}"))
                .1
                .clone()
        };
        let arguments_done = event("response.function_call_arguments.done");
        let done = event("response.output_item.done");
        assert_eq!(arguments_done["name"], "js");
        assert_eq!(arguments_done["arguments"], "{\"text\":\"fixture\"}");
        assert_eq!(done["item"]["name"], "js");
        assert_eq!(done["item"]["namespace"], "mcp__cua_repl");
        assert_eq!(done["item"]["arguments"], "{\"text\":\"fixture\"}");
        assert_eq!(
            event("response.completed")["response"]["output"][0],
            done["item"]
        );

        // (b) 后续 delta 把上游名改成恢复后的 `js`(而非 Chat 别名):
        // 与 `chat_name` 不一致,必须 Upstream 失败;finish 只发失败终帧。
        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":alias,"arguments":"{\"text\":"}}
            ]}}]})))
            .unwrap();
        let err = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"name":"js","arguments":"\"fixture\"}"}}
            ]}}]})))
            .unwrap_err();
        assert!(matches!(err, AdapterError::Upstream(_)));
        let message = err.to_string();
        for leak in [alias, "mcp__cua_repl", "fixture", "text"] {
            assert!(
                !message.contains(leak),
                "失败诊断不得回显 {leak}: {message}"
            );
        }
        assert_failed_without_tool_items(&mut stream);

        // (c) 改成另一个上游普通名同样失败(既有漂移纪律的保守覆盖)。
        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":alias,"arguments":"{\"text\":"}}
            ]}}]})))
            .unwrap();
        let err = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"name":"other_tool","arguments":"\"fixture\"}"}}
            ]}}]})))
            .unwrap_err();
        assert!(matches!(err, AdapterError::Upstream(_)));
        let message = err.to_string();
        for leak in [alias, "mcp__cua_repl", "fixture", "text"] {
            assert!(
                !message.contains(leak),
                "失败诊断不得回显 {leak}: {message}"
            );
        }
        assert_failed_without_tool_items(&mut stream);

        // 重复 call id(两个不同 namespaced 声明复用同一 id)。
        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":alias,"arguments":"{}"}},
                {"index":1,"id":"c1","function":{"name":"inspect","arguments":"{}"}}
            ]}}]})))
            .unwrap();
        out.extend(
            stream
                .push(&chat_chunk(
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ))
                .unwrap(),
        );
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        let names = event_names(&out);
        assert_eq!(names.last().map(String::as_str), Some("response.failed"));
        assert!(!names.iter().any(|name| name == "response.output_item.done"));
        assert!(!names.iter().any(|name| name == "response.completed"));

        // 截断:没有语义终局。
        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":alias,"arguments":"{}"}}
            ]}}]})))
            .unwrap();
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        out.extend(stream.finish().unwrap());
        assert_failed_without_tool_items_from_bytes(&out);

        // 非法终局:stop 与工具调用矛盾。
        let mut stream = ChatSseToResponses::new("kaya/m".into());
        stream.set_codex_tool_map(context.tool_map.clone());
        let mut out = stream
            .push(&chat_chunk(json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":alias,"arguments":"{}"}}
            ]},"finish_reason":"stop"}]})))
            .unwrap();
        out.extend(stream.push(b"data: [DONE]\n\n").unwrap());
        assert_failed_without_tool_items_from_bytes(&out);
    }

    fn assert_failed_without_tool_items(stream: &mut ChatSseToResponses) {
        let out = stream.finish().unwrap();
        assert_failed_without_tool_items_from_bytes(&out);
    }

    fn assert_failed_without_tool_items_from_bytes(out: &[u8]) {
        let names = event_names(out);
        assert_eq!(names.last().map(String::as_str), Some("response.failed"));
        assert!(!names.iter().any(|name| name == "response.completed"));
        assert!(!names.iter().any(|name| name == "response.output_item.done"));
    }

    /// 回补 Task 2 审核指出的旧负向组合:`multi_agent_v1` 分别作用于
    /// `function_call_output` / `custom_tool_call` / `custom_tool_call_output`
    /// 均拒绝;custom `tool_choice` 的外层与嵌套非默认 / 非字符串 namespace
    /// 均拒绝;嵌套 `function.namespace` 单独为非默认或非字符串时均拒绝。
    /// 每项都先给出合法正样本,再只改一个字段。
    #[test]
    fn codex_history_and_choice_namespace_negative_combinations() {
        let tools = json!([
            {"type":"function","name":"spawn_agent","parameters":{"type":"object"}},
            {"type":"namespace","name":"multi_agent_v1","tools":[
                {"type":"function","name":"spawn_agent","parameters":{"type":"object"}}]},
            {"type":"custom","name":"apply_patch"}
        ]);
        let base_input = json!([
            {"role":"user","content":"continue"},
            {"type":"function_call","call_id":"c1","name":"spawn_agent","arguments":"{}"},
            {"type":"function_call_output","call_id":"c1","output":"agent done"},
            {"type":"custom_tool_call","call_id":"c2","name":"apply_patch","input":"patch"},
            {"type":"custom_tool_call_output","call_id":"c2","output":"patch done"}
        ]);
        let body = |choice: Value| {
            json!({
                "model":"m", "tool_choice":choice,
                "input": base_input.clone(), "tools": tools.clone()
            })
        };

        // 正样本:默认 namespace 的历史与默认 custom 选择必须成功。
        assert!(codex_convert_json(&body(json!("auto"))).is_ok());
        let (chat, bridge) = codex_convert_json(&body(json!("auto"))).unwrap();
        assert!(bridge, "custom apply_patch 声明应激活桥接");
        assert_eq!(json_of(&chat)["tool_choice"], "auto");
        let (chat, _) =
            codex_convert_json(&body(json!({"type":"custom","name":"apply_patch"}))).unwrap();
        assert_eq!(
            json_of(&chat)["tool_choice"],
            json!({"type":"function","function":{"name":"apply_patch"}})
        );

        // multi_agent_v1 分别作用于 4 种历史项:每种都只改 namespace。
        for index in 1..=4 {
            let mut rejected = body(json!("auto"));
            rejected["input"][index]["namespace"] = json!("multi_agent_v1");
            assert!(
                matches!(
                    codex_convert_json(&rejected),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "input item {index} 的 multi_agent_v1 namespace 必须拒绝"
            );
        }

        // custom tool_choice:外层 namespace 非默认 / 非字符串 → 拒绝。
        for namespace in [json!("multi_agent_v1"), json!("mcp__cua_repl"), json!(7)] {
            let mut rejected = body(json!({"type":"custom","name":"apply_patch"}));
            rejected["tool_choice"]["namespace"] = namespace.clone();
            assert!(
                matches!(
                    codex_convert_json(&rejected),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "custom 外层 namespace {namespace} 必须拒绝"
            );
        }
        // custom tool_choice:仅嵌套 function.namespace 非默认 / 非字符串 → 拒绝。
        for namespace in [json!("multi_agent_v1"), json!("mcp__cua_repl"), json!(7)] {
            let mut rejected = body(json!({
                "type":"custom","name":"apply_patch",
                "function":{"name":"apply_patch"}
            }));
            rejected["tool_choice"]["function"]["namespace"] = namespace.clone();
            assert!(
                matches!(
                    codex_convert_json(&rejected),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "custom 嵌套 namespace {namespace} 必须拒绝"
            );
        }

        // 嵌套 function.namespace 正样本:默认 namespace 保持旧形状。
        let (chat, _) = codex_convert_json(&body(json!({
            "type":"function","function":{"name":"spawn_agent","namespace":"functions"}
        })))
        .unwrap();
        assert_eq!(
            json_of(&chat)["tool_choice"],
            json!({"type":"function","function":{"name":"spawn_agent"}})
        );
        // 单独把嵌套 namespace 改成非默认 / 非字符串 → 拒绝。
        for namespace in [json!("multi_agent_v1"), json!("mcp__cua_repl"), json!(7)] {
            let mut rejected = body(json!({
                "type":"function","function":{"name":"spawn_agent"}
            }));
            rejected["tool_choice"]["function"]["namespace"] = namespace.clone();
            assert!(
                matches!(
                    codex_convert_json(&rejected),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "嵌套 function.namespace {namespace} 必须拒绝"
            );
        }
    }

    /// 非流式回程(bridge 开):上游 Chat 的 apply_patch function call 从
    /// `{input}` 严格反序列化,变 `custom_tool_call` item(name/call_id/
    /// input);坏 wrapper(多字段 / 非字符串 / 缺 call_id)返回 Upstream
    /// 错误,绝不产生可执行 custom item;bridge 关时普通行为不变。
    #[test]
    fn codex_non_stream_unwraps_apply_patch_and_rejects_bad_wrapper() {
        let chat = br#"{"id":"x","object":"chat.completion","created":0,"model":"m",
          "choices":[{"index":0,"message":{"role":"assistant","content":null,
          "tool_calls":[{"id":"call_p1","type":"function",
            "function":{"name":"apply_patch","arguments":"{\"input\":\"*** Begin Patch\"}"}}]},
          "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        let resp = json_of(&chat_response_to_responses_with_bridge(chat, "kaya/m", true).unwrap());
        assert_eq!(resp["output"][0]["type"], "custom_tool_call");
        assert_eq!(resp["output"][0]["name"], "apply_patch");
        assert_eq!(resp["output"][0]["call_id"], "call_p1");
        assert_eq!(resp["output"][0]["input"], "*** Begin Patch");
        // 坏 wrapper:多字段 / 非字符串 / 缺 call_id → 拒绝,不产生 custom item。
        for arguments in [
            "{\"input\":\"x\",\"extra\":1}",
            "{\"input\":7}",
            "{\"other\":\"x\"}",
            "not json",
        ] {
            let chat = format!(
                r#"{{"id":"x","choices":[{{"index":0,"message":{{"role":"assistant","content":null,
                "tool_calls":[{{"id":"call_p1","type":"function",
                "function":{{"name":"apply_patch","arguments":{arguments:?}}}}}]}},
                "finish_reason":"tool_calls"}}],"usage":{{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}}}"#
            );
            assert!(
                matches!(
                    chat_response_to_responses_with_bridge(chat.as_bytes(), "kaya/m", true),
                    Err(AdapterError::Upstream(_))
                ),
                "arguments={arguments}"
            );
        }
        // bridge 关:同名 function call 保持 function_call(其他客户端响应不改)。
        let resp = json_of(&chat_response_to_responses_with_bridge(chat, "kaya/m", false).unwrap());
        assert_eq!(resp["output"][0]["type"], "function_call");
    }

    /// SSE 回程(bridge 开):custom call 在流中途**不宣告**,正常完成时
    /// added / done 与 response.completed 携带同一个完整 custom item;
    /// 参数分片按 index 累积,不切半截 JSON。
    #[test]
    fn codex_stream_delivers_custom_call_only_on_completion() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = Vec::new();
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":"}}]}}]}),
            ))
            .unwrap(),
        );
        // 中途不得宣告 custom item。
        assert!(
            !String::from_utf8(out.clone())
                .unwrap()
                .contains("output_item.added"),
            "custom call 完成前不得宣告: {out:?}"
        );
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"\"*** Begin Patch\"}"}}]}}]}),
            ))
            .unwrap(),
        );
        // 明确的 `finish_reason:"tool_calls"` 是工具完成的正向终局信号;
        // 真实 [DONE] 只标识流结束,不覆盖缺终局。
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ))
            .unwrap(),
        );
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());

        let events = sse_events(&out);
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "response.created",
                "response.output_item.added",
                "response.output_item.done",
                "response.completed",
            ]
        );
        let item = json!({
            "type": "custom_tool_call",
            "id": "call_p1",
            "call_id": "call_p1",
            "name": "apply_patch",
            "input": "*** Begin Patch"
        });
        assert_eq!(events[1].1["item"], item, "added 携带完整 custom item");
        assert_eq!(events[2].1["item"], item, "done 与 added 是同一个 item");
        assert_eq!(events[3].1["response"]["output"][0], item);
        assert_eq!(events[3].1["response"]["status"], "completed");
        assert!(!conv.upstream_failed());
        assert!(conv.finish().unwrap().is_empty());
    }

    #[test]
    fn codex_stream_mixed_plain_and_patch_calls_keep_ids_indexes_and_delivery_boundary() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"call_plain","type":"function",
                     "function":{"name":"inspect","arguments":"{\"path\":"}},
                    {"index":1,"id":"call_patch","type":"function",
                     "function":{"name":"apply_patch","arguments":"{\"input\":"}}
                ]}}]}),
            ))
            .unwrap();
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"function":{"arguments":"\"fixture\"}"}},
                    {"index":1,"function":{"arguments":"\"*** Begin Patch\"}"}}
                ]}}]}),
            ))
            .unwrap(),
        );
        let before_terminal = String::from_utf8(out.clone()).unwrap();
        assert!(before_terminal.contains("response.function_call_arguments.delta"));
        assert!(before_terminal.contains("call_plain"));
        assert!(!before_terminal.contains("custom_tool_call"));
        assert!(!before_terminal.contains("call_patch"));
        out.extend(
            conv.push(&chat_chunk(json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]
            })))
            .unwrap(),
        );
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        let added: Vec<_> = events
            .iter()
            .filter(|(name, _)| name == "response.output_item.added")
            .map(|(_, payload)| payload)
            .collect();
        assert_eq!(added.len(), 2, "{events:?}");
        assert_eq!(added[0]["output_index"], 0);
        assert_eq!(added[0]["item"]["type"], "function_call");
        assert_eq!(added[0]["item"]["call_id"], "call_plain");
        assert_eq!(added[0]["item"]["name"], "inspect");
        assert_eq!(added[1]["output_index"], 1);
        assert_eq!(added[1]["item"]["type"], "custom_tool_call");
        assert_eq!(added[1]["item"]["call_id"], "call_patch");
        assert_eq!(added[1]["item"]["name"], "apply_patch");
        assert_eq!(added[1]["item"]["input"], "*** Begin Patch");
        let done: Vec<_> = events
            .iter()
            .filter(|(name, _)| name == "response.output_item.done")
            .map(|(_, payload)| payload)
            .collect();
        assert_eq!(done.len(), 2, "{events:?}");
        assert_eq!(done[0]["item"]["arguments"], "{\"path\":\"fixture\"}");
        let completed = events
            .iter()
            .find(|(name, _)| name == "response.completed")
            .expect("混合调用必须正常完成");
        assert_eq!(completed.1["response"]["output"][0], done[0]["item"]);
        assert_eq!(completed.1["response"]["output"][1], done[1]["item"]);
        assert!(!conv.upstream_failed());
    }

    /// SSE 回程(bridge 开):坏 wrapper / 无 call_id 的 custom call 不发
    /// 可执行 item,错误终帧不补成功。
    #[test]
    fn codex_stream_bad_wrapper_fails_without_tool_completion() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{}"}}]}}]}),
            ))
            .unwrap();
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        let names = event_names(&out);
        assert_eq!(
            names,
            ["response.created", "response.failed"],
            "坏 wrapper 以失败终帧收口: {out:?}"
        );
        assert!(conv.upstream_failed());
        assert!(!String::from_utf8(out).unwrap().contains("custom_tool_call"));
        assert!(conv.finish().unwrap().is_empty());
    }

    /// SSE 回程(bridge 开):参数是合法 `{input}` 包装也**必须**有明确的
    /// `finish_reason:"tool_calls"` 正向终局才可交付 custom item ——
    /// 干净 EOF(无终局)/ `length`(截断)/ `stop` / [DONE] 覆盖负向终局,
    /// 都不得产出任何 custom item 或 completed(不交付半成品 patch)。
    #[test]
    fn codex_stream_custom_call_requires_positive_tool_terminal() {
        // 干净 EOF:参数凑齐、上游直接断流(没有 [DONE]、没有 finish_reason)。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":\"x\"}"}}]}}]}),
            ))
            .unwrap();
        out.extend(conv.finish().unwrap());
        assert_eq!(
            event_names(&out),
            ["response.created", "response.failed"],
            "{out:?}"
        );
        assert!(!String::from_utf8(out).unwrap().contains("custom_tool_call"));

        // length(截断):参数凑齐但 finish_reason=length → 截断,不得交付。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":\"x\"}"}}]}}],
                 "finish_reason":"length"}),
            ))
            .unwrap();
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        assert_eq!(
            event_names(&out),
            ["response.created", "response.failed"],
            "{out:?}"
        );
        assert!(!String::from_utf8(out).unwrap().contains("custom_tool_call"));

        // stop 后 [DONE]:负向终局不被真实 [DONE] 覆盖。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":\"x\"}"}}]}}],
                 "finish_reason":"stop"}),
            ))
            .unwrap();
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        assert_eq!(
            event_names(&out),
            ["response.created", "response.failed"],
            "{out:?}"
        );
        assert!(!String::from_utf8(out).unwrap().contains("custom_tool_call"));
        assert!(conv.upstream_failed());
    }

    /// SSE 回程(bridge 开):同一流先后出现矛盾的显式终局(`length` 与
    /// `tool_calls`,任一先后顺序)都不可交付 custom item —— 正向
    /// `tool_calls` 不得覆盖已出现的负向终局,负向终局也不被后到的正向
    /// 信号改写;真实 [DONE] 收口与干净 EOF(`finish`)两种闭路都只发
    /// `response.failed`,绝不产出 custom item 或 `response.completed`。
    #[test]
    fn codex_stream_custom_call_rejects_conflicting_terminal_reasons() {
        for (first, second) in [("length", "tool_calls"), ("tool_calls", "length")] {
            for close_with_done in [true, false] {
                let mut conv = ChatSseToResponses::new("kaya/m".into());
                conv.set_apply_patch_bridge(true);
                let mut out = conv
                    .push(&chat_chunk(
                        json!({"choices":[{"index":0,"delta":{"tool_calls":[
                        {"index":0,"id":"call_p1","type":"function",
                         "function":{"name":"apply_patch","arguments":"{\"input\":\"fixture text\"}"}}]}}]}),
                    ))
                    .unwrap();
                out.extend(
                    conv.push(&chat_chunk(
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":first}]}),
                    ))
                    .unwrap(),
                );
                out.extend(
                    conv.push(&chat_chunk(
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":second}]}),
                    ))
                    .unwrap(),
                );
                if close_with_done {
                    out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
                } else {
                    out.extend(conv.finish().unwrap());
                }
                assert_eq!(
                    event_names(&out),
                    ["response.created", "response.failed"],
                    "order {first}->{second}, [DONE]={close_with_done}: {out:?}"
                );
                let text = String::from_utf8(out).unwrap();
                assert!(!text.contains("custom_tool_call"), "{first}->{second}");
                assert!(!text.contains("response.completed"), "{first}->{second}");
                assert!(conv.upstream_failed(), "{first}->{second}");
                // 终态幂等:再 finish 不得补成功终帧。
                assert!(conv.finish().unwrap().is_empty());
            }
        }

        // 正向对照:显式 `tool_calls` 终局之后,带 `finish_reason:null` 的
        // usage chunk 与无 choices 的纯 usage chunk 都不构成新证据,正常
        // completed。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":\"fixture text\"}"}}]}}]}),
            ))
            .unwrap();
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ))
            .unwrap(),
        );
        out.extend(
            conv.push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{},"finish_reason":null}],
                 "usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}),
            ))
            .unwrap(),
        );
        out.extend(
            conv.push(&chat_chunk(
                json!({"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}),
            ))
            .unwrap(),
        );
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.output_item.done",
                "response.completed"
            ]
        );
        assert!(!conv.upstream_failed());
    }

    /// 非流式回程(bridge 开):同样必须有明确 `finish_reason:"tool_calls"`
    /// 才交付 custom item;stop / length / 缺终局 → Upstream 错误,绝不
    /// 产出可执行 custom item 或假成功。
    #[test]
    fn codex_non_stream_custom_call_requires_tool_calls_finish_reason() {
        for finish_reason in ["\"stop\"", "\"length\"", "null"] {
            let chat = format!(
                r#"{{"id":"x","choices":[{{"index":0,"message":{{"role":"assistant","content":null,
                "tool_calls":[{{"id":"call_p1","type":"function",
                "function":{{"name":"apply_patch","arguments":"{{\"input\":\"x\"}}"}}}}]}},
                "finish_reason":{finish_reason}}}],"usage":{{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}}}"#
            );
            assert!(
                matches!(
                    chat_response_to_responses_with_bridge(chat.as_bytes(), "kaya/m", true),
                    Err(AdapterError::Upstream(_))
                ),
                "finish_reason={finish_reason}"
            );
        }
    }

    /// 严格 wrapper 反序列化:typed serde(`deny_unknown_fields` + 重复键
    /// 拒绝)—— 重复 `input` 键、非字符串 arguments 对象、空白 call_id
    /// 全部拒绝;Value 解析吞重复键的旧行为不得复活。
    #[test]
    fn codex_unwrap_rejects_duplicate_keys_object_arguments_and_blank_call_id() {
        // 重复 input 键(serde_json::Value 会静默取后者,typed serde 必须拒)。
        for arguments in ["{\"input\":\"a\",\"input\":\"b\"}"] {
            let chat = format!(
                r#"{{"id":"x","choices":[{{"index":0,"message":{{"role":"assistant","content":null,
                "tool_calls":[{{"id":"call_p1","type":"function",
                "function":{{"name":"apply_patch","arguments":{arguments:?}}}}}]}},
                "finish_reason":"tool_calls"}}],"usage":{{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}}}"#
            );
            assert!(
                matches!(
                    chat_response_to_responses_with_bridge(chat.as_bytes(), "kaya/m", true),
                    Err(AdapterError::Upstream(_))
                ),
                "arguments={arguments}"
            );
        }
        // arguments 给成 JSON 对象(非字符串)→ 拒绝,不得二次编码吞键。
        let chat = br#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":null,
          "tool_calls":[{"id":"call_p1","type":"function",
            "function":{"name":"apply_patch","arguments":{"input":"x"}}}]},
          "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        assert!(matches!(
            chat_response_to_responses_with_bridge(chat, "kaya/m", true),
            Err(AdapterError::Upstream(_))
        ));
        // 空白 call_id(空白不是有效身份)。
        let chat = br#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":null,
          "tool_calls":[{"id":"   ","type":"function",
            "function":{"name":"apply_patch","arguments":"{\"input\":\"x\"}"}}]},
          "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        assert!(matches!(
            chat_response_to_responses_with_bridge(chat, "kaya/m", true),
            Err(AdapterError::Upstream(_))
        ));
        // SSE:重复 input 键 + 明确 tool_calls 终局 → 错误终帧,无 custom item。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{\"input\":\"a\",\"input\":\"b\"}"}}]}}],
                 "finish_reason":"tool_calls"}),
            ))
            .unwrap();
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        assert_eq!(
            event_names(&out),
            ["response.created", "response.failed"],
            "{out:?}"
        );
        assert!(!String::from_utf8(out).unwrap().contains("custom_tool_call"));
    }

    /// 严格 wrapper 契约是**单键 JSON 对象**;serde 派生 struct 会顺带接受
    /// 位置数组形态(`["fixture text"]` 按序列赋给单字段),与契约冲突 —
    /// 非流式与 SSE 都必须拒绝,文字型对象保持可用。
    #[test]
    fn codex_unwrap_rejects_positional_array_form() {
        // 非流式:数组形态 → Upstream 错误,绝不交付可执行 custom item。
        let chat = br#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":null,
          "tool_calls":[{"id":"call_p1","type":"function",
            "function":{"name":"apply_patch","arguments":"[\"fixture text\"]"}}]},
          "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        assert!(matches!(
            chat_response_to_responses_with_bridge(chat, "kaya/m", true),
            Err(AdapterError::Upstream(_))
        ));
        // SSE:数组形态 + 明确 tool_calls 终局 → 错误终帧,无 custom item。
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.set_apply_patch_bridge(true);
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"[\"fixture text\"]"}}]}}],
                 "finish_reason":"tool_calls"}),
            ))
            .unwrap();
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        assert_eq!(
            event_names(&out),
            ["response.created", "response.failed"],
            "{out:?}"
        );
        assert!(!String::from_utf8(out).unwrap().contains("custom_tool_call"));
        // 文字型对象保持可用(正向对照,含前导空白)。
        let chat = br#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":null,
          "tool_calls":[{"id":"call_p1","type":"function",
            "function":{"name":"apply_patch","arguments":"  {\"input\":\"fixture text\"}"}}]},
          "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        let resp = json_of(&chat_response_to_responses_with_bridge(chat, "kaya/m", true).unwrap());
        assert_eq!(resp["output"][0]["type"], "custom_tool_call");
        assert_eq!(resp["output"][0]["input"], "fixture text");
    }

    /// bridge 关闭且给出工具终局时，允许供应商省略 [DONE]。
    #[test]
    fn normal_tool_calls_with_finish_reason_can_close_without_done() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
            ))
            .unwrap();
        out.extend(conv.finish().unwrap());
        assert_eq!(
            event_names(&out),
            [
                "response.created",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.completed"
            ]
        );
        assert!(!conv.upstream_failed());
    }

    /// bridge 关闭(非 Codex 或其他客户端):SSE 的 apply_patch function
    /// call 保持既有 function_call 行为,一个 added 宣告 + 参数 delta。
    #[test]
    fn codex_stream_disabled_bridge_keeps_function_call_behavior() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        let mut out = conv
            .push(&chat_chunk(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_p1","type":"function",
                 "function":{"name":"apply_patch","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
            ))
            .unwrap();
        out.extend(conv.push(b"data: [DONE]\n\n").unwrap());
        let events = sse_events(&out);
        assert_eq!(events[1].1["item"]["type"], "function_call");
        assert_eq!(events[1].1["item"]["name"], "apply_patch");
        // 参数 "{}" 照常发 function_call_arguments.delta(桥接关闭)。
        assert_eq!(events[2].0, "response.function_call_arguments.delta");
        assert_eq!(events[4].1["item"]["type"], "function_call");
        assert_eq!(events[4].1["item"]["arguments"], "{}");
        assert!(!conv.upstream_failed());
    }

    /// 通用入口不受 Codex 桥接影响:非 function 工具类型仍旧拒绝。
    #[test]
    fn generic_converter_still_rejects_custom_tool_types() {
        let body =
            br#"{"model":"m","input":"hi","tools":[{"type":"custom","name":"apply_patch"}]}"#;
        assert!(matches!(
            responses_request_to_chat(body),
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    /// total 缺失(部分上游只给两侧)→ 按两侧之和补。
    #[test]
    fn parsed_usage_fills_missing_total() {
        let mut conv = ChatSseToResponses::new("kaya/m".into());
        conv.push(&chat_chunk(json!({
            "choices": [],
            "usage": {"prompt_tokens": 4, "completion_tokens": 5}
        })))
        .unwrap();
        let u = conv.parsed_usage().expect("usage chunk 应产出用量");
        assert_eq!(u.prompt_tokens, Some(4));
        assert_eq!(u.completion_tokens, Some(5));
        assert_eq!(u.total_tokens, Some(9));
    }
}
