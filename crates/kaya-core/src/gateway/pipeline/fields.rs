//! 协议字段 walker(2026-10-26 Task 2,spec §5.2)。
//!
//! 旧的生产 walker(`walk_strings_keyed`)只把**相邻 key** 传给回调,数组
//! 元素直接丢 key —— 于是「工具调用入参」「工具结果」「协议元数据」
//! 三类字段在隐私动作上完全同形(一律按普通文本改写),把 `tool_call_id`
//! 里的手机号片段改掉、把函数入参 JSON 改坏。
//!
//! 本模块按**协议**遍历请求体,为每个字符串标量算出完整上下文:
//! - `json_path`:完整 JSON pointer(含数组下标),只进本地隐私明细;
//! - `content_kind`:散文 / 代码或工具载荷 / 工具结果 / 协议元数据 /
//!   内联媒体 / 未知;
//! - `role`:所在消息的 role;
//! - `media_type`:媒体字段的兄弟声明(供媒体校验消费,Task 3)。
//!
//! 未知字段一律标 `Unknown`(保持相对保守的旧档位语义),不因新增字段
//! 绕过 secret 检测。

use crate::gateway::schema::{SchemaContext, SchemaLinks};
use serde_json::Value;
use std::fmt::Write as _;

use crate::gateway::action::{ContentKind, FieldContext, MediaDeclarationIssue};
use crate::gateway::adapters::responses_to_chat::{
    codex_choice_target, parse_codex_namespace, CodexChoiceTarget,
};
use crate::gateway::pipeline::Protocol;

/// 字符串处理回调。返回 None 时保留现有字符串。
type TextFn<'a> = &'a mut dyn FnMut(&FieldContext, &str) -> Option<String>;

/// 按协议遍历请求体:每个字符串标量都带上字段上下文交给 `f`。
///
/// 非 JSON 输入原样返回(直通);重序列化后 key 排序归一(确定性变换)。
pub fn transform_body_with_context(
    protocol: Protocol,
    body: &[u8],
    f: &mut dyn FnMut(&FieldContext, &str) -> String,
) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<Value>(body) else {
        return body.to_vec();
    };
    transform_value_with_context(protocol, &mut v, &mut |ctx, text| Some(f(ctx, text)));
    serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec())
}

/// 复用调用方已解析的文档,避免校验、遍历与 model 重写反复解析。
pub(crate) fn transform_value_with_context(protocol: Protocol, value: &mut Value, f: TextFn<'_>) {
    let mut w = Walker::new();
    match protocol {
        Protocol::Anthropic => w.anthropic_root(value, f),
        Protocol::OpenAiChat | Protocol::BuiltinChat => w.chat_root(value, f),
        Protocol::OpenAiResponses => w.responses_root(value, f),
    }
}

/// 只为本请求实际声明的选择目标保留标识符。必须在遍历改写请求之前取证。
fn declared_tool_choice(root: &Value, protocol: Protocol) -> bool {
    let Some(tools) = root["tools"].as_array() else {
        return false;
    };
    let choice = &root["tool_choice"];
    match protocol {
        Protocol::Anthropic if choice["type"] == "tool" => choice["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .is_some_and(|name| tools.iter().any(|tool| tool["name"] == name)),
        Protocol::OpenAiChat | Protocol::BuiltinChat if choice["type"] == "function" => choice
            ["function"]["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .is_some_and(|name| {
                tools
                    .iter()
                    .any(|tool| tool["type"] == "function" && tool["function"]["name"] == name)
            }),
        Protocol::OpenAiResponses => declared_responses_tool(choice, tools),
        _ => false,
    }
}

fn declared_responses_tool(choice: &Value, tools: &[Value]) -> bool {
    let Some(kind @ ("function" | "custom")) = choice["type"].as_str() else {
        return false;
    };
    let Some(target) = choice
        .as_object()
        .and_then(|map| codex_choice_target(map).ok())
    else {
        return false;
    };
    let (name, namespace) = match target {
        CodexChoiceTarget::Default { name } => (name, None),
        CodexChoiceTarget::Namespaced { name, namespace } => (name, Some(namespace)),
    };
    if name.is_empty() {
        return false;
    }
    let matches = |tool: &Value| tool["type"] == kind && tool["name"] == name;
    tools.iter().any(|tool| {
        if kind == "function" && tool["type"] == "namespace" {
            tool["name"].is_string()
                && parse_codex_namespace(tool.get("name")).ok() == Some(namespace)
                && tool["tools"].as_array().is_some_and(|members| {
                    members.iter().any(|member| {
                        matches(member)
                            && parse_codex_namespace(member.get("namespace"))
                                .is_ok_and(|explicit| explicit.is_none() || explicit == namespace)
                    })
                })
        } else {
            matches(tool) && parse_codex_namespace(tool.get("namespace")).ok() == Some(namespace)
        }
    })
}

#[derive(Clone, Default)]
struct MediaDeclaration {
    media_type: Option<String>,
    issue: Option<MediaDeclarationIssue>,
}

impl MediaDeclaration {
    fn reject(&mut self, issue: MediaDeclarationIssue) {
        // 结构错误和已知声明冲突优先于未知格式，不随字段/来源顺序变化。
        if self.issue.is_none() || issue == MediaDeclarationIssue::Invalid {
            self.issue = Some(issue);
        }
    }

    fn add(&mut self, candidate: Option<String>) {
        let Some(candidate) = candidate.filter(|value| !value.trim().is_empty()) else {
            return;
        };
        if self
            .media_type
            .as_ref()
            .is_some_and(|current| !current.trim().eq_ignore_ascii_case(candidate.trim()))
        {
            self.reject(MediaDeclarationIssue::Invalid);
        }
        if self.media_type.is_none() {
            self.media_type = Some(candidate);
        }
    }

    fn merge(&mut self, other: Self) {
        if let Some(issue) = other.issue {
            self.reject(issue);
        }
        self.add(other.media_type);
    }
}

/// 遍历状态:协议 + 当前路径 + 当前 role + 当前内容类型 + 媒体声明。
struct Walker {
    path: String,
    path_offsets: Vec<usize>,
    role: Option<String>,
    kind: ContentKind,
    media: MediaDeclaration,
    allow_audio: bool,
}

impl Walker {
    fn new() -> Self {
        Self {
            path: String::new(),
            path_offsets: Vec::new(),
            role: None,
            kind: ContentKind::Unknown,
            media: MediaDeclaration::default(),
            allow_audio: false,
        }
    }

    // ── 通用骨架 ────────────────────────────────────────────────────────

    fn enter(&mut self, segment: &str) {
        self.path_offsets.push(self.path.len());
        self.path.push('/');
        // RFC 6901 每个分隔字符只转义一次，直接写入当前指针。
        let mut start = 0;
        for (offset, reserved) in segment.match_indices(['~', '/']) {
            self.path.push_str(&segment[start..offset]);
            self.path
                .push_str(if reserved == "~" { "~0" } else { "~1" });
            start = offset + reserved.len();
        }
        self.path.push_str(&segment[start..]);
    }

    fn enter_index(&mut self, index: usize) {
        self.path_offsets.push(self.path.len());
        write!(&mut self.path, "/{index}").expect("写入 String 不会失败");
    }

    fn leave(&mut self) {
        if let Some(offset) = self.path_offsets.pop() {
            self.path.truncate(offset);
        }
    }

    /// 当前字段上下文快照(与后续遍历的状态变化解耦)。
    fn context(&self) -> FieldContext {
        FieldContext {
            json_path: self.path.clone(),
            content_kind: self.kind,
            role: self.role.clone(),
            media_type: self.media.media_type.clone(),
            media_declaration_issue: self.media.issue,
            allow_audio: self.allow_audio,
        }
    }

    /// 在指定内容类型下遍历一个子树。
    fn walk_as(&mut self, kind: ContentKind, v: &mut Value, f: TextFn<'_>) {
        let saved = self.kind;
        self.kind = kind;
        self.walk_value(v, f);
        self.kind = saved;
    }

    /// 未知子树:保守按 `Unknown` 处理(旧档位语义)。
    fn walk_unknown(&mut self, v: &mut Value, f: TextFn<'_>) {
        self.walk_as(ContentKind::Unknown, v, f);
    }

    /// Schema 结构字符串与对象键保持一致，具名 secret 仍按元数据规则扫描。
    /// 非结构内容及错误类型沿用该载体原有的分类。
    fn walk_schema(&mut self, v: &mut Value, f: TextFn<'_>, fallback: ContentKind) {
        let links = SchemaLinks::collect(v);
        self.walk_schema_node(v, f, SchemaContext::Node, fallback, &links);
    }

    fn walk_schema_node(
        &mut self,
        v: &mut Value,
        f: TextFn<'_>,
        context: SchemaContext,
        fallback: ContentKind,
        links: &SchemaLinks,
    ) {
        match (context, v) {
            (SchemaContext::Unknown | SchemaContext::Business, v) => self.walk_as(fallback, v, f),
            (_, v @ Value::String(_)) => {
                let kind = if v.as_str().is_some_and(|text| links.contains(context, text)) {
                    ContentKind::ProtocolMetadata
                } else {
                    fallback
                };
                self.walk_as(kind, v, f);
            }
            (_, Value::Object(map)) => {
                for (key, item) in map.iter_mut() {
                    self.enter(key);
                    self.walk_schema_node(item, f, context.child(key), fallback, links);
                    self.leave();
                }
            }
            (_, Value::Array(items)) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.walk_schema_node(item, f, context.element(), fallback, links);
                    self.leave();
                }
            }
            (_, v) => self.walk_as(fallback, v, f),
        }
    }

    fn walk_output_schema(&mut self, v: &mut Value, path: &[&str], f: TextFn<'_>) {
        let Some((field, rest)) = path.split_first() else {
            self.walk_schema(v, f, ContentKind::Unknown);
            return;
        };
        let Some(map) = v.as_object_mut() else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if key == field {
                self.walk_output_schema(item, rest, f);
            } else {
                self.walk_unknown(item, f);
            }
            self.leave();
        }
    }

    fn walk_typed_format(&mut self, v: &mut Value, schema_path: &[&str], f: TextFn<'_>) {
        if v.get("type").and_then(Value::as_str) == Some("json_schema") {
            self.walk_output_schema(v, schema_path, f);
        } else {
            self.walk_unknown(v, f);
        }
    }

    /// Responses 的 `text` 与 Anthropic 的 `output_config` 共用 format 结构。
    fn walk_output_config(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Some(map) = v.as_object_mut() else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if key == "format" {
                self.walk_typed_format(item, &["schema"], f);
            } else {
                self.walk_unknown(item, f);
            }
            self.leave();
        }
    }

    /// opaque 豁免只适用于字符串标量及空值,错误结构仍扫描未知子树。
    fn opaque_scalar(&mut self, v: &mut Value, f: TextFn<'_>) {
        if !matches!(v, Value::String(_) | Value::Null) {
            self.walk_unknown(v, f);
        }
    }

    /// 机器标识只在字符串形态按元数据分类；具名密钥仍会被扫描。
    fn metadata_scalar(&mut self, v: &mut Value, f: TextFn<'_>) {
        if v.is_string() {
            self.walk_as(ContentKind::ProtocolMetadata, v, f);
        } else {
            self.walk_unknown(v, f);
        }
    }

    /// 精确媒体豁免只传给字符串叶；错误结构不向任意深度传播豁免。
    fn inline_media_scalar(&mut self, v: &mut Value, f: TextFn<'_>) {
        if v.is_string() {
            self.walk_as(ContentKind::InlineMedia, v, f);
        } else {
            self.walk_unknown(v, f);
        }
    }

    fn walk_value(&mut self, v: &mut Value, f: TextFn<'_>) {
        match v {
            Value::String(s) => {
                let ctx = self.context();
                if let Some(replacement) = f(&ctx, s) {
                    *s = replacement;
                }
            }
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.walk_value(item, f);
                    self.leave();
                }
            }
            Value::Object(map) => {
                for (key, item) in map.iter_mut() {
                    self.enter(key);
                    self.walk_value(item, f);
                    self.leave();
                }
            }
            _ => {}
        }
    }

    // ── Anthropic ───────────────────────────────────────────────────────

    /// 已匹配声明的工具选择身份按元数据扫描。附加字段和错误类型仍扫描。
    fn tool_choice(&mut self, v: &mut Value, f: TextFn<'_>, protocol: Protocol, legacy: bool) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let (identity, nested): (&[&str], bool) = match (protocol, legacy) {
            (Protocol::Anthropic, _) | (Protocol::OpenAiChat | Protocol::BuiltinChat, true) => {
                (&["name"], false)
            }
            (Protocol::OpenAiChat | Protocol::BuiltinChat, false) => (&[], true),
            (Protocol::OpenAiResponses, _) => (&["name", "namespace"], true),
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if identity.contains(&key.as_str()) {
                self.metadata_scalar(item, f);
            } else if nested && key == "function" {
                self.tool_choice_function(item, f, protocol == Protocol::OpenAiResponses);
            } else {
                self.walk_unknown(item, f);
            }
            self.leave();
        }
    }

    fn tool_choice_function(&mut self, v: &mut Value, f: TextFn<'_>, namespace: bool) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if item.is_string() && (key == "name" || (namespace && key == "namespace")) {
                self.walk_as(ContentKind::ProtocolMetadata, item, f);
            } else {
                self.walk_unknown(item, f);
            }
            self.leave();
        }
    }

    fn anthropic_root(&mut self, root: &mut Value, f: TextFn<'_>) {
        let declared_choice = declared_tool_choice(root, Protocol::Anthropic);
        let Value::Object(map) = root else {
            self.walk_unknown(root, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "system" => self.walk_as(ContentKind::Prose, item, f),
                "messages" => self.anthropic_messages(item, f),
                "metadata" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "tools" => self.anthropic_tools(item, f),
                "tool_choice" if declared_choice => {
                    self.tool_choice(item, f, Protocol::Anthropic, false)
                }
                "output_config" => self.walk_output_config(item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    /// Anthropic `tools[]`:`input_schema` 是工具定义的技术载荷(schema 里
    /// 的示例值不该被改写);`name` / `type` 是结构元数据。
    fn anthropic_tools(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Array(items) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            self.anthropic_tool_def(item, f);
            self.leave();
        }
    }

    fn anthropic_tool_def(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "name" | "type" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "input_schema" => self.walk_schema(item, f, ContentKind::CodeOrToolPayload),
                "description" => self.walk_as(ContentKind::CodeOrToolPayload, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    fn anthropic_messages(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Array(items) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            self.anthropic_message(item, f);
            self.leave();
        }
    }

    fn anthropic_message(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        // role 先取出来:对象键序不保证 role 在 content 之前。
        let role = map
            .get("role")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let saved_role = self.role.clone();
        self.role = role.clone();
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "role" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "content" => self.anthropic_content(item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
        self.role = saved_role;
    }

    /// `messages[].content`:字符串是散文;数组是内容块序列。
    fn anthropic_content(&mut self, v: &mut Value, f: TextFn<'_>) {
        match v {
            Value::String(_) => self.walk_as(ContentKind::Prose, v, f),
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.anthropic_block(item, f, ContentKind::Prose);
                    self.leave();
                }
            }
            _ => self.walk_unknown(v, f),
        }
    }

    /// Anthropic 内容块:`text` / `tool_use` / `tool_result` / 媒体块。
    ///
    /// `text_kind` 区分「消息里的文本块(散文)」与「工具结果里的文本块
    /// (工具结果)」—— 后者不是散文。
    fn anthropic_block(&mut self, v: &mut Value, f: TextFn<'_>, text_kind: ContentKind) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let btype = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let signed_thinking = btype == "thinking" && map.contains_key("signature");
        // 仅 assistant 消息的直接历史块享有正文保真；工具结果递归调用时
        // text_kind 为 ToolResult，同名业务对象也不会进入此分支。网关只
        // 识别协议形态，不验签；合格正文完全跳过脱敏和恢复引用登记。
        let opaque_thinking = signed_thinking
            && text_kind == ContentKind::Prose
            && self.role.as_deref() == Some("assistant")
            && map.get("thinking").is_some_and(Value::is_string)
            && map
                .get("signature")
                .and_then(Value::as_str)
                .is_some_and(|signature| !signature.trim().is_empty());
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match (btype.as_str(), key.as_str()) {
                ("text", "text") => self.walk_as(text_kind, item, f),
                ("thinking", "thinking") if opaque_thinking => self.opaque_scalar(item, f),
                ("thinking", "thinking") if signed_thinking => {
                    self.walk_as(ContentKind::SignedThinking, item, f)
                }
                ("thinking", "thinking") => self.walk_as(text_kind, item, f),
                ("thinking", "signature") | ("redacted_thinking", "data") => {
                    self.opaque_scalar(item, f)
                }
                ("tool_use", "input") | ("server_tool_use", "input") => {
                    self.walk_as(ContentKind::CodeOrToolPayload, item, f)
                }
                ("tool_result", "content") => self.anthropic_tool_result_content(item, f),
                ("image", "source") | ("document", "source") => {
                    self.anthropic_media_source(item, f)
                }
                (_, "type")
                | ("tool_use", "id")
                | ("tool_use", "name")
                | ("tool_result", "tool_use_id")
                | ("tool_result", "is_error") => {
                    self.walk_as(ContentKind::ProtocolMetadata, item, f)
                }
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    /// `tool_result.content`:字符串是工具结果;数组里的文本块仍是工具
    /// 结果(不是散文),媒体块照常走媒体路径。
    fn anthropic_tool_result_content(&mut self, v: &mut Value, f: TextFn<'_>) {
        match v {
            Value::String(_) => self.walk_as(ContentKind::ToolResult, v, f),
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.anthropic_block(item, f, ContentKind::ToolResult);
                    self.leave();
                }
            }
            _ => self.walk_as(ContentKind::ToolResult, v, f),
        }
    }

    /// Anthropic 媒体源:按 `source.type` 分流 —— `base64` 的 `data` 是精确
    /// 的图片 / 文档 carrier;`text` 的 `data` 是**文本原文**(非 base64,
    /// 按普通散文扫描,真实 secret 仍被处理);未知 type 保守走 Unknown
    /// (walk_unknown),不猜形态。
    fn anthropic_media_source(&mut self, v: &mut Value, f: TextFn<'_>) {
        let saved_media = self.media.clone();
        let saved_audio = self.allow_audio;
        self.media = media_type_of(v, false);
        self.allow_audio = false;
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            self.media = saved_media;
            self.allow_audio = saved_audio;
            return;
        };
        let stype = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "data" => match stype.as_str() {
                    "base64" => self.inline_media_scalar(item, f),
                    "text" => self.walk_as(ContentKind::Prose, item, f),
                    _ => self.walk_unknown(item, f),
                },
                "file_id" if stype == "file" => self.metadata_scalar(item, f),
                "media_type" | "type" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
        self.media = saved_media;
        self.allow_audio = saved_audio;
    }

    // ── OpenAI Chat ─────────────────────────────────────────────────────

    fn chat_root(&mut self, root: &mut Value, f: TextFn<'_>) {
        let declared_choice = declared_tool_choice(root, Protocol::OpenAiChat);
        let declared_legacy = root["function_call"]["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .is_some_and(|name| {
                root["functions"]
                    .as_array()
                    .is_some_and(|functions| functions.iter().any(|tool| tool["name"] == name))
            });
        let Value::Object(map) = root else {
            self.walk_unknown(root, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "model" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "messages" => self.chat_messages(item, f),
                "tools" => self.chat_tools(item, f, false),
                "functions" => self.chat_tools(item, f, true),
                "tool_choice" if declared_choice => {
                    self.tool_choice(item, f, Protocol::OpenAiChat, false)
                }
                "function_call" if declared_legacy => {
                    self.tool_choice(item, f, Protocol::OpenAiChat, true)
                }
                "response_format" => self.walk_typed_format(item, &["json_schema", "schema"], f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    /// Chat `tools[]`:工具定义是**技术载荷** —— schema 里的示例值不该被
    /// 改写(否则 agent 自己的工具定义被改坏)。`type` / `name` 是结构
    /// 元数据。
    fn chat_tools(&mut self, v: &mut Value, f: TextFn<'_>, legacy: bool) {
        let Value::Array(items) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            if legacy {
                self.chat_tool_function(item, f, true, ContentKind::Unknown);
            } else {
                self.chat_tool_def(item, f);
            }
            self.leave();
        }
    }

    fn chat_tool_def(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let is_function = map.get("type").and_then(Value::as_str) == Some("function");
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "type" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "function" => {
                    self.chat_tool_function(item, f, is_function, ContentKind::CodeOrToolPayload)
                }
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    fn chat_tool_function(
        &mut self,
        v: &mut Value,
        f: TextFn<'_>,
        is_function: bool,
        fallback: ContentKind,
    ) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "name" => self.metadata_scalar(item, f),
                "parameters" if is_function => self.walk_schema(item, f, fallback),
                "parameters" | "description" => self.walk_as(fallback, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    fn chat_messages(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Array(items) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            self.chat_message(item, f);
            self.leave();
        }
    }

    fn chat_message(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let role = map
            .get("role")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let saved_role = self.role.clone();
        self.role = role.clone();
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "role" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "content" => {
                    // tool / function(旧式功能调用回传)消息的 content 是
                    // 工具执行结果,不是散文。
                    if matches!(role.as_deref(), Some("tool") | Some("function")) {
                        self.chat_tool_content(item, f);
                    } else {
                        self.chat_content(item, f);
                    }
                }
                "tool_calls" => self.chat_tool_calls(item, f),
                "tool_call_id" | "name" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "function_call" => self.chat_function(item, f),
                "refusal" => self.walk_as(ContentKind::Prose, item, f),
                "audio" if role.as_deref() == Some("assistant") => self.chat_audio(item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
        self.role = saved_role;
    }

    /// assistant.audio.id 是前一轮音频响应的引用，其他成员保持未知字段扫描。
    fn chat_audio(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if key == "id" {
                self.metadata_scalar(item, f);
            } else {
                self.walk_unknown(item, f);
            }
            self.leave();
        }
    }

    /// 支持 image_url 的 Chat 工具结果复用消息图片的精确媒体路径。
    fn chat_tool_content(&mut self, content: &mut Value, f: TextFn<'_>) {
        let Value::Array(parts) = content else {
            self.walk_as(ContentKind::ToolResult, content, f);
            return;
        };
        for (index, part) in parts.iter_mut().enumerate() {
            self.enter_index(index);
            if part["type"] == "image_url" && part["image_url"].is_object() {
                self.chat_part(part, f);
            } else {
                self.walk_as(ContentKind::ToolResult, part, f);
            }
            self.leave();
        }
    }

    /// `messages[].content`:字符串是散文;数组是内容部件序列。
    fn chat_content(&mut self, v: &mut Value, f: TextFn<'_>) {
        match v {
            Value::String(_) => self.walk_as(ContentKind::Prose, v, f),
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.chat_part(item, f);
                    self.leave();
                }
            }
            _ => self.walk_unknown(v, f),
        }
    }

    /// Chat 内容部件:`text` / `image_url` / `input_audio` / `file`。
    fn chat_part(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let ptype = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match (ptype.as_str(), key.as_str()) {
                ("text", "text") => self.walk_as(ContentKind::Prose, item, f),
                ("image_url", "image_url") | ("input_audio", "input_audio") | ("file", "file") => {
                    self.chat_media(item, f, &ptype)
                }
                (_, "type") => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    /// Chat 媒体 carrier:`image_url.url` / `input_audio.data` /
    /// `file.file_data` 是精确媒体路径。
    fn chat_media(&mut self, v: &mut Value, f: TextFn<'_>, part_type: &str) {
        let allow_audio = part_type == "input_audio";
        let saved_media = self.media.clone();
        let saved_audio = self.allow_audio;
        self.media = media_type_of(v, allow_audio);
        self.allow_audio = allow_audio;
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            self.media = saved_media;
            self.allow_audio = saved_audio;
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match (part_type, key.as_str()) {
                ("image_url", "url") | ("input_audio", "data") | ("file", "file_data") => {
                    self.inline_media_scalar(item, f)
                }
                // `format` 只有在**音频载体**上才是协议元数据(它是音频声明
                // 来源);`file` / `image_url` 载体的 `format` 保持 Unknown
                // 语义(与本分支之前一致:形态 PII 照常令牌化)。
                (_, "format") if allow_audio => {
                    self.walk_as(ContentKind::ProtocolMetadata, item, f)
                }
                (_, "detail" | "type" | "file_id" | "filename") => {
                    self.walk_as(ContentKind::ProtocolMetadata, item, f)
                }
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
        self.media = saved_media;
        self.allow_audio = saved_audio;
    }

    fn chat_tool_calls(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Array(items) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            self.chat_tool_call(item, f);
            self.leave();
        }
    }

    fn chat_tool_call(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "id" | "type" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                "function" => self.chat_function(item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    /// `tool_calls[].function` 与旧式 `function_call`:`arguments` 是工具
    /// 载荷,`name` 是协议元数据。
    fn chat_function(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "arguments" => self.walk_as(ContentKind::CodeOrToolPayload, item, f),
                "name" => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    // ── OpenAI Responses ────────────────────────────────────────────────

    fn responses_root(&mut self, root: &mut Value, f: TextFn<'_>) {
        let declared_choice = declared_tool_choice(root, Protocol::OpenAiResponses);
        let Value::Object(map) = root else {
            self.walk_unknown(root, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match key.as_str() {
                "input" => self.responses_input(item, f),
                "instructions" => self.walk_as(ContentKind::Prose, item, f),
                "text" => self.walk_output_config(item, f),
                "tools" => self.responses_tools(item, f, None),
                "tool_choice" if declared_choice => {
                    self.tool_choice(item, f, Protocol::OpenAiResponses, false)
                }
                // 服务端历史引用的字符串 ID 在任何档位都逐字节保留。
                "previous_response_id" => self.opaque_scalar(item, f),
                "conversation" => self.responses_conversation(item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    /// conversation 对象只豁免字符串 id,不豁免额外字段或错误类型。
    fn responses_conversation(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.opaque_scalar(v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if key != "id" || !item.is_string() {
                self.walk_unknown(item, f);
            }
            self.leave();
        }
    }

    /// Responses `tools[]`:`parameters` 是工具定义的技术载荷;`name` /
    /// `type` 是结构元数据。
    fn responses_tools(&mut self, v: &mut Value, f: TextFn<'_>, namespace: Option<&str>) {
        let Value::Array(items) = v else {
            self.walk_unknown(v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            self.responses_tool_def(item, f, namespace);
            self.leave();
        }
    }

    fn responses_tool_def(&mut self, v: &mut Value, f: TextFn<'_>, namespace: Option<&str>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        if let Some(group) = namespace {
            let valid_name = map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty());
            let valid_namespace =
                parse_codex_namespace(map.get("namespace")).is_ok_and(|explicit| {
                    explicit.is_none() || (group != "functions" && explicit == Some(group))
                });
            if map.get("type").and_then(Value::as_str) != Some("function")
                || !valid_name
                || !valid_namespace
            {
                self.walk_unknown(v, f);
                return;
            }
        }
        let kind = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let group_name = if kind == "namespace" && namespace.is_none() {
            map.get("name").and_then(Value::as_str).map(str::to_owned)
        } else {
            None
        };
        let fallback = ContentKind::CodeOrToolPayload;
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match (kind.as_str(), key.as_str()) {
                ("function", "parameters") => self.walk_schema(item, f, fallback),
                ("namespace", "tools") if namespace.is_none() => {
                    if let Some(group) = group_name.as_deref() {
                        self.responses_tools(item, f, Some(group));
                    } else {
                        self.walk_unknown(item, f);
                    }
                }
                ("function", "name" | "namespace") => self.metadata_scalar(item, f),
                (_, "name" | "type") if namespace.is_none() => {
                    self.walk_as(ContentKind::ProtocolMetadata, item, f);
                }
                (_, "parameters" | "description") => self.walk_as(fallback, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
    }

    fn responses_input(&mut self, v: &mut Value, f: TextFn<'_>) {
        match v {
            Value::String(_) => self.walk_as(ContentKind::Prose, v, f),
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.responses_item(item, f);
                    self.leave();
                }
            }
            _ => self.walk_unknown(v, f),
        }
    }

    /// Responses 的 input 项:message / function_call / function_call_output /
    /// reasoning / 媒体项。
    fn responses_item(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let itype = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let is_agent_message = itype == "agent_message"
            && map.get("author").is_some_and(Value::is_string)
            && map.get("recipient").is_some_and(Value::is_string);
        let is_tool_output = matches!(
            itype.as_str(),
            "function_call_output" | "custom_tool_call_output"
        ) && map.get("call_id").is_some_and(Value::is_string);
        let is_function_call = itype == "function_call"
            && map.get("name").is_some_and(Value::is_string)
            && map.get("call_id").is_some_and(Value::is_string)
            && map.get("arguments").is_some_and(Value::is_string);
        let declared_media = media_type_of_map(map, itype == "input_audio");
        let saved_media = self.media.clone();
        let saved_audio = self.allow_audio;
        self.media = declared_media;
        self.allow_audio = itype == "input_audio";
        let role = map
            .get("role")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let saved_role = self.role.clone();
        // 每个 input item **独立**:不带 role 的 item 不继承上一项的 role
        // (否则同一请求里「用户消息 → 工具调用」两行的 role 会串)。
        self.role = role.clone();
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match (itype.as_str(), key.as_str()) {
                ("reasoning", "encrypted_content")
                | ("reasoning", "id")
                | ("context_compaction", "encrypted_content" | "id")
                | ("compaction", "encrypted_content" | "id" | "created_by") => {
                    self.opaque_scalar(item, f)
                }
                ("function_call", "arguments") | ("custom_tool_call", "input") => {
                    self.walk_as(ContentKind::CodeOrToolPayload, item, f)
                }
                ("function_call", "encrypted_function_args")
                    if is_function_call
                        && item
                            .as_array()
                            .is_some_and(|items| items.iter().all(Value::is_string)) =>
                {
                    self.walk_as(ContentKind::ProtocolMetadata, item, f)
                }
                ("function_call_output", "output") | ("custom_tool_call_output", "output") => {
                    self.responses_tool_output(item, is_tool_output, f)
                }
                ("function_call", "name")
                | ("custom_tool_call", "name")
                | (_, "id")
                | (_, "call_id")
                | (_, "type")
                | (_, "role") => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                ("input_image", "image_url")
                | ("input_file", "file_data")
                | ("input_audio", "audio_data") => self.responses_media(item, f, &itype),
                ("input_image", "file_id") => self.metadata_scalar(item, f),
                (_, "content") => self.responses_item_content(item, is_agent_message, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
        self.role = saved_role;
        self.media = saved_media;
        self.allow_audio = saved_audio;
    }

    /// Responses 消息项的 `content`:字符串是散文;数组是内容部件。
    fn responses_item_content(&mut self, v: &mut Value, is_agent_message: bool, f: TextFn<'_>) {
        match v {
            Value::String(_) => self.walk_as(ContentKind::Prose, v, f),
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    self.enter_index(idx);
                    self.responses_part(item, is_agent_message, f);
                    self.leave();
                }
            }
            _ => self.walk_unknown(v, f),
        }
    }

    /// 工具输出的数组按内容部件分派:图片 / 文件 / 音频复用精确媒体路径,
    /// 文本、未知部件及异常结构保持 ToolResult 语义。
    fn responses_tool_output(&mut self, v: &mut Value, is_tool_output: bool, f: TextFn<'_>) {
        let Value::Array(items) = v else {
            self.walk_as(ContentKind::ToolResult, v, f);
            return;
        };
        for (idx, item) in items.iter_mut().enumerate() {
            self.enter_index(idx);
            let is_media = item
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "input_image" | "input_file" | "input_audio"));
            if is_tool_output
                && item.get("type").and_then(Value::as_str) == Some("encrypted_content")
            {
                self.responses_encrypted_tool_part(item, f);
            } else if is_media {
                self.responses_part(item, false, f);
            } else {
                self.walk_as(ContentKind::ToolResult, item, f);
            }
            self.leave();
        }
    }

    /// 工具输出的密文只保留该精确字符串叶，其余字段仍作工具结果扫描。
    fn responses_encrypted_tool_part(&mut self, v: &mut Value, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_as(ContentKind::ToolResult, v, f);
            return;
        };
        for (key, item) in map.iter_mut() {
            self.enter(key);
            if key == "encrypted_content" {
                self.opaque_scalar(item, f);
            } else {
                self.walk_as(ContentKind::ToolResult, item, f);
            }
            self.leave();
        }
    }

    /// Responses 内容部件，包括 `agent_message` 携带的跨 Agent 密文。
    fn responses_part(&mut self, v: &mut Value, is_agent_message: bool, f: TextFn<'_>) {
        let Value::Object(map) = v else {
            self.walk_unknown(v, f);
            return;
        };
        let saved_media = self.media.clone();
        let saved_audio = self.allow_audio;
        let ptype = map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.allow_audio = ptype == "input_audio";
        self.media = media_type_of_map(map, self.allow_audio);
        for (key, item) in map.iter_mut() {
            self.enter(key);
            match (ptype.as_str(), key.as_str()) {
                ("input_text", "text") | ("output_text", "text") => {
                    self.walk_as(ContentKind::Prose, item, f)
                }
                ("encrypted_content", "encrypted_content") if is_agent_message => {
                    self.opaque_scalar(item, f)
                }
                ("input_image", "image_url")
                | ("input_file", "file_data")
                | ("input_audio", "audio_data") => self.responses_media(item, f, &ptype),
                ("input_image", "file_id") => self.metadata_scalar(item, f),
                ("input_image", "detail")
                | ("input_file", "filename")
                | ("input_file", "file_id")
                | ("input_audio", "format")
                | (_, "type") => self.walk_as(ContentKind::ProtocolMetadata, item, f),
                _ => self.walk_unknown(item, f),
            }
            self.leave();
        }
        self.media = saved_media;
        self.allow_audio = saved_audio;
    }

    fn responses_media(&mut self, v: &mut Value, f: TextFn<'_>, part_type: &str) {
        let saved_media = self.media.clone();
        self.media.merge(media_type_of(v, self.allow_audio));
        if v.is_string() {
            // **字符串形态才是真实 wire**:`input_image.image_url` /
            // `input_file.file_data` 就是字符串(data URL 或裸 base64)。
            self.inline_media_scalar(v, f);
        } else if let Value::Object(map) = v {
            for (key, item) in map.iter_mut() {
                self.enter(key);
                match (part_type, key.as_str()) {
                    ("input_image", "url" | "data")
                    | ("input_file", "file_data" | "data")
                    | ("input_audio", "audio_data" | "data") => self.inline_media_scalar(item, f),
                    // `format` 只有在**音频载体**上才是协议元数据(它是音频
                    // 声明来源);嵌套的 `input_image` / `input_file` 载体保持
                    // Unknown 语义(与本分支之前一致:形态 PII 照常令牌化)。
                    (_, "format") if self.allow_audio => {
                        self.walk_as(ContentKind::ProtocolMetadata, item, f)
                    }
                    (_, "detail" | "type" | "filename" | "file_id") => {
                        self.walk_as(ContentKind::ProtocolMetadata, item, f)
                    }
                    _ => self.walk_unknown(item, f),
                }
                self.leave();
            }
        } else {
            self.walk_unknown(v, f);
        }
        self.media = saved_media;
    }
}

/// 媒体声明:对象里的 `media_type` / 音频 `format`,或 data URL 前缀里的 mime。
/// 声明仅供媒体校验比对「声明 vs 载荷」,不据此直接放宽任何豁免。
fn media_type_of(v: &Value, allow_audio: bool) -> MediaDeclaration {
    match v {
        Value::String(s) => {
            let mut declaration = MediaDeclaration::default();
            declaration.add(mime_from_data_url(s));
            declaration
        }
        Value::Object(map) => media_type_of_map(map, allow_audio),
        _ => MediaDeclaration::default(),
    }
}

fn media_type_of_map(map: &serde_json::Map<String, Value>, allow_audio: bool) -> MediaDeclaration {
    let mut declaration = MediaDeclaration::default();
    if let Some(value) = map.get("media_type") {
        match value.as_str().filter(|s| !s.trim().is_empty()) {
            Some(mime) => declaration.add(Some(mime.to_string())),
            None => declaration.reject(MediaDeclarationIssue::Invalid),
        }
    }
    // data URL 的 MIME 在精确字符串叶处校验，额外业务 url 不作声明。
    if allow_audio {
        if let Some(value) = map.get("format") {
            match value
                .as_str()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("wav") => declaration.add(Some("audio/wav".to_string())),
                Some("mp3") => declaration.add(Some("audio/mpeg".to_string())),
                Some("") | None => declaration.reject(MediaDeclarationIssue::Invalid),
                _ => declaration.reject(MediaDeclarationIssue::Unsupported),
            }
        }
    }
    declaration
}

/// data URL 前缀里的 mime(`data:image/png;base64,…` → `image/png`)。
/// scheme 大小写不敏感(RFC 2397),与 `media.rs` 的解析同口径。
fn mime_from_data_url(s: &str) -> Option<String> {
    let head = s.get(..5)?;
    if !head.eq_ignore_ascii_case("data:") {
        return None;
    }
    // 逗号开始就是载荷；没有分号的畸形 data URL 不能把整段载荷复制成 MIME。
    let rest = &s[5..];
    let delimiter = rest.find([';', ','])?;
    if rest.as_bytes()[delimiter] != b';' {
        return None;
    }
    let mime = &rest[..delimiter];
    if mime.is_empty() {
        None
    } else {
        Some(mime.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tokenize::{HitAction, Tokenizer};
    use crate::llm::scrub::ScrubLevel;

    const PHONE: &str = "13800138000";
    const KEY: &str = "sk-yEKuO27EB5XXuCbI";

    #[test]
    fn responses_namespace_function_schema_uses_tool_payload_policy() {
        let body = serde_json::json!({
            "model": "kaya/m_1", "input": "hello", "tools": [
                {"type": "function", "name": "top", "parameters": {
                    "type": "object", "properties": {"phone": {"type": "string", "default": PHONE}}
                }},
                {"type": "namespace", "name": "demo", "tools": [
                    {"type": "function", "name": "inner", "description": PHONE, "parameters": {
                        "type": "object", "properties": {
                            "phone": {"type": "string", "default": PHONE},
                            "secret": {"type": "string", "default": KEY}
                        }
                    }},
                    {"type": "future_tool", "name": "other", "description": PHONE},
                    {"type": "function", "name": "", "description": PHONE},
                    {"type": "function", "name": "mismatch", "namespace": "other", "description": PHONE}
                ]},
                {"type": "namespace", "name": 42, "tools": [
                    {"type": "function", "name": "inner", "description": PHONE}
                ]}
            ]
        });
        let (out, hits) = run(Protocol::OpenAiResponses, &body.to_string());
        let path = "/tools/1/tools/0/parameters/properties/phone/default";
        assert_eq!(out.pointer(path).and_then(Value::as_str), Some(PHONE));
        assert_eq!(out["tools"][1]["tools"][0]["description"], PHONE);
        assert_eq!(
            out["tools"][0]["parameters"]["properties"]["phone"]["default"],
            PHONE
        );
        assert_ne!(
            out["tools"][1]["tools"][0]["parameters"]["properties"]["secret"]["default"],
            KEY
        );
        assert!(hits.iter().any(|h| h.context.json_path == path
            && h.action == HitAction::Warned
            && h.context.content_kind == ContentKind::CodeOrToolPayload));
        for path in [
            "/tools/1/tools/1/description",
            "/tools/1/tools/2/description",
            "/tools/1/tools/3/description",
            "/tools/2/tools/0/description",
        ] {
            assert_ne!(
                out.pointer(path).and_then(Value::as_str),
                Some(PHONE),
                "{path}"
            );
            assert!(
                hits.iter().any(|h| h.context.json_path == path
                    && h.action == HitAction::Tokenized
                    && h.context.content_kind == ContentKind::Unknown),
                "{path}"
            );
        }
    }

    #[test]
    fn malformed_data_url_does_not_treat_payload_as_mime() {
        let malformed = format!("data:image/png,{}", "A".repeat(1024 * 1024));
        assert!(mime_from_data_url(&malformed).is_none());
        assert_eq!(
            mime_from_data_url("DATA:image/png;BASE64,AAAA"),
            Some("image/png".into())
        );
    }

    /// 走**生产 walker** 记录每个字符串的字段上下文(不复制动作矩阵)。
    fn contexts(protocol: Protocol, body: &str) -> Vec<(String, FieldContext)> {
        let mut out: Vec<(String, FieldContext)> = Vec::new();
        let _ = crate::gateway::pipeline::fields::transform_body_with_context(
            protocol,
            body.as_bytes(),
            &mut |ctx, s| {
                out.push((s.to_string(), ctx.clone()));
                s.to_string()
            },
        );
        out
    }

    /// 跑一遍生产入口(before_request),返回(变换后 body, 命中表)。
    fn run(
        protocol: Protocol,
        body: &str,
    ) -> (serde_json::Value, Vec<crate::gateway::tokenize::TokenHit>) {
        run_at_level(protocol, body, ScrubLevel::Balanced)
    }

    fn run_at_level(
        protocol: Protocol,
        body: &str,
        level: ScrubLevel,
    ) -> (serde_json::Value, Vec<crate::gateway::tokenize::TokenHit>) {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let crate::gateway::pipeline::BeforeRequestReport {
            body: out, hits, ..
        } = crate::gateway::pipeline::before_request(body.as_bytes(), &mut t, level, "m", protocol)
            .expect("令牌化不应失败");
        (serde_json::from_slice(&out).expect("输出仍是 JSON"), hits)
    }

    #[test]
    fn root_tool_choice_identity_is_metadata_but_other_fields_are_scanned() {
        let secret = "sk-proj-ABCDEFGHIJKLMNOPQRSTUVWXYZ123456";
        for (protocol, mut body, paths) in [
            (
                Protocol::Anthropic,
                serde_json::json!({"model":"m", "tools":[{"name":PHONE,"input_schema":{"type":"object"}}], "tool_choice":{"type":"tool","name":PHONE,"extra":{"name":PHONE}}}),
                vec!["/tool_choice/name", "/tools/0/name"],
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({"model":"m", "tools":[{"type":"function","function":{"name":PHONE}}], "functions":[{"name":PHONE,"parameters":{"type":"object"}}], "tool_choice":{"type":"function","function":{"name":PHONE,"extra":{"name":PHONE}},"extra":{"name":PHONE}}, "function_call":{"name":PHONE,"extra":{"name":PHONE}}}),
                vec![
                    "/tool_choice/function/name",
                    "/tools/0/function/name",
                    "/function_call/name",
                    "/functions/0/name",
                ],
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({"model":"m", "tools":[{"type":"namespace","name":PHONE,"tools":[{"type":"function","name":PHONE}]}], "tool_choice":{"type":"function","name":PHONE,"namespace":PHONE,"function":{"name":PHONE,"namespace":PHONE,"extra":{"name":PHONE}},"extra":{"name":PHONE}}}),
                vec![
                    "/tool_choice/name",
                    "/tool_choice/namespace",
                    "/tool_choice/function/name",
                    "/tool_choice/function/namespace",
                    "/tools/0/name",
                    "/tools/0/tools/0/name",
                ],
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({"model":"m", "tools":[{"type":"custom","name":PHONE}],"tool_choice":{"type":"custom","name":PHONE,"extra":{"name":PHONE}}}),
                vec!["/tool_choice/name", "/tools/0/name"],
            ),
        ] {
            let (out, _) = run_at_level(protocol, &body.to_string(), ScrubLevel::Strict);
            for path in &paths {
                assert_eq!(
                    out.pointer(path).and_then(Value::as_str),
                    Some(PHONE),
                    "{protocol:?}: {path}"
                );
            }
            assert_ne!(
                out.pointer("/tool_choice/extra/name")
                    .and_then(Value::as_str),
                Some(PHONE)
            );
            let entropy = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
            for path in &paths {
                *body.pointer_mut(path).unwrap() = Value::String(entropy.to_owned());
            }
            let (out, _) = run_at_level(protocol, &body.to_string(), ScrubLevel::Strict);
            for path in &paths {
                assert_eq!(out.pointer(path).and_then(Value::as_str), Some(entropy));
            }
            for path in &paths {
                *body.pointer_mut(path).unwrap() = Value::String(secret.to_owned());
            }
            let (out, _) = run_at_level(protocol, &body.to_string(), ScrubLevel::Strict);
            for path in &paths {
                assert_ne!(
                    out.pointer(path).and_then(Value::as_str),
                    Some(secret),
                    "具名 secret 仍要扫描: {path}"
                );
            }
        }
        let body = serde_json::json!({"model":"m", "tool_choice":{"type":"unknown","name":PHONE,"function":{"name":PHONE}}});
        let (out, _) = run_at_level(
            Protocol::OpenAiResponses,
            &body.to_string(),
            ScrubLevel::Strict,
        );
        assert_ne!(out["tool_choice"]["name"], PHONE);
        assert_ne!(out["tool_choice"]["function"]["name"], PHONE);
    }

    #[test]
    fn tool_choice_without_matching_declaration_keeps_text_protection() {
        for (protocol, body, path) in [
            (
                Protocol::Anthropic,
                serde_json::json!({"tool_choice":{"type":"tool","name":PHONE}}),
                "/tool_choice/name",
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({
                    "tools":[{"type":"function","function":{"name":"declared"}}],
                    "tool_choice":{"type":"function","function":{"name":PHONE}}
                }),
                "/tool_choice/function/name",
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({
                    "tools":[{"type":"function","name":PHONE}],
                    "tool_choice":{"type":"function","namespace":"undeclared","name":PHONE}
                }),
                "/tool_choice/name",
            ),
        ] {
            let (out, _) = run_at_level(protocol, &body.to_string(), ScrubLevel::Strict);
            assert_ne!(out.pointer(path).and_then(Value::as_str), Some(PHONE));
        }
    }

    #[test]
    fn chat_assistant_audio_reference_is_metadata_but_nearby_secrets_are_scanned() {
        let id = "audio_aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let body = serde_json::json!({"messages": [
            {"role": "assistant", "audio": {"id": id, "extra": KEY}, "content": KEY},
            {"role": "user", "audio": {"id": id}},
            {"role": "assistant", "audio": {"id": KEY}}
        ]});
        let (out, _) = run_at_level(Protocol::OpenAiChat, &body.to_string(), ScrubLevel::Strict);
        assert_eq!(out["messages"][0]["audio"]["id"], id);
        assert_ne!(out["messages"][0]["audio"]["extra"], KEY);
        assert_ne!(out["messages"][0]["content"], KEY);
        assert_ne!(out["messages"][1]["audio"]["id"], id);
        assert_ne!(out["messages"][2]["audio"]["id"], KEY);

        let malformed =
            serde_json::json!({"messages": [{"role":"assistant", "audio":{"id":{"x":KEY}}}]});
        let (out, _) = run_at_level(
            Protocol::OpenAiChat,
            &malformed.to_string(),
            ScrubLevel::Strict,
        );
        assert_ne!(out["messages"][0]["audio"]["id"]["x"], KEY);
    }

    #[test]
    fn anthropic_file_source_reference_is_metadata_but_nearby_secrets_are_scanned() {
        let id = "file_aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let body = serde_json::json!({"messages": [{"role":"user", "content":[
            {"type":"image", "source":{"type":"file", "file_id":id, "extra":KEY}},
            {"type":"document", "source":{"type":"file", "file_id":id}},
            {"type":"text", "text":KEY},
            {"type":"image", "source":{"type":"unknown", "file_id":id}},
            {"type":"image", "source":{"type":"file", "file_id":KEY}}
        ]}]});
        let (out, _) = run_at_level(Protocol::Anthropic, &body.to_string(), ScrubLevel::Strict);
        assert_eq!(out["messages"][0]["content"][0]["source"]["file_id"], id);
        assert_eq!(out["messages"][0]["content"][1]["source"]["file_id"], id);
        assert_ne!(out["messages"][0]["content"][0]["source"]["extra"], KEY);
        assert_ne!(out["messages"][0]["content"][2]["text"], KEY);
        assert_ne!(out["messages"][0]["content"][3]["source"]["file_id"], id);
        assert_ne!(out["messages"][0]["content"][4]["source"]["file_id"], KEY);
        let malformed = serde_json::json!({"messages":[{"role":"user","content":[{"type":"image","source":{"type":"file","file_id":{"x":KEY}}}]}]});
        let (out, _) = run_at_level(
            Protocol::Anthropic,
            &malformed.to_string(),
            ScrubLevel::Strict,
        );
        assert_ne!(
            out["messages"][0]["content"][0]["source"]["file_id"]["x"],
            KEY
        );
    }

    #[test]
    fn responses_input_image_file_id_is_metadata_but_other_values_are_scanned() {
        let id = "file_aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let body = serde_json::json!({"input": [
            {"role":"user", "content":[
                {"type":"input_image", "file_id":id, "extra":KEY},
                {"type":"input_image", "file_id":KEY},
                {"type":"input_image", "file_id":{"x":id}},
                {"type":"other", "file_id":id}
            ]},
            {"type":"function_call_output", "call_id":"call_1", "output":[
                {"type":"input_image", "file_id":id}
            ]},
            {"type":"input_image", "file_id":id}
        ]});
        let (out, _) = run_at_level(
            Protocol::OpenAiResponses,
            &body.to_string(),
            ScrubLevel::Strict,
        );
        assert_eq!(out["input"][0]["content"][0]["file_id"], id);
        assert_ne!(out["input"][0]["content"][0]["extra"], KEY);
        assert_ne!(out["input"][0]["content"][1]["file_id"], KEY);
        assert_ne!(out["input"][0]["content"][2]["file_id"]["x"], id);
        assert_ne!(out["input"][0]["content"][3]["file_id"], id);
        assert_eq!(out["input"][1]["output"][0]["file_id"], id);
        assert_eq!(out["input"][2]["file_id"], id);
    }

    #[test]
    fn responses_tool_output_encrypted_part_is_opaque_only_in_valid_envelope() {
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let body = serde_json::json!({"input":[
                {"type":"function_call_output", "call_id":"call_1", "output":[{"type":"encrypted_content", "encrypted_content":KEY, "extra":KEY}, {"type":"input_text", "text":KEY}]},
                {"type":"custom_tool_call_output", "call_id":"call_2", "output":[{"type":"encrypted_content", "encrypted_content":KEY}]},
                {"type":"function_call_output", "output":[{"type":"encrypted_content", "encrypted_content":KEY}]},
                {"type":"function_call_output", "call_id":"call_3", "output":[{"type":"encrypted_content", "encrypted_content":{"x":KEY}}]},
                {"type":"function_call_output", "call_id":"call_4", "output":[{"type":"other", "encrypted_content":KEY}]}
            ]});
            let (out, _) = run_at_level(Protocol::OpenAiResponses, &body.to_string(), level);
            assert_eq!(
                out["input"][0]["output"][0]["encrypted_content"], KEY,
                "{level:?}"
            );
            assert_eq!(
                out["input"][1]["output"][0]["encrypted_content"], KEY,
                "{level:?}"
            );
            assert_ne!(out["input"][0]["output"][0]["extra"], KEY, "{level:?}");
            assert_ne!(out["input"][0]["output"][1]["text"], KEY, "{level:?}");
            assert_ne!(
                out["input"][2]["output"][0]["encrypted_content"], KEY,
                "{level:?}"
            );
            assert_ne!(
                out["input"][3]["output"][0]["encrypted_content"]["x"], KEY,
                "{level:?}"
            );
            assert_ne!(
                out["input"][4]["output"][0]["encrypted_content"], KEY,
                "{level:?}"
            );
        }
    }

    #[test]
    fn responses_encrypted_function_arg_names_are_metadata_only_in_valid_arrays() {
        let name = "arg_aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let body = serde_json::json!({"input":[
            {"type":"function_call", "name":"example", "call_id":"call_1", "arguments":KEY, "encrypted_function_args":[name, KEY]},
            {"type":"function_call", "name":"example", "call_id":"call_2", "arguments":"{}", "encrypted_function_args":[name, {"x":KEY}]},
            {"type":"other", "encrypted_function_args":[name]},
            {"type":"function_call", "encrypted_function_args":[name]}
        ]});
        let (out, _) = run_at_level(
            Protocol::OpenAiResponses,
            &body.to_string(),
            ScrubLevel::Strict,
        );
        assert_eq!(out["input"][0]["encrypted_function_args"][0], name);
        assert_ne!(out["input"][0]["encrypted_function_args"][1], KEY);
        assert_ne!(out["input"][0]["arguments"], KEY);
        assert_ne!(out["input"][1]["encrypted_function_args"][0], name);
        assert_ne!(out["input"][1]["encrypted_function_args"][1]["x"], KEY);
        assert_ne!(out["input"][2]["encrypted_function_args"][0], name);
        assert_ne!(out["input"][3]["encrypted_function_args"][0], name);
    }

    #[test]
    fn chat_tool_image_path_uses_the_same_privacy_checks_as_user_images() {
        let fields = contexts(
            Protocol::OpenAiChat,
            r#"{"messages":[{"role":"tool","content":[
            {"type":"text","text":"tool text"},
            {"type":"image_url","image_url":{"url":"https://example.com/a.png"}}
        ]}]}"#,
        );
        let kind = |text| {
            fields
                .iter()
                .find(|(value, _)| value == text)
                .unwrap()
                .1
                .content_kind
        };
        assert_eq!(kind("tool text"), ContentKind::ToolResult);
        assert_eq!(kind("https://example.com/a.png"), ContentKind::InlineMedia);
    }

    /// Chat 协议三段式(brief Step 1 夹具):
    /// - 散文里的手机号 → 令牌化;
    /// - `tool_call_id` / `id` → 协议元数据,不改写;
    /// - 工具入参与工具结果里的手机号 → 只观察(Warned),不改写;
    /// - 同样位置上的具名 secret → 仍令牌化。
    #[test]
    fn chat_protocol_field_matrix() {
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[
  {{"role":"user","content":"手机 {PHONE}"}},
  {{"role":"assistant","tool_calls":[{{"id":"call_{PHONE}abcdefgh",
    "function":{{"name":"lookup","arguments":"{{\"phone\":\"{PHONE}\"}}"}}}}]}},
  {{"role":"tool","tool_call_id":"call_{PHONE}abcdefgh","content":"{PHONE}"}}
]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        // 散文:手机号被令牌化
        let prose = v["messages"][0]["content"].as_str().unwrap();
        assert!(!prose.contains(PHONE), "散文手机号必须令牌化: {prose}");
        // 协议元数据:tool_call_id / id 不改写
        assert_eq!(
            v["messages"][1]["tool_calls"][0]["id"].as_str().unwrap(),
            format!("call_{PHONE}abcdefgh")
        );
        assert_eq!(
            v["messages"][2]["tool_call_id"].as_str().unwrap(),
            format!("call_{PHONE}abcdefgh")
        );
        // 工具载荷 / 工具结果:只观察,不改写
        assert_eq!(
            v["messages"][1]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
            format!("{{\"phone\":\"{PHONE}\"}}")
        );
        assert_eq!(
            v["messages"][2]["content"].as_str().unwrap(),
            PHONE,
            "工具结果里的手机号只观察不改写"
        );
        // 命中表:散文一条 Tokenized,技术字段两条 Warned
        let prose_hits: Vec<_> = hits
            .iter()
            .filter(|h| h.context.content_kind == ContentKind::Prose)
            .collect();
        assert_eq!(prose_hits.len(), 1, "{hits:?}");
        assert_eq!(prose_hits[0].action, HitAction::Tokenized);
        assert_eq!(prose_hits[0].context.json_path, "/messages/0/content");
        assert_eq!(prose_hits[0].context.role.as_deref(), Some("user"));
        let payload_hits: Vec<_> = hits
            .iter()
            .filter(|h| h.context.content_kind == ContentKind::CodeOrToolPayload)
            .collect();
        assert_eq!(payload_hits.len(), 1, "{hits:?}");
        assert_eq!(payload_hits[0].action, HitAction::Warned);
        assert_eq!(
            payload_hits[0].context.json_path,
            "/messages/1/tool_calls/0/function/arguments"
        );
        let result_hits: Vec<_> = hits
            .iter()
            .filter(|h| h.context.content_kind == ContentKind::ToolResult)
            .collect();
        assert_eq!(result_hits.len(), 1, "{hits:?}");
        assert_eq!(result_hits[0].action, HitAction::Warned);
        assert_eq!(result_hits[0].context.json_path, "/messages/2/content");
        assert_eq!(result_hits[0].context.role.as_deref(), Some("tool"));
        // 协议元数据里的手机号片段:既不改写也不记命中
        assert!(
            !hits
                .iter()
                .any(|h| h.context.content_kind == ContentKind::ProtocolMetadata),
            "协议元数据不得记命中: {hits:?}"
        );
    }

    /// 同一批技术字段里的具名 secret 仍必须令牌化(技术字段不是 secret
    /// 绕过面)。
    #[test]
    fn chat_technical_fields_still_tokenize_named_secret() {
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[
  {{"role":"assistant","tool_calls":[{{"id":"call_1","function":{{"name":"lookup","arguments":"{{\"key\":\"{KEY}\"}}"}}}}]}},
  {{"role":"tool","tool_call_id":"call_1","content":"{KEY}"}}
]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        let args = v["messages"][0]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert!(
            !args.contains(KEY),
            "工具入参里的具名 secret 必须令牌化: {args}"
        );
        let out = v["messages"][1]["content"].as_str().unwrap();
        assert!(
            !out.contains(KEY),
            "工具结果里的具名 secret 必须令牌化: {out}"
        );
        assert!(hits
            .iter()
            .any(|h| h.action == HitAction::Tokenized && h.category == "deepseek-key"));
    }

    /// Anthropic:`tool_use.input` / `tool_result.content` 同款断言。
    #[test]
    fn anthropic_protocol_field_matrix() {
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[
  {{"role":"user","content":[{{"type":"text","text":"手机 {PHONE}"}}]}},
  {{"role":"assistant","content":[{{"type":"tool_use","id":"toolu_{PHONE}abcdefgh","name":"lookup","input":{{"phone":"{PHONE}"}}}}]}},
  {{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_{PHONE}abcdefgh","content":"{PHONE}"}}]}}
]}}"#
        );
        let (v, hits) = run(Protocol::Anthropic, &body);
        let prose = v["messages"][0]["content"][0]["text"].as_str().unwrap();
        assert!(!prose.contains(PHONE), "散文手机号必须令牌化: {prose}");
        // 工具入参:只观察
        assert_eq!(
            v["messages"][1]["content"][0]["input"]["phone"]
                .as_str()
                .unwrap(),
            PHONE,
            "tool_use.input 的手机号只观察不改写"
        );
        // 工具结果:只观察
        assert_eq!(
            v["messages"][2]["content"][0]["content"].as_str().unwrap(),
            PHONE,
            "tool_result.content 的手机号只观察不改写"
        );
        // 协议元数据:tool_use.id / tool_use_id 不改写
        assert_eq!(
            v["messages"][1]["content"][0]["id"].as_str().unwrap(),
            format!("toolu_{PHONE}abcdefgh")
        );
        let payload = hits
            .iter()
            .find(|h| h.context.content_kind == ContentKind::CodeOrToolPayload)
            .expect("tool_use.input 应记一条 Warned 命中");
        assert_eq!(payload.action, HitAction::Warned);
        assert_eq!(
            payload.context.json_path,
            "/messages/1/content/0/input/phone"
        );
        let result = hits
            .iter()
            .find(|h| h.context.content_kind == ContentKind::ToolResult)
            .expect("tool_result.content 应记一条 Warned 命中");
        assert_eq!(result.action, HitAction::Warned);
        assert_eq!(result.context.json_path, "/messages/2/content/0/content");
    }

    /// Responses:`function_call.arguments` / `function_call_output.output`
    /// 同款断言。
    #[test]
    fn responses_protocol_field_matrix() {
        let body = format!(
            r#"{{"model":"kaya/m_1","input":[
  {{"type":"message","role":"user","content":[{{"type":"input_text","text":"手机 {PHONE}"}}]}},
  {{"type":"function_call","call_id":"call_{PHONE}abcdefgh","name":"lookup","arguments":"{{\"phone\":\"{PHONE}\"}}"}},
  {{"type":"function_call_output","call_id":"call_{PHONE}abcdefgh","output":"{PHONE}"}}
]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiResponses, &body);
        let prose = v["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(!prose.contains(PHONE), "散文手机号必须令牌化: {prose}");
        assert_eq!(
            v["input"][1]["arguments"].as_str().unwrap(),
            format!("{{\"phone\":\"{PHONE}\"}}"),
            "function_call.arguments 的手机号只观察不改写"
        );
        assert_eq!(
            v["input"][2]["output"].as_str().unwrap(),
            PHONE,
            "function_call_output.output 的手机号只观察不改写"
        );
        assert_eq!(
            v["input"][1]["call_id"].as_str().unwrap(),
            format!("call_{PHONE}abcdefgh")
        );
        let payload = hits
            .iter()
            .find(|h| h.context.content_kind == ContentKind::CodeOrToolPayload)
            .expect("arguments 应记一条 Warned 命中");
        assert_eq!(payload.action, HitAction::Warned);
        assert_eq!(payload.context.json_path, "/input/1/arguments");
        let result = hits
            .iter()
            .find(|h| h.context.content_kind == ContentKind::ToolResult)
            .expect("output 应记一条 Warned 命中");
        assert_eq!(result.action, HitAction::Warned);
        assert_eq!(result.context.json_path, "/input/2/output");
    }

    #[test]
    fn responses_opaque_reasoning_and_custom_tool_fields_keep_protocol_integrity() {
        let reasoning_id = format!("rs_{PHONE}abcdefgh");
        let encrypted = format!("{KEY}.aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG");
        let body = format!(
            r#"{{"model":"kaya/m_1","input":[
  {{"type":"message","role":"user","content":[{{"type":"input_text","text":"手机 {PHONE}"}}]}},
  {{"type":"reasoning","id":"{reasoning_id}","encrypted_content":"{encrypted}","content":[{{"type":"reasoning_text","text":"思考"}}],"summary":[]}},
  {{"type":"custom_tool_call","id":"ctc_{PHONE}","call_id":"call_{PHONE}","name":"apply_patch","input":"{{\"phone\":\"{PHONE}\"}}"}},
  {{"type":"custom_tool_call_output","call_id":"call_{PHONE}","output":"{PHONE}"}},
  {{"type":"item_reference","id":"ref_{PHONE}"}}
]}}"#
        );
        for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
            let (v, _) = run_at_level(Protocol::OpenAiResponses, &body, level);
            assert!(!v["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(PHONE));
            assert_eq!(v["input"][1]["id"], reasoning_id);
            assert_eq!(v["input"][1]["encrypted_content"], encrypted);
            assert_eq!(v["input"][2]["id"], format!("ctc_{PHONE}"));
            assert_eq!(v["input"][2]["call_id"], format!("call_{PHONE}"));
            assert_eq!(
                v["input"][2]["input"].as_str().unwrap(),
                format!("{{\"phone\":\"{PHONE}\"}}")
            );
            assert_eq!(v["input"][3]["output"], PHONE);
            assert_eq!(v["input"][4]["id"], format!("ref_{PHONE}"));
        }
    }

    #[test]
    fn responses_agent_message_encrypted_content_preserves_only_the_protocol_scalar() {
        const AWS_LIKE: &str = "AKIArnHTZ1ZDgkxjo4i7";
        let cipher = format!("gAAAAABlU_EAAAECAwQFBgcICQoLDA0OD2{AWS_LIKE}ZYdikzD7beuhlJ=");
        let body = serde_json::json!({"input": [
            {"type": "agent_message", "author": "parent", "recipient": "child", "content": [
                {"type": "input_text", "text": AWS_LIKE, "encrypted_content": AWS_LIKE},
                {"type": "encrypted_content", "encrypted_content": cipher, "extra": AWS_LIKE},
                {"type": "encrypted_content", "encrypted_content": {"extra": AWS_LIKE}},
                {"type": "encrypted_content", "encrypted_content": [AWS_LIKE]},
                {"type": "encrypted_content", "encrypted_content": null}
            ]},
            {"type": "message", "role": "assistant", "content": [
                {"type": "encrypted_content", "encrypted_content": AWS_LIKE}
            ]},
            {"type": "function_call_output", "role": "assistant", "content": [
                {"type": "encrypted_content", "encrypted_content": AWS_LIKE}
            ], "output": [{"type": "encrypted_content", "encrypted_content": AWS_LIKE}]},
            {"type": "agent_message", "recipient": "child", "content": [
                {"type": "encrypted_content", "encrypted_content": AWS_LIKE}
            ]},
            {"type": "agent_message", "author": "parent", "recipient": [AWS_LIKE], "content": [
                {"type": "encrypted_content", "encrypted_content": AWS_LIKE}
            ]}
        ]});
        let cipher_path = "/input/0/content/1/encrypted_content";
        let scrubbed_paths = [
            "/input/0/content/0/text",
            "/input/0/content/0/encrypted_content",
            "/input/0/content/1/extra",
            "/input/0/content/2/encrypted_content/extra",
            "/input/0/content/3/encrypted_content/0",
            "/input/1/content/0/encrypted_content",
            "/input/2/content/0/encrypted_content",
            "/input/2/output/0/encrypted_content",
            "/input/3/content/0/encrypted_content",
            "/input/4/content/0/encrypted_content",
            "/input/4/recipient/0",
        ];
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let (result, hits) = run_at_level(Protocol::OpenAiResponses, &body.to_string(), level);
            assert_eq!(result.pointer(cipher_path).unwrap(), &cipher, "{level:?}");
            assert!(!hits.iter().any(|hit| hit.context.json_path == cipher_path));
            assert!(result["input"][0]["content"][4]["encrypted_content"].is_null());
            for path in scrubbed_paths {
                assert_ne!(result.pointer(path).unwrap(), AWS_LIKE, "{path} {level:?}");
                assert!(
                    hits.iter().any(|hit| hit.context.json_path == path
                        && hit.category == "aws-access-key"
                        && hit.action == HitAction::Tokenized),
                    "{path} {level:?}"
                );
            }
        }
    }

    #[test]
    fn responses_opaque_reference_objects_and_arrays_still_scrub_secrets() {
        let cases = [
            (
                serde_json::json!({"previous_response_id": {"payload": KEY}}),
                "/previous_response_id/payload",
            ),
            (
                serde_json::json!({"previous_response_id": [KEY]}),
                "/previous_response_id/0",
            ),
            (
                serde_json::json!({"conversation": {"payload": KEY}}),
                "/conversation/payload",
            ),
            (
                serde_json::json!({"conversation": [KEY]}),
                "/conversation/0",
            ),
        ];
        for (body, path) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let (v, hits) = run_at_level(Protocol::OpenAiResponses, &body.to_string(), level);
                assert_ne!(v.pointer(path).unwrap(), KEY, "{path} {level:?}");
                assert_eq!(hits.len(), 1, "{path} {level:?}: {hits:?}");
                assert_eq!(hits[0].category, "deepseek-key");
                assert_eq!(hits[0].action, HitAction::Tokenized);
                assert_eq!(hits[0].context.content_kind, ContentKind::Unknown);
                assert_eq!(hits[0].context.json_path, path);
            }
        }
    }

    #[test]
    fn responses_opaque_reasoning_objects_and_arrays_still_scrub_secrets() {
        let cases = [
            (
                serde_json::json!({"input": [{"type": "reasoning", "id": {"payload": KEY}}]}),
                "/input/0/id/payload",
            ),
            (
                serde_json::json!({"input": [{"type": "reasoning", "id": [KEY]}]}),
                "/input/0/id/0",
            ),
            (
                serde_json::json!({"input": [{"type": "reasoning", "encrypted_content": {"payload": KEY}}]}),
                "/input/0/encrypted_content/payload",
            ),
            (
                serde_json::json!({"input": [{"type": "reasoning", "encrypted_content": [KEY]}]}),
                "/input/0/encrypted_content/0",
            ),
        ];
        for (body, path) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let (v, hits) = run_at_level(Protocol::OpenAiResponses, &body.to_string(), level);
                assert_ne!(v.pointer(path).unwrap(), KEY, "{path} {level:?}");
                assert_eq!(hits.len(), 1, "{path} {level:?}: {hits:?}");
                assert_eq!(hits[0].category, "deepseek-key");
                assert_eq!(hits[0].action, HitAction::Tokenized);
                assert_eq!(hits[0].context.content_kind, ContentKind::Unknown);
                assert_eq!(hits[0].context.json_path, path);
            }
        }
    }

    #[test]
    fn anthropic_opaque_block_objects_and_arrays_still_scrub_secrets() {
        let cases = [
            (
                serde_json::json!({"messages": [{"role": "assistant", "content": [{"type": "thinking", "thinking": "plain", "signature": {"payload": KEY}}]}]}),
                "/messages/0/content/0/signature/payload",
            ),
            (
                serde_json::json!({"messages": [{"role": "assistant", "content": [{"type": "thinking", "thinking": "plain", "signature": [KEY]}]}]}),
                "/messages/0/content/0/signature/0",
            ),
            (
                serde_json::json!({"messages": [{"role": "assistant", "content": [{"type": "redacted_thinking", "data": {"payload": KEY}}]}]}),
                "/messages/0/content/0/data/payload",
            ),
            (
                serde_json::json!({"messages": [{"role": "assistant", "content": [{"type": "redacted_thinking", "data": [KEY]}]}]}),
                "/messages/0/content/0/data/0",
            ),
        ];
        for (body, path) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let (v, hits) = run_at_level(Protocol::Anthropic, &body.to_string(), level);
                assert_ne!(v.pointer(path).unwrap(), KEY, "{path} {level:?}");
                assert_eq!(hits.len(), 1, "{path} {level:?}: {hits:?}");
                assert_eq!(hits[0].category, "deepseek-key");
                assert_eq!(hits[0].action, HitAction::Tokenized);
                assert_eq!(hits[0].context.content_kind, ContentKind::Unknown);
                assert_eq!(hits[0].context.json_path, path);
            }
        }
    }

    #[test]
    fn responses_compaction_scalars_are_opaque_but_other_content_is_scanned() {
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let body = serde_json::json!({"input":[{"type":"compaction","id":KEY,"created_by":KEY,"encrypted_content":KEY},{"type":"compaction","encrypted_content":null}]});
            let (value, hits) = run_at_level(Protocol::OpenAiResponses, &body.to_string(), level);
            assert_eq!(value, body, "{level:?}");
            assert!(hits.is_empty(), "{level:?}: {hits:?}");
            for (item, path) in [
                (
                    serde_json::json!({"type":"compaction","encrypted_content":{"payload":KEY}}),
                    "/encrypted_content/payload",
                ),
                (
                    serde_json::json!({"type":"context_compaction","encrypted_content":{"payload":KEY}}),
                    "/encrypted_content/payload",
                ),
                (
                    serde_json::json!({"type":"context_compaction","created_by":KEY}),
                    "/created_by",
                ),
                (
                    serde_json::json!({"type":"compaction","encrypted_content":[KEY]}),
                    "/encrypted_content/0",
                ),
                (
                    serde_json::json!({"type":"compaction","id":{"payload":KEY}}),
                    "/id/payload",
                ),
                (
                    serde_json::json!({"type":"compaction","created_by":[KEY]}),
                    "/created_by/0",
                ),
                (
                    serde_json::json!({"type":"compaction","encrypted_content":null,"extra":KEY}),
                    "/extra",
                ),
                (
                    serde_json::json!({"type":"function_call","arguments":KEY}),
                    "/arguments",
                ),
                (
                    serde_json::json!({"type":"message","content":{"encrypted_content":KEY}}),
                    "/content/encrypted_content",
                ),
            ] {
                let (value, hits) = run_at_level(
                    Protocol::OpenAiResponses,
                    &serde_json::json!({"input":[item]}).to_string(),
                    level,
                );
                assert_ne!(
                    value["input"][0].pointer(path).unwrap(),
                    KEY,
                    "{level:?} {path}"
                );
                assert_eq!(hits.len(), 1);
            }
        }
    }

    #[test]
    fn responses_conversation_only_exempts_string_id() {
        let cases = [
            (
                serde_json::json!({"conversation": {"id": KEY, "unexpected": KEY}}),
                "/conversation/unexpected",
            ),
            (
                serde_json::json!({"conversation": {"id": KEY, "unexpected": [{"payload": KEY}]}}),
                "/conversation/unexpected/0/payload",
            ),
            (
                serde_json::json!({"conversation": {"id": {"payload": KEY}}}),
                "/conversation/id/payload",
            ),
            (
                serde_json::json!({"conversation": {"id": [KEY]}}),
                "/conversation/id/0",
            ),
        ];
        for (body, path) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let (v, hits) = run_at_level(Protocol::OpenAiResponses, &body.to_string(), level);
                assert_ne!(v.pointer(path).unwrap(), KEY, "{path} {level:?}");
                if body["conversation"]["id"].is_string() {
                    assert_eq!(v["conversation"]["id"], "sk-yEKuO27EB5XXuCbI");
                }
                assert_eq!(hits.len(), 1, "{path} {level:?}: {hits:?}");
                assert_eq!(hits[0].category, "deepseek-key");
                assert_eq!(hits[0].action, HitAction::Tokenized);
                assert_eq!(hits[0].context.content_kind, ContentKind::Unknown);
                assert_eq!(hits[0].context.json_path, path);
            }
        }
    }

    #[test]
    fn opaque_scalar_strings_and_nulls_remain_unchanged() {
        let cases = [
            (
                Protocol::OpenAiResponses,
                r#"{"previous_response_id":"sk-yEKuO27EB5XXuCbI","conversation":"sk-yEKuO27EB5XXuCbI","input":[{"type":"reasoning","id":"sk-yEKuO27EB5XXuCbI","encrypted_content":"sk-yEKuO27EB5XXuCbI"}]}"#,
            ),
            (
                Protocol::OpenAiResponses,
                r#"{"previous_response_id":null,"conversation":null,"input":[{"type":"reasoning","id":null,"encrypted_content":null}]}"#,
            ),
            (
                Protocol::OpenAiResponses,
                r#"{"conversation":{"id":"sk-yEKuO27EB5XXuCbI"}}"#,
            ),
            (
                Protocol::Anthropic,
                r#"{"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"plain","signature":"sk-yEKuO27EB5XXuCbI"},{"type":"redacted_thinking","data":"sk-yEKuO27EB5XXuCbI"}]}]}"#,
            ),
            (
                Protocol::Anthropic,
                r#"{"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"plain","signature":null},{"type":"redacted_thinking","data":null}]}]}"#,
            ),
        ];
        for (protocol, body) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let (v, hits) = run_at_level(protocol, body, level);
                let expected: Value = serde_json::from_str(body).unwrap();
                assert_eq!(v, expected, "{protocol:?} {level:?}");
                assert!(hits.is_empty(), "{protocol:?} {level:?}: {hits:?}");
            }
        }
    }

    #[test]
    fn signed_thinking_rejects_malformed_body_but_preserves_clean_blocks() {
        let clean = r#"{"model":"kaya/m_1","messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"plain","signature":"sig_13800138000"}]}]}"#;
        let (v, _) = run(Protocol::Anthropic, clean);
        assert_eq!(
            v["messages"][0]["content"][0]["signature"],
            "sig_13800138000"
        );

        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"assistant","content":[{{"type":"thinking","thinking":{{"value":"key {KEY}"}},"signature":"sig"}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = crate::gateway::pipeline::before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::Anthropic,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            crate::gateway::pipeline::BeforeRequestError::SignedThinkingIntegrity(_)
        ));
    }

    #[test]
    fn signed_thinking_history_preserves_both_public_and_secret_shaped_ids() {
        const DOC_ID: &str = "AKIAIOSFODNN7EXAMPLE";
        const OTHER_ID: &str = "AKIArnHTZ1ZDgkxjo4i7";
        for candidate in [DOC_ID, OTHER_ID] {
            let body = serde_json::json!({"model":"kaya/m_1","messages":[{
                "role":"assistant","content":[{
                    "type":"thinking","thinking":candidate,"signature":"sig"
                }]
            }]});
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let result = crate::gateway::pipeline::before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                Protocol::Anthropic,
            );
            let report = result.expect("合法历史思考不得因正文形态破坏往返");
            let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(value["messages"][0]["content"][0]["thinking"], candidate);
            assert_eq!(value["messages"][0]["content"][0]["signature"], "sig");
            assert!(report.hits.is_empty());
        }
    }

    #[test]
    fn signed_thinking_history_does_not_exempt_invalid_roles_or_signatures() {
        let base = serde_json::json!({"role":"assistant", "content":[{
            "type":"thinking", "thinking":KEY, "signature":"sig"
        }]});
        let mut cases = Vec::new();
        for role in ["user", "system", "tool", "Assistant", ""] {
            let mut message = base.clone();
            message["role"] = role.into();
            cases.push(message);
        }
        let mut missing_role = base.clone();
        missing_role.as_object_mut().unwrap().remove("role");
        cases.push(missing_role);
        for signature in [
            serde_json::json!(null),
            serde_json::json!(""),
            serde_json::json!(" \n\t"),
            serde_json::json!(17),
            serde_json::json!(false),
            serde_json::json!([]),
            serde_json::json!({"value":"sig"}),
        ] {
            let mut message = base.clone();
            message["content"][0]["signature"] = signature;
            cases.push(message);
        }
        let mut nested = base.clone();
        nested["content"] = serde_json::json!([{
            "type":"tool_result", "tool_use_id":"call_1", "content":base["content"]
        }]);
        cases.push(nested);
        for message in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let mut t = Tokenizer::new([3; 32], vec![]);
                let body = serde_json::json!({"messages":[message]});
                let err = crate::gateway::pipeline::before_request(
                    &serde_json::to_vec(&body).unwrap(),
                    &mut t,
                    level,
                    "m",
                    Protocol::Anthropic,
                )
                .expect_err("非合法 assistant 历史思考仍应拒绝敏感正文改写");
                assert!(
                    matches!(
                        err,
                        crate::gateway::pipeline::BeforeRequestError::SignedThinkingIntegrity(_)
                    ),
                    "{body}: {err:?}"
                );
            }
        }
    }

    #[test]
    fn signed_thinking_history_exemption_is_limited_to_the_body_leaf() {
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let body = serde_json::json!({"messages":[{"role":"assistant", "content":[
                {"type":"thinking", "thinking":KEY, "signature":"sig", "extra":KEY},
                {"type":"tool_use", "id":"call_1", "name":"save", "input":{
                    "type":"thinking", "thinking":KEY, "signature":"sig"
                }},
                {"type":"thinking", "thinking":KEY}
            ]}]});
            let (value, hits) = run_at_level(Protocol::Anthropic, &body.to_string(), level);
            assert_eq!(value["messages"][0]["content"][0]["thinking"], KEY);
            for path in [
                "/messages/0/content/0/extra",
                "/messages/0/content/1/input/thinking",
                "/messages/0/content/2/thinking",
            ] {
                assert_ne!(value.pointer(path).unwrap(), KEY, "{path} {level:?}");
            }
            assert_eq!(hits.len(), 3, "{level:?}: {hits:?}");
        }
    }

    #[test]
    fn signed_thinking_history_shape_is_not_opaque_in_other_protocols() {
        for protocol in [Protocol::OpenAiChat, Protocol::OpenAiResponses] {
            let message = serde_json::json!({"role":"assistant", "content":[{
                "type":"thinking", "thinking":KEY, "signature":"sig"
            }]});
            let (body, path) = match protocol {
                Protocol::OpenAiChat => (
                    serde_json::json!({"messages":[message]}),
                    "/messages/0/content/0/thinking",
                ),
                Protocol::OpenAiResponses => (
                    serde_json::json!({"input":[message]}),
                    "/input/0/content/0/thinking",
                ),
                _ => unreachable!(),
            };
            let (value, hits) = run_at_level(protocol, &body.to_string(), ScrubLevel::Minimal);
            assert_ne!(value.pointer(path).unwrap(), KEY, "{protocol:?}");
            assert_eq!(hits.len(), 1, "{protocol:?}: {hits:?}");
        }
    }

    /// 精确媒体路径被标成 InlineMedia:载荷逐字节不变,也不产生命中。
    ///
    /// 2026-10-26 Task 3(spec §8)起夹具必须是**真实媒体**(PNG magic +
    /// 对齐嵌入的数字片段)—— 无效 base64 假阳性夹具在新校验下会被 400
    /// 拒绝,不再能用来证明分类生效。
    #[test]
    fn media_paths_are_classified_as_inline_media() {
        // 真实 PNG 头 + 对齐嵌入的数字片段:分类失效时旧 walker 会把它当
        // 普通文本,Strict 档高熵规则会吃掉这段 base64。
        let payload = {
            use base64::Engine as _;
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.push(0);
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode("138001380000")
                    .unwrap(),
            );
            bytes.extend([1, 2, 3, 4, 5, 6]);
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[
                {{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{payload}"}}}}
            ]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let crate::gateway::pipeline::BeforeRequestReport {
            body: out, hits, ..
        } = crate::gateway::pipeline::before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::Anthropic,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"][0]["source"]["data"]
                .as_str()
                .unwrap(),
            payload,
            "媒体载荷必须逐字节不变"
        );
        // 载荷里没有命中(校验通过的媒体不参与文本扫描)。
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// Anthropic `source.type` 分流(fix round 1):`base64` 的 `data` 是精确
    /// 媒体载体(InlineMedia);`text` 的 `data` 是文本原文(Prose);未知
    /// type 保守走 Unknown(walk_unknown,不猜形态)。
    #[test]
    fn anthropic_source_type_splits_media_and_text() {
        let media = "iVBORw0KGgoAAAANSUhEUg";
        let text = "hello-plain-text-doc";
        let weird = "zzz-unknown-source-type";
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[
                {{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{media}"}}}},
                {{"type":"document","source":{{"type":"text","media_type":"text/plain","data":"{text}"}}}},
                {{"type":"document","source":{{"type":"someweird","media_type":"text/plain","data":"{weird}"}}}}
            ]}}]}}"#
        );
        let ctxs = contexts(Protocol::Anthropic, &body);
        let kind_of = |value: &str| {
            ctxs.iter()
                .find(|(s, _)| s == value)
                .unwrap_or_else(|| panic!("应记录字段 {value}"))
                .1
                .content_kind
        };
        assert_eq!(
            kind_of(media),
            ContentKind::InlineMedia,
            "type=base64 的 data 是精确媒体载体"
        );
        assert_eq!(
            kind_of(text),
            ContentKind::Prose,
            "type=text 的 data 是文本原文"
        );
        assert_eq!(
            kind_of(weird),
            ContentKind::Unknown,
            "未知 source.type 保守走 Unknown"
        );
    }

    /// 未知字段保持 Unknown(旧档位语义):手机号仍被令牌化。
    #[test]
    fn unknown_fields_keep_legacy_semantics() {
        let body = format!(r#"{{"model":"kaya/m_1","weird_field":"{PHONE}"}}"#);
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        assert!(
            !v["weird_field"].as_str().unwrap().contains(PHONE),
            "未知字段的 PII 仍按旧语义令牌化"
        );
        let hit = hits
            .iter()
            .find(|h| h.category == "phone-cn")
            .expect("应有 phone-cn 命中");
        assert_eq!(hit.context.content_kind, ContentKind::Unknown);
        assert_eq!(hit.action, HitAction::Tokenized);
    }
    // ── fix round 1(2026-10-26 review)────────────────────────────────────

    /// Luhn 合法卡号是 **ValidatedPii**(共享 scrub 的 credit-card 规则已经
    /// 过 Luhn 后过滤)—— 技术字段里仍必须令牌化,否则真实卡号原样上行。
    #[test]
    fn chat_tool_payload_validated_card_is_still_tokenized() {
        let card = "3787952937863004";
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[
  {{"role":"assistant","tool_calls":[{{"id":"call_1","function":{{"name":"pay","arguments":"{{\"card\":\"{card}\"}}"}}}}]}},
  {{"role":"tool","tool_call_id":"call_1","content":"{card}"}}
]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        let args = v["messages"][0]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert!(
            !args.contains(card),
            "工具入参里的 Luhn 有效卡号必须令牌化: {args}"
        );
        let out = v["messages"][1]["content"].as_str().unwrap();
        assert!(
            !out.contains(card),
            "工具结果里的 Luhn 有效卡号必须令牌化: {out}"
        );
        let card_hits: Vec<_> = hits
            .iter()
            .filter(|h| h.category == "credit-card")
            .collect();
        assert_eq!(card_hits.len(), 2, "{hits:?}");
        assert!(card_hits.iter().all(|h| h.action == HitAction::Tokenized));
    }

    /// Chat 侧 `format` 只在**音频载体**(`input_audio`)上是协议元数据;
    /// `file` / `image_url` 载体的 `format` 保持 Unknown 语义(与本分支
    /// 之前一致:形态 PII 照常令牌化),不得借音频收窄顺带放宽其它载体。
    #[test]
    fn chat_media_format_is_metadata_only_for_audio_carrier() {
        // 音频字符串始终严格校验，使用合法 MPEG 帧头，不能借短串绕过。
        let body = serde_json::json!({"model":"kaya/m_1","messages":[{"role":"user","content":[
            {"type":"file","file":{"filename":"a.txt","format":PHONE}},
            {"type":"image_url","image_url":{"url":"https://example.com/a.png","format":PHONE}},
            {"type":"input_audio","input_audio":{"data":"//uQZA==","format":"mp3"}}
        ]}]});
        let body = body.to_string();
        let ctxs = contexts(Protocol::OpenAiChat, &body);
        let kind_at = |path: &str| {
            ctxs.iter()
                .find(|(_, ctx)| ctx.json_path == path)
                .unwrap_or_else(|| panic!("应记录字段 {path}"))
                .1
                .content_kind
        };
        assert_eq!(
            kind_at("/messages/0/content/0/file/format"),
            ContentKind::Unknown,
            "file 载体的 format 不得是协议元数据"
        );
        assert_eq!(
            kind_at("/messages/0/content/1/image_url/format"),
            ContentKind::Unknown,
            "image_url 载体的 format 不得是协议元数据"
        );
        assert_eq!(
            kind_at("/messages/0/content/2/input_audio/format"),
            ContentKind::ProtocolMetadata,
            "音频载体的 format 仍是协议元数据"
        );
        // 生产路径:非音频载体的 format 走普通文本规则(手机号被令牌化),
        // 音频载体的 format 不改写、不记命中。
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        for path in [
            "/messages/0/content/0/file/format",
            "/messages/0/content/1/image_url/format",
        ] {
            let value = v.pointer(path).unwrap().as_str().unwrap();
            assert!(!value.contains(PHONE), "{path} 的手机号必须令牌化: {value}");
            assert!(
                hits.iter()
                    .any(|hit| hit.category == "phone-cn" && hit.context.json_path == path),
                "{path} 应记 phone-cn 命中: {hits:?}"
            );
        }
        assert_eq!(
            v["messages"][0]["content"][2]["input_audio"]["format"], "mp3",
            "音频载体的 format 逐字节不变"
        );
        assert!(
            !hits
                .iter()
                .any(|hit| hit.context.json_path.ends_with("/input_audio/format")),
            "音频载体的 format 不得记命中: {hits:?}"
        );
    }

    /// Responses **对象形态**载体(嵌套的 `image_url` / `file_data` /
    /// `audio_data` 对象)里的 `format` 同样只在音频载体上是协议元数据;
    /// `input_image` / `input_file` 的 `format` 回到 Unknown 语义(与本
    /// 分支之前一致:形态 PII 照常令牌化)。
    #[test]
    fn responses_object_media_format_is_metadata_only_for_audio_carrier() {
        use base64::Engine as _;
        let png = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\npng-body")
        );
        let wav = base64::engine::general_purpose::STANDARD
            .encode(b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
        let body = serde_json::json!({"model":"kaya/m_1","input":[
            {"type":"input_image","image_url":{"url":png,"format":PHONE}},
            {"type":"input_file","file_data":{"file_data":"plain-file-body","format":PHONE}},
            {"type":"input_audio","audio_data":{"audio_data":wav,"format":"wav"}}
        ]});
        let body = body.to_string();
        let ctxs = contexts(Protocol::OpenAiResponses, &body);
        let kind_at = |path: &str| {
            ctxs.iter()
                .find(|(_, ctx)| ctx.json_path == path)
                .unwrap_or_else(|| panic!("应记录字段 {path}"))
                .1
                .content_kind
        };
        assert_eq!(
            kind_at("/input/0/image_url/format"),
            ContentKind::Unknown,
            "嵌套 input_image 的 format 不得是协议元数据"
        );
        assert_eq!(
            kind_at("/input/1/file_data/format"),
            ContentKind::Unknown,
            "嵌套 input_file 的 format 不得是协议元数据"
        );
        assert_eq!(
            kind_at("/input/2/audio_data/format"),
            ContentKind::ProtocolMetadata,
            "嵌套 input_audio 的 format 仍是协议元数据"
        );
        // 生产路径:非音频载体的 format 走普通文本规则(手机号被令牌化),
        // 音频载体的 format 不改写、不记命中;媒体载荷本身逐字节保真。
        let (v, hits) = run(Protocol::OpenAiResponses, &body);
        for path in ["/input/0/image_url/format", "/input/1/file_data/format"] {
            let value = v.pointer(path).unwrap().as_str().unwrap();
            assert!(!value.contains(PHONE), "{path} 的手机号必须令牌化: {value}");
            assert!(
                hits.iter()
                    .any(|hit| hit.category == "phone-cn" && hit.context.json_path == path),
                "{path} 应记 phone-cn 命中: {hits:?}"
            );
        }
        assert_eq!(
            v["input"][2]["audio_data"]["format"], "wav",
            "音频载体的 format 逐字节不变"
        );
        assert_eq!(
            v["input"][2]["audio_data"]["audio_data"], wav,
            "音频声明采集未受影响:嵌套音频载荷仍逐字节保真"
        );
        assert!(
            !hits
                .iter()
                .any(|hit| hit.context.json_path.ends_with("/audio_data/format")),
            "音频载体的 format 不得记命中: {hits:?}"
        );
        assert_eq!(
            v["input"][0]["image_url"]["url"], png,
            "嵌套图片载荷仍逐字节保真"
        );
    }

    /// Responses 真实 wire:`input_image.image_url` / `input_file.file_data`
    /// 是**字符串**(不是对象)—— 两种形态都必须精确标 InlineMedia。
    #[test]
    fn responses_media_string_form_is_inline_media() {
        // 2026-10-26 Task 3(spec §8)起夹具必须是**真实媒体**:非法 base64
        // 的假 data URL 在新校验下会被 400 拒绝,不再能用来证明分类生效。
        // 真实 PNG 头 + 对齐嵌入的数字片段:分类失效时旧 walker 会把它当
        // 普通文本,高熵规则会吃掉这段 base64。
        let payload = {
            use base64::Engine as _;
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.push(0);
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode("138001380000")
                    .unwrap(),
            );
            bytes.extend([1, 2, 3, 4, 5, 6]);
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        };
        let body = format!(
            r#"{{"model":"kaya/m_1","input":[{{"type":"message","role":"user","content":[
                {{"type":"input_image","image_url":"{payload}"}},
                {{"type":"input_file","file_data":"{payload}","filename":"a.png"}}
            ]}}]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiResponses, &body);
        assert_eq!(
            v["input"][0]["content"][0]["image_url"].as_str().unwrap(),
            payload,
            "input_image.image_url(字符串形态)必须逐字节不变"
        );
        assert_eq!(
            v["input"][0]["content"][1]["file_data"].as_str().unwrap(),
            payload,
            "input_file.file_data(字符串形态)必须逐字节不变"
        );
        assert!(hits.is_empty(), "{hits:?}");
        // 字段上下文:精确路径 + InlineMedia + media_type(data URL 声明)
        let ctxs = contexts(Protocol::OpenAiResponses, &body);
        let image = ctxs
            .iter()
            .find(|(s, _)| *s == payload)
            .map(|(_, c)| c.clone())
            .expect("应记录 image_url 字段");
        assert_eq!(image.content_kind, ContentKind::InlineMedia);
        assert_eq!(image.json_path, "/input/0/content/0/image_url");
        assert_eq!(image.media_type.as_deref(), Some("image/png"));
        let file = ctxs
            .iter()
            .filter(|(s, _)| *s == payload)
            .nth(1)
            .map(|(_, c)| c.clone())
            .expect("应记录 file_data 字段");
        assert_eq!(file.content_kind, ContentKind::InlineMedia);
        assert_eq!(file.json_path, "/input/0/content/1/file_data");
    }

    /// Chat 旧式 `role:"function"` 消息的 content 与 `role:"tool"` 同为
    /// 工具结果(旧协议的功能调用回传)。
    #[test]
    fn chat_legacy_function_role_content_is_tool_result() {
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"function","name":"lookup","content":"{PHONE}"}}]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        assert_eq!(
            v["messages"][0]["content"].as_str().unwrap(),
            PHONE,
            "role=function 的 content 是工具结果,不该被改写"
        );
        let hit = hits
            .iter()
            .find(|h| h.category == "phone-cn")
            .expect("应记一条命中");
        assert_eq!(hit.context.content_kind, ContentKind::ToolResult);
        assert_eq!(hit.action, HitAction::Warned);
    }

    /// JSON pointer 按 RFC6901 转义(`~` → `~0`,`/` → `~1`)。
    #[test]
    fn json_pointer_escapes_reserved_characters() {
        let body = format!(r#"{{"model":"kaya/m_1","x":{{"a/b":{{"c~d":"{PHONE}"}}}}}}"#);
        let (v, hits) = run(Protocol::OpenAiChat, &body);
        assert!(!v["x"]["a/b"]["c~d"].as_str().unwrap().contains(PHONE));
        let hit = hits
            .iter()
            .find(|h| h.category == "phone-cn")
            .expect("应有 phone-cn 命中");
        assert_eq!(hit.context.json_path, "/x/a~1b/c~0d");

        let body = r#"{"层~/":[{"":"first","a/b":"second"},{"~/":"third"}],"尾":"last"}"#;
        let original: Value = serde_json::from_str(body).unwrap();
        let contexts = contexts(Protocol::OpenAiChat, body);
        assert_eq!(contexts.len(), 4);
        for (text, ctx) in contexts {
            assert_eq!(
                original.pointer(&ctx.json_path).and_then(Value::as_str),
                Some(text.as_str())
            );
        }
    }

    /// 技术字段里**不同类别**的重叠命中都要保留(Task 5 的明细维度:
    /// category / confidence / decision_reason)—— 只有同类别同原因才去重。
    #[test]
    fn warned_hits_keep_distinct_categories() {
        let body = r#"{"model":"kaya/m_1","messages":[
  {"role":"tool","tool_call_id":"call_1","content":"13833056827aBcDeFgHiJkL"}
]}"#;
        let (_v, hits) = run(Protocol::OpenAiChat, body);
        let cats: Vec<&str> = hits
            .iter()
            .filter(|h| h.action == HitAction::Warned)
            .map(|h| h.category)
            .collect();
        assert!(cats.contains(&"phone-cn"), "形态 PII 命中应保留: {hits:?}");
        assert!(cats.contains(&"entropy-string"), "高熵命中应保留: {hits:?}");
    }

    /// 工具定义是技术载荷:Chat `tools[].function.parameters`、
    /// Anthropic `tools[].input_schema`、Anthropic `server_tool_use.input`
    /// 归 CodeOrToolPayload(形态 PII 只观察不改写)。
    #[test]
    fn tool_definitions_are_code_payload() {
        let chat = format!(
            r#"{{"model":"kaya/m_1","tools":[{{"type":"function","function":{{"name":"lookup","description":"查联系人","parameters":{{"type":"object","properties":{{"phone":{{"type":"string","default":"{PHONE}"}}}}}}}}}}],"messages":[{{"role":"user","content":"hi"}}]}}"#
        );
        let (v, hits) = run(Protocol::OpenAiChat, &chat);
        assert_eq!(
            v["tools"][0]["function"]["parameters"]["properties"]["phone"]["default"]
                .as_str()
                .unwrap(),
            PHONE,
            "工具 schema 里的形态 PII 只观察不改写"
        );
        let hit = hits
            .iter()
            .find(|h| h.category == "phone-cn")
            .expect("应记一条命中");
        assert_eq!(hit.context.content_kind, ContentKind::CodeOrToolPayload);
        assert_eq!(hit.action, HitAction::Warned);

        let anth = format!(
            r#"{{"model":"kaya/m_1","tools":[{{"name":"lookup","description":"查联系人","input_schema":{{"type":"object","properties":{{"phone":{{"type":"string","default":"{PHONE}"}}}}}}}}],"messages":[{{"role":"user","content":[{{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{{"query":"{PHONE}"}}}}]}}]}}"#
        );
        let (v2, hits2) = run(Protocol::Anthropic, &anth);
        assert_eq!(
            v2["tools"][0]["input_schema"]["properties"]["phone"]["default"]
                .as_str()
                .unwrap(),
            PHONE
        );
        assert_eq!(
            v2["messages"][0]["content"][0]["input"]["query"]
                .as_str()
                .unwrap(),
            PHONE
        );
        assert!(
            hits2
                .iter()
                .all(|h| h.context.content_kind == ContentKind::CodeOrToolPayload),
            "{hits2:?}"
        );
    }

    /// Minimal 档在任何字段都不自动改写 PII(散文连命中都不记;技术字段
    /// 只观察)。
    #[test]
    fn minimal_level_does_not_rewrite_pii_anywhere() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[
  {{"role":"user","content":"手机 {PHONE}"}},
  {{"role":"tool","tool_call_id":"call_1","content":"{PHONE}"}}
]}}"#
        );
        let crate::gateway::pipeline::BeforeRequestReport {
            body: out, hits, ..
        } = crate::gateway::pipeline::before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"].as_str().unwrap(),
            format!("手机 {PHONE}")
        );
        assert_eq!(v["messages"][1]["content"].as_str().unwrap(), PHONE);
        let pii_hits: Vec<_> = hits.iter().filter(|h| h.category == "phone-cn").collect();
        assert_eq!(pii_hits.len(), 1, "Minimal 档散文不记 PII 命中: {hits:?}");
        assert_eq!(pii_hits[0].action, HitAction::Warned);
        assert_eq!(pii_hits[0].context.content_kind, ContentKind::ToolResult);
    }

    /// Responses 的每个 input item 独立:不带 role 的 item 不继承上一项的
    /// role。
    #[test]
    fn responses_items_do_not_inherit_role() {
        let body = format!(
            r#"{{"model":"kaya/m_1","input":[
  {{"type":"message","role":"user","content":[{{"type":"input_text","text":"手机 {PHONE}"}}]}},
  {{"type":"message","content":[{{"type":"input_text","text":"手机 {PHONE}"}}]}}
]}}"#
        );
        let (_v, hits) = run(Protocol::OpenAiResponses, &body);
        let first = hits
            .iter()
            .find(|h| h.context.json_path == "/input/0/content/0/text")
            .expect("第一项命中");
        assert_eq!(first.context.role.as_deref(), Some("user"));
        let second = hits
            .iter()
            .find(|h| h.context.json_path == "/input/1/content/0/text")
            .expect("第二项命中");
        assert_eq!(second.context.role, None, "第二项不得继承第一项的 role");
    }
}
