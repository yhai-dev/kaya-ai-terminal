//! 飞书机器人适配器(Task 6,open-lark 0.13)。
//!
//! spec: docs/superpowers/specs/2026-08-21-im-channels-design.md;
//! 平台文档: open.feishu.cn/document/server-docs/im-v1(事件订阅长连接、
//! 发送消息 /im/v1/messages、更新应用发送的消息卡片 PATCH 同路径)。
//!
//! 结构与 wecom.rs 对齐:入站走 WS 长连接 + 重连退避,出站走
//! [`ChannelTransport`]。2026-08-22 起**入站 WS 收事件走自研通道**
//! (`feishu_ws.rs`,背景见其头注释:open-lark 的强类型事件反序列化
//! 在 sender_id.user_id=null 时整条事件失败被丢);open-lark 只保留
//! 自建应用配置、token缓存与消息body类型;REST发送由本层控制。事件解析走纯函数
//! [`parse_feishu_event`],cargo test 无凭证全量覆盖。
//!
//! - 出站流式回复用「交互卡片 + PATCH 更新」实现:Start 发占位卡片,
//!   Delta 用累计全文刷新同一张卡片的 markdown 元素(节流合并在
//!   events_sink 层,这里每次都推累计全文)。卡片 PATCH 不走 SDK 的
//!   `message_card::patch`(其请求体 shape 与平台不符,2026-08-22 踩坑),
//!   改用 Transport 直发 `{"content": <卡片 JSON 字符串>}`。
//! - Finish 终稿:≤4000 字符直接把卡片刷成终稿;超限则把卡片改成分段
//!   说明,正文按字符数分片发多条文本消息(飞书文本消息上限远大于此,
//!   分片阈值是 spec 约定)。
//! - 入站消息类型(2026-09-05 review):text 直取;post 富文本递归
//!   提取纯文本继续走管线;image / file / merge_forward 等无法提取的
//!   类型返回 Unsupported 由接线层回复提示文本(per-chat 冷却);
//!   sender.open_id 为 null 的事件丢弃但有节流 app_log 留痕。
//!   群聊 @机器人 的占位符 `@_user_N` 剥掉首个(wecom
//!   strip_at_prefix 同款取舍,不校验是否指向本机器人)。
//!
//! chat_id 取 `event.message.chat_id`(oc_ 前缀,p2p 与群聊统一存在),
//! 回复统一走 `receive_id_type=chat_id`,两种会话形态无需分支。
//!
//! 本模块的连接级错误仍经返回值上抛(重连循环统一处理);消息级
//! 观测(代次守卫拦下 / 流式截断 / 分片失败 / 不支持类型等)经
//! `super::log_channel_warn` 节流落 app_log —— 写真实 `~/.kaya/logs`,
//! 单测凡触发这些路径必须重定向 HOME(TestHomeGuard +
//! HOME_ENV_LOCK 先例)。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use open_lark::client::LarkClient;
use open_lark::service::im::v1::message::CreateMessageRequestBody;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Mutex};

use super::outbound::{ChannelTransport, OutboundUpdate, TaggedUpdate};
// 2026-09-20:分片与重连循环已上移至 channels/mod.rs 供 Slack 复用,
// 这里经 `use` 继续引用,行为与测试不变。
use super::{reconnect_loop, split_text_chunks, ChannelKind, InboundMessage, WsInbound};
use crate::llm::locale::Locale;

/// 订阅的事件类型(v2 schema 下 header.event_type)。
const EVENT_TYPE: &str = "im.message.receive_v1";

/// 卡片按钮回调的事件类型(v2 schema 下 header.event_type)。
const CARD_ACTION_EVENT_TYPE: &str = "card.action.trigger";

/// 卡片按钮回调(Task 12,2026-08-22)。fingerprint 即按钮 value 的 JSON
/// 字符串,由发送方(Task 13)定义、路由方(Task 14)解析,解析层不解释内容。
#[derive(Clone, Debug)]
pub struct CardAction {
    /// 点击按钮的操作者 open_id(ou_ 前缀)。
    pub operator_open_id: String,
    /// 按钮 value:fingerprint。value 是 object 时取其 JSON 字符串,
    /// 是 string 时原样保留(两种 wire 形状都兼容)。
    pub fingerprint: String,
    /// 平台回调令牌(event.token,每次回调唯一;2026-09-06 接入)。
    /// 路由方(card_action_dedup)优先用它做幂等去重:回调重投 /
    /// 双击同一按钮的 token 相同,只生效一次;字段缺失(旧平台形状)
    /// 时回退 (open_message_id, fingerprint) 复合键。
    pub token: Option<String>,
    /// 回调里的卡片消息 id(用于把卡片 PATCH 成「已批准/已拒绝」;
    /// 平台字段缺失时为 None,降级文本确认)。
    pub open_message_id: Option<String>,
    /// 回调里的会话 id(Task 12 扩展 brief 接口):Task 14 用它路由
    /// 「已批准/已拒绝」确认消息,比 last_chat 猜测可靠。
    pub open_chat_id: Option<String>,
}

/// 解析 `card.action.trigger` 卡片按钮回调(事件 v2 形状)。
///
/// 2026-08-22:按飞书官方文档的 card.action.trigger 事件 v2 形状编写,
/// 待 T11/T15 真机校准(T11 真机探针是人工 gate,尚未产出真实回调样本)。
/// 防御性解析,任何字段不符预期一律 None,绝不 panic:
///
/// - 非 JSON / `header.event_type` 不是 card.action.trigger → None
///   (普通 im.message.receive_v1 事件也在这里被排除);
/// - `operator.open_id` 缺失或为空串 → None(准入过滤要用它);
/// - `action.value` 兼容两种形状:object → 其 JSON 字符串作 fingerprint;
///   string → 直接作 fingerprint;缺失或其他类型 → None;
/// - `event.token` 是平台回调令牌(每次回调唯一),取到则带上
///   (Some),缺失为 None —— 路由方据此做幂等去重(2026-09-06);
/// - `open_message_id` 先在 `event.context.open_message_id` 找,兼容顶层
///   `open_message_id`(v1 字段位置),取不到为 None(降级文本确认);
/// - `open_chat_id` 取自 `event.context.open_chat_id`,缺失为 None。
pub(crate) fn parse_card_action(text: &str) -> Option<CardAction> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("header")?.get("event_type")?.as_str()? != CARD_ACTION_EVENT_TYPE {
        return None;
    }
    let event = v.get("event")?;
    let operator_open_id = event.get("operator")?.get("open_id")?.as_str()?;
    if operator_open_id.is_empty() {
        return None;
    }
    let value = event.get("action")?.get("value")?;
    let fingerprint = match value {
        Value::String(s) => s.clone(),
        Value::Object(_) => value.to_string(),
        _ => return None,
    };
    let token = event
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let context = event.get("context");
    let open_message_id = context
        .and_then(|c| c.get("open_message_id"))
        .and_then(Value::as_str)
        .or_else(|| v.get("open_message_id").and_then(Value::as_str))
        .map(str::to_string);
    let open_chat_id = context
        .and_then(|c| c.get("open_chat_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(CardAction {
        operator_open_id: operator_open_id.to_string(),
        fingerprint,
        token,
        open_message_id,
        open_chat_id,
    })
}

/// 流式回复卡片的占位文案(Start 时用户先看到的)。
const PLACEHOLDER: &str = "思考中…";

/// 终稿超过该字符数(按 Unicode 字符计,非字节)时分片为多条文本消息。
const CARD_CHAR_LIMIT: usize = 4000;

/// 飞书自建应用配置。
///
/// - `app_id` / `app_secret`:开放平台后台的凭据。
/// - `base_url`:**测试覆盖字段**(对齐 wecom.rs 的 ws_url 先例)。生产传
///   `None`(用官方 https://open.feishu.cn );可指向私有网关做联调。
///   注意:WS 长连接的 endpoint 协商在 SDK 内部硬编码走官方域名,
///   该字段只影响 REST 调用(message create / card patch)。
/// - `locale`:出站文案语言(2026-08-22 P2,授权卡片标题/按钮)。
///   由接线层(channel_start)按 `args.locale` 解析传入。
#[derive(Clone, Debug)]
pub struct FeishuConfig {
    pub app_id: String,
    pub app_secret: String,
    pub base_url: Option<String>,
    /// **测试覆盖字段**(对齐 wecom `ws_url` 先例):非 None 时 WS 端点
    /// 协商改用该 URL;生产恒 None(`ENDPOINT_URL`)。
    pub ws_endpoint_url: Option<String>,
    pub locale: Locale,
}

/// 解析 `im.message.receive_v1` 事件的结果(2026-09-05 review,
/// 替代原先的 `Option<InboundMessage>` —— 「非 text 静默丢」与
/// 「open_id null 零留痕」两个盲区由此拆开)。
pub(crate) enum FeishuInbound {
    /// 成功提取出文本(text 直取 / post 富文本递归提取),走正常管线。
    Message(InboundMessage),
    /// 消息事件合法但类型无法提取文本(图片 / 文件 / 合并转发 / 表情
    /// 等):带齐准入与回复路由所需字段,由接线层回复提示文本
    /// (per-chat 冷却,见 `super::notice`)。
    Unsupported(super::UnsupportedContent),
    /// sender.open_id 缺失或为 null(应用未开通「获取用户 user ID」
    /// 权限时平台下发 null):准入无从判定只能丢弃;调用方负责观测
    /// 留痕(此前静默丢弃,零留痕)。
    MissingSender,
}

/// 解析 `im.message.receive_v1` 事件。
///
/// pub(crate):WS 收事件通道自研后(feishu_ws.rs,2026-08-22),本函数
/// 是该通道唯一的事件解析入口 —— 与单测覆盖的是同一条路径,无第二
/// 解析实现。
///
/// - `InboundMessage.sender` 携带发送者 open_id(ou_ 前缀):chat_id
///   是会话标识(p2p/群聊共享),spec §3.3 的按用户准入 allowlist
///   靠 sender 过滤 —— 不能丢弃(fix round 1)。
/// - 非本事件类型 / content 内层 JSON 无法解析的,一律返回 None。
/// - text 直取 `content.text`;post 富文本经 [`extract_post_text`]
///   递归提取纯文本(2026-09-05 review:此前 post 与图片一样静默丢);
///   其余类型(image/file/sticker/merge_forward/audio…)返回
///   [`FeishuInbound::Unsupported`];post 提取为空(如纯图富文本)
///   同样按 Unsupported 处理,让用户知道「不支持」而不是「没反应」。
pub(crate) fn parse_feishu_event(text: &str) -> Option<FeishuInbound> {
    let v: Value = serde_json::from_str(text).ok()?;
    let header = v.get("header")?;
    if header.get("event_type")?.as_str()? != EVENT_TYPE {
        return None;
    }
    let event = v.get("event")?;
    let msg = event.get("message")?;
    let msg_type = msg.get("message_type")?.as_str()?.to_string();
    let chat_id = msg.get("chat_id")?.as_str()?.to_string();
    let msg_id = msg
        .get("message_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // 发送者 open_id:缺失 / null 时整个事件只能丢弃(准入无从判定)。
    let sender = event
        .get("sender")
        .and_then(|s| s.get("sender_id"))
        .and_then(|sid| sid.get("open_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(sender) = sender else {
        return Some(FeishuInbound::MissingSender);
    };
    // 文本提取:text 直取,post 递归提取;其余类型不支持。
    let extracted = match msg_type.as_str() {
        "text" => {
            // message.content 是 JSON 转义字符串:"{\"text\":\"...\"}"。
            let content: Value = serde_json::from_str(msg.get("content")?.as_str()?).ok()?;
            let raw = content.get("text")?.as_str()?;
            Some(strip_mention_prefix(raw))
        }
        "post" => {
            let content: Value = serde_json::from_str(msg.get("content")?.as_str()?).ok()?;
            // 提取为空(纯图 / 纯附件富文本)→ 按不支持处理。
            extract_post_text(&content).filter(|t| !t.trim().is_empty())
        }
        _ => None,
    };
    match extracted {
        Some(text) => Some(FeishuInbound::Message(InboundMessage {
            kind: ChannelKind::Feishu,
            chat_id,
            msg_id,
            text,
            sender,
        })),
        None => Some(FeishuInbound::Unsupported(super::UnsupportedContent {
            kind: ChannelKind::Feishu,
            chat_id,
            msg_id,
            msg_type,
            sender,
        })),
    }
}

/// 从 post 富文本 content 提取纯文本(2026-09-05 review)。
///
/// post 的 content 形状:`{"post": {"zh_cn": {"title": ..., "content":
/// [[{"tag":"text","text":"…"}, {"tag":"a","text":"…","href":…}, …]]}}}`
/// —— 段落数组的数组。locale 键按 zh_cn → en_us → 首个对象值选取;
/// title 非空时置顶。段内只收集 `text` / `a`(链接显示文本)节点的
/// text;`at` 段有 user_name 时以「@名字」保留上下文(空则跳过);
/// img / media 等无法提取的段静默跳过(调用方在整体提取为空时按
/// Unsupported 回复提示)。段落之间补换行。
fn extract_post_text(content: &Value) -> Option<String> {
    let post = content.get("post")?.as_object()?;
    let body = post
        .get("zh_cn")
        .or_else(|| post.get("en_us"))
        .or_else(|| post.values().find(|v| v.is_object()))?;
    let mut paragraphs: Vec<String> = Vec::new();
    if let Some(title) = body.get("title").and_then(Value::as_str) {
        let title = title.trim();
        if !title.is_empty() {
            paragraphs.push(title.to_string());
        }
    }
    let content_arr = body.get("content")?.as_array()?;
    for para in content_arr {
        let mut segs: Vec<String> = Vec::new();
        collect_post_segment_texts(para, &mut segs);
        let line = segs.concat();
        if !line.trim().is_empty() {
            paragraphs.push(line);
        }
    }
    if paragraphs.is_empty() {
        return None;
    }
    Some(paragraphs.join("\n"))
}

/// 递归收集 post 段落的文本节点(text / a 的 text 字段,at 的
/// user_name)。段落理论上是平铺数组,递归是防御平台形状漂移。
fn collect_post_segment_texts(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Array(arr) => {
            for item in arr {
                collect_post_segment_texts(item, out);
            }
        }
        Value::Object(obj) => match obj.get("tag").and_then(Value::as_str) {
            Some("text") | Some("a") => {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    out.push(t.to_string());
                }
            }
            Some("at") => {
                if let Some(name) = obj.get("user_name").and_then(Value::as_str) {
                    let name = name.trim();
                    if !name.is_empty() {
                        out.push(format!("@{name} "));
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }
}

/// 剥掉群里 @机器人 的占位符前缀:"@_user_1 帮我看看" → "帮我看看"。
///
/// 飞书把 @提及 渲染成 `@_user_N`(N 为数字)占位符嵌在 text 里;
/// p2p 单聊无此前缀,原样保留。v1 简化:只剥首个占位符且不校验它是否
/// 指向本机器人(取舍同 wecom.rs::strip_at_prefix)。整条只有占位符时
/// 剥完剩空串。
fn strip_mention_prefix(content: &str) -> String {
    let trimmed = content.trim_start();
    let Some(rest) = trimmed.strip_prefix("@_user_") else {
        return trimmed.to_string();
    };
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return trimmed.to_string();
    }
    rest[digits..].trim_start().to_string()
}

/// 构造流式回复卡片的 JSON 内容(config + markdown 元素,飞书卡片 2.0
/// 之前的经典 schema,PATCH 接口原样接受)。
fn streaming_card(content: &str) -> Value {
    json!({
        "config": { "wide_screen_mode": true },
        "elements": [ { "tag": "markdown", "content": content } ],
    })
}

/// 授权请求类型码(events_sink 的 GrantRequest.title)→ 卡片标题文案。
/// sink 只传类型码("tw"/"ce"),locale 文案全部集中在渲染层(本模块)。
fn grant_title(type_code: &str, locale: Locale) -> String {
    match (type_code, locale.is_zh()) {
        ("tw", true) => "terminal_write 授权请求".into(),
        ("tw", false) => "terminal_write authorization".into(),
        ("ce", true) => "agent_config 修改授权请求".into(),
        ("ce", false) => "agent_config edit authorization".into(),
        (other, _) => other.to_string(),
    }
}

/// 批准/拒绝按钮文案(zh:批准/拒绝;en:Approve/Deny)。
fn grant_button_labels(locale: Locale) -> (&'static str, &'static str) {
    if locale.is_zh() {
        ("批准", "拒绝")
    } else {
        ("Approve", "Deny")
    }
}

/// 构造授权请求卡片(2026-08-22 P2):[`streaming_card`] 同款 legacy
/// schema(config + elements),markdown 正文(标题 + 裸数据详情)后
/// 追加一个 action 元素,批准/拒绝两个按钮。按钮 value = 指纹 JSON +
/// `"d":"allow"` / `"d":"deny"` —— 指纹先 parse 成 Value 再 insert,
/// 不字符串拼接;回调(Task 14)按指纹路由。本函数出中文文案(brief
/// 锁定);英文路径走 [`grant_card_with_labels`]。
fn grant_card(title: &str, detail: &str, fingerprint: &str) -> Value {
    grant_card_with_labels(title, detail, fingerprint, "批准", "拒绝")
}

/// [`grant_card`] 的按钮文案可配版:transport 按 `FeishuConfig.locale`
/// 选文案后调用。指纹 parse 失败时以空对象为底(按钮仍带出决议,
/// 回调侧 parse 会拒收,fail closed)。
fn grant_card_with_labels(
    title: &str,
    detail: &str,
    fingerprint: &str,
    approve: &str,
    deny: &str,
) -> Value {
    let mut allow_value: Value = serde_json::from_str(fingerprint).unwrap_or_else(|_| json!({}));
    allow_value["d"] = "allow".into();
    let mut deny_value: Value = serde_json::from_str(fingerprint).unwrap_or_else(|_| json!({}));
    deny_value["d"] = "deny".into();
    json!({
        "config": { "wide_screen_mode": true },
        "elements": [
            { "tag": "markdown", "content": format!("**{title}**\n\n{detail}") },
            {
                "tag": "action",
                "actions": [
                    {
                        "tag": "button",
                        "text": { "tag": "plain_text", "content": approve },
                        "type": "primary",
                        "value": allow_value,
                    },
                    {
                        "tag": "button",
                        "text": { "tag": "plain_text", "content": deny },
                        "type": "default",
                        "value": deny_value,
                    },
                ],
            },
        ],
    })
}

/// chat_id → 当前回复上下文。元组首元素是**本轮 turn 的代次**
/// (final review F1):Start 登记新代次,Delta/Finish/Error 代次不符
/// 直接忽略 —— signal-prev 取消旧 turn 后两 turn 短暂重叠是常态路径,
/// 旧 writer 残余的节流窗口更新不得写进新 turn 的卡片上下文。
/// message_id 是 Start 时创建的占位卡片(Delta/Finish 用它做 PATCH
/// 编辑),content 是已推送的累计全文。
///
/// 2026-09-05 review(代次竞态倒挂修复):Start 现在**先在锁内登记
/// 代次再发 REST**(对齐 wecom.rs start_stream 语义),message_id 为
/// None 的窗口是合法的(REST 在途);同 turn 内 Start 被 await 后才
/// 有 Delta(run_im_turn 顺序保证),Delta 不会读到 None。
#[derive(Default)]
struct ChatCtx {
    message_id: Option<String>,
    content: String,
    /// 流式正文超长截断的一次性标记(2026-09-05 review):置位后
    /// 不再重复截断 / 重复记 app_log(每 turn 一条)。
    truncation_noted: bool,
}

/// 流式卡片正文软上限(2026-09-05 review):此前 CARD_CHAR_LIMIT 只在
/// finish_reply 生效,流式期间无保护 —— 长 turn 中途超平台上限后每次
/// PATCH 持续失败、卡片冻结在半途。push_delta 累计正文超过本值即截断
/// 并追加尾部标注;预留空间容纳标注文本(zh/en 取较长者)。
const STREAM_CARD_BODY_LIMIT: usize = CARD_CHAR_LIMIT - 128;

/// 流式正文超长截断的尾部标注(zh/en,与授权卡片双语惯例一致)。
fn stream_truncated_tail(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "\n\n…(内容过长已截断,完整回复稍后分段发送)"
    } else {
        "\n\n… (truncated — the full reply will be sent in parts when finished)"
    }
}

/// 被新消息取代的空回复收尾文案(空 Interrupted / 迟到旧 Start 的
/// 孤儿占位卡 PATCH 用)。
fn superseded_note(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "(该回复已被新消息取代)"
    } else {
        "(This reply was superseded by a newer message)"
    }
}

/// 中断标记(Interrupted 有半截正文时附在尾部)。
fn interrupted_marker(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "(已中断)"
    } else {
        "(Interrupted)"
    }
}

/// 空 Finish(非 abort 的空回复)的占位卡收尾文案。
fn empty_reply_note(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "(本次回复为空)"
    } else {
        "(Empty reply)"
    }
}

/// 错误文本发送失败后的降级补发文案(不含错误详情,2026-09-05
/// review:详情文本本身可能触发平台校验失败,降级文案保证用户至少
/// 收到一条「出错了」)。
fn error_fallback_text(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "⚠️ kaya 出错了,详情见 kaya 桌面端。"
    } else {
        "⚠️ kaya ran into an error — see the kaya desktop app for details."
    }
}

/// `OutboundUpdate::ErrorNoDetail`(LLM 异常收尾但无错误详情)的收尾
/// 文案(2026-09-07,review round-4 I-5):sink 只发语义变体,locale
/// 文案集中在渲染层(与 interrupted_marker 同一惯例)。
fn no_detail_error_text(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "⚠️ LLM 出错了(无详情),本轮已结束 —— 请重试。"
    } else {
        "⚠️ The LLM hit an error (no details) — this turn has ended; please try again."
    }
}

/// 飞书渠道的出站传输实现。持有 REST 客户端句柄;与 bot 循环共用同一个
/// `LarkClient` 时(Config 内部 token_manager 是 Arc),自动共享
/// tenant_access_token 缓存,不会重复取 token。`locale` 决定授权卡片
/// 等出站文案的语言(2026-08-22 P2,取自 `FeishuConfig.locale`)。
/// 飞书 tenant_access_token 无效/过期的业务错误码文本(SDK 错误
/// Display 形态:`API error: ... (code: 99991663)`;raw 路径
/// `patch_card` 的错误文案同样含 `code=99991663`)。
const INVALID_TOKEN_CODE_TEXT: &str = "99991663";

/// 传输层失败(SDK `HTTP request failed: ...`,连接重置 / 超时 /
/// 响应丢失)的重试间隔。macOS 合盖唤醒后网络栈未就绪的首发失败
/// 由这一次重试兜底(2026-09-05,见 `outbound_retry` 头注释)。
const TRANSPORT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// 错误文本是否属于「tenant token 无效/过期」。
fn is_invalid_token_error(err: &str) -> bool {
    err.contains(INVALID_TOKEN_CODE_TEXT)
}

/// 错误文本是否属于传输层失败(请求大概率未送达服务端,配合
/// create 的 uuid 幂等键 / patch 的语义幂等可安全重试)。
/// 「error decoding response body」(2026-09-06):响应体读半途中断
/// (对端半开 / 本机极端负载下读超时)时 reqwest 把错误包在 decode
/// 阶段 —— 同样是传输层瞬断,PATCH 幂等可安全重试;全量测试高负载
/// 下 `delta_beyond_card_limit_is_truncated_with_tail_note` 因此 flake
/// 过一次。
fn is_transport_error(err: &str) -> bool {
    err.contains("HTTP request failed") || err.contains("error decoding response body")
}

/// SDK(open-lark 0.13.2)token 缓存的 key 形态 —— 即其私有函数
/// `tenant_access_token_key(app_id, tenant_key)` 的输出:
/// `app_access_token-{app_id}-{tenant_key}`(自建应用 tenant_key 是
/// 空串,结尾的 `-` 不是笔误)。与 SDK 私有常量的耦合由测试
/// `sdk_tenant_token_cache_key_matches_sdk_storage` 锁死。
fn sdk_tenant_token_cache_key(app_id: &str) -> String {
    format!("app_access_token-{app_id}-")
}

/// 出站 REST client 的代理代次缓存:代理设置变化后,长生命周期的
/// [`FeishuTransport`] 必须换用绑定新代理的 client,不能冻结渠道启动时的
/// 快照(Task 11)。
struct CachedLarkClient {
    generation: u64,
    client: Arc<LarkClient>,
}

pub struct FeishuTransport {
    client: Mutex<CachedLarkClient>,
    /// 仅生产构造器(`with_config`)提供:代次变化时据此重建 client。
    /// `new`(测试 / 显式注入)为 None,保持旧行为。
    rebuild: Option<FeishuConfig>,
    chats: Mutex<HashMap<String, (u64, ChatCtx)>>,
    locale: Locale,
}

impl FeishuTransport {
    pub fn new(client: Arc<LarkClient>, locale: Locale) -> Self {
        Self {
            client: Mutex::new(CachedLarkClient {
                generation: crate::net::proxy::generation(),
                client,
            }),
            rebuild: None,
            chats: Mutex::new(HashMap::new()),
            locale,
        }
    }

    /// 生产构造器:按当前代理代次构造 client,并在代次变化后的下一次
    /// 出站请求重建(fail closed:构造失败时调用方拿到固定用户文案,
    /// 绝不静默复用旧代理 client)。
    pub fn with_config(cfg: &FeishuConfig, locale: Locale) -> Result<Self, String> {
        let generation = crate::net::proxy::generation();
        let client = Arc::new(build_lark_client(cfg)?);
        Ok(Self {
            client: Mutex::new(CachedLarkClient { generation, client }),
            rebuild: Some(cfg.clone()),
            chats: Mutex::new(HashMap::new()),
            locale,
        })
    }

    /// 取绑定当前代理代次的 client(代次变化则重建并回填缓存)。
    async fn client(&self) -> Result<Arc<LarkClient>, String> {
        // 所有锁等待都先完成,随后在同一锁内同步比较/重建/返回;不得读完
        // generation再await缓存锁,也不得建完client再await回填锁。
        let mut cached = self.client.lock().await;
        let generation = crate::net::proxy::generation();
        if cached.generation == generation || self.rebuild.is_none() {
            return Ok(cached.client.clone());
        }
        let mut client = build_lark_client(self.rebuild.as_ref().unwrap())?;
        // 只换transport,保留SDK token缓存与TTL。换代理不等于换应用身份,
        // 也不能把正在等token/cache锁的其他请求指向已孤立的旧缓存。
        client.config.token_manager = cached.client.config.token_manager.clone();
        client.config.app_ticket_manager = cached.client.config.app_ticket_manager.clone();
        client.im = open_lark::service::im::ImService::new(Arc::new(client.config.clone()));
        let client = Arc::new(client);
        *cached = CachedLarkClient {
            generation,
            client: client.clone(),
        };
        Ok(client)
    }

    /// 发一条文本消息(receive_id_type=chat_id,p2p/群聊通用)。
    ///
    /// pub:即发即弃推送(`ChannelTransport::push_text`,Task 4 镜像对齐)
    /// 与 Finish 降级 / Error 文案共用本路径 —— 它不读不写 chats 卡片
    /// 表,与在途 turn 的流式卡片互不干扰。
    pub async fn send_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
        // uuid 幂等键:两次尝试共用同一 uuid,平台侧「1 小时内同 uuid
        // 至多成功一条」,传输层重试不会重复送达。
        let uuid = uuid::Uuid::new_v4().to_string();
        self.outbound_retry(|| self.send_text_once(chat_id, text, &uuid))
            .await
    }

    async fn send_text_once(&self, chat_id: &str, text: &str, uuid: &str) -> Result<(), String> {
        let body = CreateMessageRequestBody::builder()
            .receive_id(chat_id)
            .msg_type("text")
            .content(json!({ "text": text }).to_string())
            .uuid(uuid)
            .build();
        self.create_message_once(&body).await.map(|_| ())
    }

    /// 自建应用消息create与PATCH统一由本层控制实际发送。SDK create会在
    /// tenant token等待前冻结RequestBuilder,收到10012还会暗发app_ticket
    /// 请求;该流程属于不支持的marketplace模式,且不会重发原消息。
    /// 这里保留UUID幂等、业务码和message_id回执,10012明确失败不额外出票。
    async fn create_message_once(&self, body: &CreateMessageRequestBody) -> Result<String, String> {
        let token = self.tenant_token(false).await?;
        let client = self.client().await?;
        let resp = client
            .config
            .http_client
            .post(format!(
                "{}/open-apis/im/v1/messages",
                client.config.base_url
            ))
            .query(&[("receive_id_type", "chat_id")])
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|e| format!("feishu 发送消息失败: HTTP request failed: {e}"))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("feishu 发送消息失败: error decoding response body: {e}"))?;
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if !status.is_success() || code != 0 {
            let msg = body.get("msg").and_then(Value::as_str).unwrap_or("unknown");
            return Err(format!(
                "feishu 发送消息失败: HTTP {status} code={code} msg={msg}"
            ));
        }
        body.pointer("/data/message_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "feishu 发送消息响应缺少 message_id".into())
    }

    /// 出站 REST 调用的统一重试(2026-09-05 睡眠唤醒丢回复事故):
    ///
    /// 背景:open-lark 0.13.2 的 token 缓存(`QuickCache`)用单调时钟
    /// `Instant` 记过期时刻,而 macOS 睡眠期间单调时钟冻结;飞书
    /// tenant_access_token 按墙钟 2h 过期 —— 唤醒后 SDK 缓存自认为
    /// 「还有效」,持续把已过期 token 发给平台,所有 REST 出站以
    /// 99991663 失败,最长持续 ~117 分钟(缓存单调寿命 7200-180s)
    /// 才自愈;WS 入站不经过 token,所以表现为「kaya 能收到飞书
    /// 消息、回复却发不出去」。SDK 对 99991663 既不失效缓存也不重试。
    ///
    /// 行为(两种可恢复失败各重试**一次**,其余错误原样上抛):
    /// - token 失效(99991663):绕过 SDK 缓存直取新 token 并覆写
    ///   缓存(`force_refresh_tenant_token`),随后原样重试 ——
    ///   首次失败平台已拒绝,无重复送达风险;
    /// - 传输层失败(未送达/响应丢失):间隔 [`TRANSPORT_RETRY_DELAY`]
    ///   重试 —— 合盖唤醒后网络栈未就绪的瞬断由此兜底。`attempt`
    ///   必须幂等(create 带 uuid 幂等键 / patch 语义幂等)。已知取舍:
    ///   若首发实际已送达只是响应丢失,重试的同 uuid 请求会被平台
    ///   「1 小时同 uuid 至多成功一条」拒掉,表现为报错但消息其实
    ///   已送达 —— 可接受,否则就是重复送达。
    ///
    /// 恢复动作(强刷 / 重试)各打一行 eprintln:成功恢复不写
    /// app_log(本模块约定,防测试污染),但不能完全无痕,否则
    /// 复发时无法区分「修复在生效,每天触发几次」与「从未触发」。
    async fn outbound_retry<T, F, Fut>(&self, attempt: F) -> Result<T, String>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, String>>,
    {
        match attempt().await {
            Err(e) if is_invalid_token_error(&e) => {
                eprintln!("[channel] feishu 出站 99991663(tenant token 失效),强制刷新后重试一次");
                if let Err(re) = self.force_refresh_tenant_token().await {
                    // 强刷失败时把原始 99991663 一并带出,否则排查时
                    // 只剩刷新错误、丢失「token 失效」这个起点。
                    return Err(format!("{re}(原始错误: {e})"));
                }
                attempt().await
            }
            Err(e) if is_transport_error(&e) => {
                eprintln!(
                    "[channel] feishu 出站传输层失败,{TRANSPORT_RETRY_DELAY:?} 后重试一次: {e}"
                );
                tokio::time::sleep(TRANSPORT_RETRY_DELAY).await;
                attempt().await
            }
            r => r,
        }
    }

    /// 绕过 SDK 缓存直接换取新 tenant_access_token,并覆写 SDK 的
    /// 共享缓存(后续请求直接命中新token)。仅在[`outbound_retry`]判定
    /// 99991663后强刷;常规路径读同一缓存,不增加取token请求量。
    async fn force_refresh_tenant_token(&self) -> Result<(), String> {
        self.tenant_token(true).await.map(|_| ())
    }

    /// 复用SDK缓存格式与expire-180s TTL,但不调用SDK的隐式网络分支。
    /// manager/cache锁等待在前,选择当前client在后;冷token与99991663
    /// 强刷都走同一路径。持锁到缓存写回,与旧SDK一样合并并发冷读取。
    async fn tenant_token(&self, force: bool) -> Result<String, String> {
        let previous = self.client().await?;
        let manager = previous.config.token_manager.lock().await;
        let cache = manager.get_cache();
        let mut cache = cache.write().await;
        let key = sdk_tenant_token_cache_key(&previous.config.app_id);
        if !force {
            if let Some(token) = cache.get(&key).filter(|token| !token.is_empty()) {
                return Ok(token);
            }
        }
        // 直到所有可能等待都完成后才选HTTP出口。kaya只支持自建应用,
        // 不发送marketplace app_ticket请求。
        let client = self.client().await?;
        let config = &client.config;
        let body: Value = config
            .http_client
            .post(format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                config.base_url
            ))
            .json(&json!({"app_id": config.app_id, "app_secret": config.app_secret}))
            .send()
            .await
            .map_err(|e| format!("feishu 取 tenant token 失败: HTTP request failed: {e}"))?
            .json()
            .await
            .map_err(|e| {
                format!("feishu 取 tenant token 失败: error decoding response body: {e}")
            })?;
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = body.get("msg").and_then(Value::as_str).unwrap_or("unknown");
            return Err(format!(
                "feishu 取 tenant token 失败: code={code} msg={msg}"
            ));
        }
        let token = body
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| "feishu 取 tenant token 响应缺少 token".to_string())?
            .to_string();
        let expire = body.get("expire").and_then(Value::as_i64).unwrap_or(7200);
        cache.set(&key, token.clone(), (expire - 180).max(60) as i32);
        Ok(token)
    }

    /// 用累计全文刷新流式卡片的 markdown 元素。
    ///
    /// 2026-08-22 起不走 SDK 的 `message_card::patch`:它把请求体序列化成
    /// `{"card": {...}}`,而 PATCH /im/v1/messages/:message_id 平台侧要求
    /// `{"content": "<卡片 JSON 字符串>"}`——SDK 的 body shape 是错的,
    /// 平台返回 99992402 "content is required"。SDK 的 Transport/ApiRequest
    /// 关键字段是 pub(crate) 外部拼不了 PATCH,故取 tenant token(共享
    /// SDK 缓存)后用 config.http_client 直发;业务错误码在 JSON body 里,
    /// 必须显式检查 code。
    /// 卡片 PATCH 包装:经 [`outbound_retry`] 统一重试(99991663
    /// 强刷 token / 传输层瞬断;PATCH 同 content 覆写,语义幂等)。
    async fn patch_card(&self, message_id: &str, content: &str) -> Result<(), String> {
        self.outbound_retry(|| self.patch_card_once(message_id, content))
            .await
    }

    async fn patch_card_once(&self, message_id: &str, content: &str) -> Result<(), String> {
        let token = self.tenant_token(false).await?;
        let client = self.client().await?;
        let config = &client.config;
        let resp = config
            .http_client
            .patch(format!(
                "{}/open-apis/im/v1/messages/{message_id}",
                config.base_url
            ))
            .bearer_auth(token)
            .json(&json!({ "content": streaming_card(content).to_string() }))
            .send()
            .await
            .map_err(|e| format!("feishu 更新流式卡片失败: {e}"))?;
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("feishu 更新流式卡片响应解析失败: {e}"))?;
        let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            let msg = body.get("msg").and_then(Value::as_str).unwrap_or("unknown");
            return Err(format!("feishu 更新流式卡片失败: code={code} msg={msg}"));
        }
        Ok(())
    }

    /// 发一张交互卡片(msg_type=interactive),返回平台 message_id。
    /// Start 占位卡片与授权请求卡片(GrantRequest,2026-08-22 P2)共用
    /// 本发送路径;是否登记进 chats 流式卡片表由调用方决定。
    async fn create_card_message(&self, chat_id: &str, card: Value) -> Result<String, String> {
        // uuid 幂等键:同 send_text(重试不会重复发卡片)。
        let uuid = uuid::Uuid::new_v4().to_string();
        self.outbound_retry(|| self.create_card_message_once(chat_id, &card, &uuid))
            .await
    }

    async fn create_card_message_once(
        &self,
        chat_id: &str,
        card: &Value,
        uuid: &str,
    ) -> Result<String, String> {
        let body = CreateMessageRequestBody::builder()
            .receive_id(chat_id)
            .msg_type("interactive")
            .content(card.to_string())
            .uuid(uuid)
            .build();
        self.create_message_once(&body).await
    }

    /// Start:发交互卡片占位,登记 (generation, ctx) —— 新代次无条件
    /// 覆盖旧代次(旧 turn 的后续更新自此全部被守卫拦下)。
    ///
    /// 2026-09-05 review(代次竞态倒挂修复,对齐 wecom.rs:194-213
    /// 「锁内先登记代次再发送」语义):此前先 await create_card_message
    /// 成功后才 insert 代次 —— signal-prev 场景两个 turn 的 Start 并发
    /// 时 insert 顺序 = REST 完成顺序,后到的旧代次会覆盖新代次,导致
    /// 新 turn 整轮 Delta/Finish/Error 被守卫静默吞掉 + 两张「思考中…」
    /// 死卡。现在的顺序:
    ///
    /// 1. 锁内先登记代次(占位,message_id 待定)。表里已是**更高**
    ///    代次 → 本 Start 是迟到的旧 turn:不登记、不发卡、直接 Ok
    ///    (该 turn 的后续更新本就会被守卫拦下,发卡只会多一张死卡)。
    /// 2. REST 创建占位卡片。失败时仅当代次仍是本 turn 才删条目
    ///    (CAS,别把接管的新 turn 条目误删),错误原样上抛。
    /// 3. 回填 message_id,同样 CAS:代次已被新 turn 顶掉则本卡片是
    ///    孤儿 —— 尽力 PATCH 成「已被新消息取代」收尾(不留死卡),
    ///    条目不动。
    async fn start_card(&self, chat_id: &str, generation: u64) -> Result<(), String> {
        {
            let mut chats = self.chats.lock().await;
            // matches! 立即结束借用,后随 insert 无借用冲突。
            if matches!(chats.get(chat_id), Some((gen, _)) if *gen > generation) {
                // 迟到的旧 Start(其 REST 尚未发出):直接放弃。
                drop(chats);
                self.note_guard_miss(chat_id, generation, "start", "stale_gen")
                    .await;
                return Ok(());
            }
            chats.insert(chat_id.to_string(), (generation, ChatCtx::default()));
        }
        let message_id = match self
            .create_card_message(chat_id, streaming_card(PLACEHOLDER))
            .await
        {
            Ok(id) => id,
            Err(e) => {
                // CAS 清理:仅当代次仍属本 turn 才删条目。
                let mut chats = self.chats.lock().await;
                if matches!(chats.get(chat_id), Some((gen, _)) if *gen == generation) {
                    chats.remove(chat_id);
                }
                return Err(e);
            }
        };
        let mut chats = self.chats.lock().await;
        // matches! 立即结束借用,随后 get_mut / drop 无借用冲突。
        let ours = matches!(chats.get(chat_id), Some((gen, _)) if *gen == generation);
        if ours {
            if let Some((_, ctx)) = chats.get_mut(chat_id) {
                ctx.message_id = Some(message_id);
            }
            return Ok(());
        }
        // 代次已被新 turn 接管:本卡片是孤儿,PATCH 成收尾态
        // 防永久「思考中…」(2026-09-05 review 死卡主源之一)。
        drop(chats);
        self.note_guard_miss(chat_id, generation, "start_backfill", "stale_gen")
            .await;
        let _ = self
            .patch_card(&message_id, superseded_note(self.locale))
            .await;
        Ok(())
    }

    /// GrantRequest(2026-08-22 P2):渲染授权卡片直发 —— **不进** chats
    /// 流式卡片表(它不是流式卡片,后续 PATCH 用回调里的
    /// open_message_id,Task 14),也不看代次(授权请求不是 turn 产物,
    /// 与在途流式卡片互不干扰)。title 是类型码("tw"/"ce"),按
    /// `self.locale` 出 zh/en 文案。
    async fn send_grant_card_inner(
        &self,
        chat_id: &str,
        title: &str,
        detail: &str,
        fingerprint: &str,
    ) -> Result<String, String> {
        let card = if self.locale.is_zh() {
            // 中文是默认路径(brief 锁定的 grant_card 三参签名)。
            grant_card(&grant_title(title, self.locale), detail, fingerprint)
        } else {
            let (approve, deny) = grant_button_labels(self.locale);
            grant_card_with_labels(
                &grant_title(title, self.locale),
                detail,
                fingerprint,
                approve,
                deny,
            )
        };
        self.create_card_message(chat_id, card).await
    }

    /// 代次守卫拦下的观测(2026-09-05 review):此前各处守卫早退全部
    /// 静默 Ok,signal-prev 重叠期「更新被吞」零留痕。经
    /// [`super::log_channel_warn`] 节流(60s 同 key 一行),只记标识符
    /// 与静态原因串,不记正文。error 字段带 `what` 前缀 —— 节流键
    /// 由「观测点|渠道|错误文本」复合而成,what 进键后 delta/finish/
    /// error/start 各观测点窗口内互不吞(同 turn 同原因仍去重)。
    async fn note_guard_miss(&self, chat_id: &str, generation: u64, what: &str, reason: &str) {
        super::log_channel_warn(
            "gen_guard_miss",
            "gen_guard_miss",
            json!({
                "kind": "feishu",
                "chat_id": chat_id,
                "generation": generation,
                "what": what,
                "error": format!("{what}:{reason}"),
            }),
        )
        .await;
    }

    /// 取走(移除)该 chat 的当前回复上下文:代次一致才移除并返回,
    /// 否则记节流日志后返回 None(守卫,过期更新不得动新 turn 状态)。
    /// Finish / Interrupted / Error 收尾统一走它 —— 收尾后条目即删,
    /// 不留 (gen, 空 ctx) 残余(2026-09-05 review:此前 finish_reply
    /// 只清 message_id/content 留残余,send_error 却删条目,两侧
    /// 收尾语义不对称)。
    async fn take_current_ctx(
        &self,
        chat_id: &str,
        generation: u64,
        what: &str,
    ) -> Option<ChatCtx> {
        let mut chats = self.chats.lock().await;
        let hit = matches!(chats.get(chat_id), Some((gen, _)) if *gen == generation);
        if hit {
            return chats.remove(chat_id).map(|(_, ctx)| ctx);
        }
        let reason = if chats.contains_key(chat_id) {
            "stale_gen"
        } else {
            "no_ctx"
        };
        drop(chats);
        self.note_guard_miss(chat_id, generation, what, reason)
            .await;
        None
    }

    /// Delta:追加增量并以累计全文刷新同一张卡片(代次不符则忽略)。
    ///
    /// message_id 与 content 必须在**同一次**锁内取出:此前先取
    /// message_id 放锁、再二次 `chats.lock()` 重读 content 的写法有
    /// 一个跨 turn 污染窗口 —— 两次取锁之间插入新 turn 的 Start,
    /// 重读到的就是新 turn 的 content,会被 PATCH 到旧 turn 的卡片上。
    ///
    /// 2026-09-05 review(流式期间的长度上限保护):累计正文超过
    /// [`STREAM_CARD_BODY_LIMIT`] 即截断并追加「内容过长」尾部标注,
    /// 此后增量不再进卡片(Finish 仍发完整分片)—— 此前长 turn 中途
    /// 超平台上限后每次 PATCH 持续失败、卡片冻结在半途。截断每 turn
    /// 记一条一次性 app_log(truncation_noted)。
    async fn push_delta(&self, chat_id: &str, generation: u64, delta: &str) -> Result<(), String> {
        let mut truncated_now = false;
        let (message_id, content) = {
            let mut chats = self.chats.lock().await;
            // 编译器不做「pair == None ⇒ 已赋值」的值关联流分析,给默认值。
            let mut miss_reason = "unknown";
            let pair = match chats.get_mut(chat_id) {
                Some((gen, ctx)) if *gen == generation => {
                    if !ctx.truncation_noted {
                        ctx.content.push_str(delta);
                        if ctx.content.chars().count() > STREAM_CARD_BODY_LIMIT {
                            // 截断到软上限(按 Unicode 字符,不切半个字符)
                            // + 尾部标注;后续 Delta 不再进卡片。
                            ctx.content = ctx
                                .content
                                .chars()
                                .take(STREAM_CARD_BODY_LIMIT)
                                .collect::<String>()
                                + stream_truncated_tail(self.locale);
                            ctx.truncation_noted = true;
                            truncated_now = true;
                        }
                    }
                    // 已截断:后续增量不进卡片(Finish 仍发完整分片)。
                    Some((ctx.message_id.clone(), ctx.content.clone()))
                }
                Some(_) => {
                    miss_reason = "stale_gen";
                    None
                }
                None => {
                    miss_reason = "no_ctx";
                    None
                }
            };
            drop(chats);
            match pair {
                // 过期 / 无活跃回复:节流记日志后忽略(writer 侧吞 Ok 继续)。
                None => {
                    self.note_guard_miss(chat_id, generation, "delta", miss_reason)
                        .await;
                    return Ok(());
                }
                Some(pair) => pair,
            }
        };
        if truncated_now {
            super::log_channel_warn(
                "feishu_stream_truncated",
                "feishu_stream_truncated",
                json!({
                    "kind": "feishu",
                    "chat_id": chat_id,
                    "error": format!("流式卡片正文超 {STREAM_CARD_BODY_LIMIT} 字符,已截断"),
                }),
            )
            .await;
        }
        // message_id 为 None 是合法瞬态(Start 登记后 REST 在途),但
        // 同 turn 内 Start 被 await 后才发 Delta(run_im_turn 顺序保证),
        // 到这里的 None 只可能是跨 turn 残留 —— 防御性报错不 panic。
        let message_id =
            message_id.ok_or_else(|| format!("feishu: chat {chat_id} 占位卡片 id 缺失"))?;
        self.patch_card(&message_id, &content).await
    }

    /// Finish(full):以载荷(累计全文)为准出终稿。
    /// - 空载荷(2026-09-05 review:此前直接跳过,占位卡永久停在
    ///   「思考中…」,signal-prev 连发 N 条消息 = N-1 张死卡):把占位
    ///   卡 PATCH 成收尾态(「本次回复为空」),无卡片则不动;
    /// - ≤4000 字符:卡片原地刷成终稿(占位卡片 id 缺失时降级发文本);
    /// - 超过 4000 字符:卡片改成分段说明,正文分片发多条文本消息。
    ///
    /// 分片发送不再中途放弃(2026-09-05 review:此前循环里 `?` 直接
    /// 返回,第 k 片失败后续分片全丢,用户看到的是「话说一半」):
    /// 单片失败记节流日志后继续尝试剩余分片,最后把首个错误上抛
    /// (writer 侧据此记 app_log / 降级补发)。
    ///
    /// 收尾后移除该 chat 的上下文(与 send_error 对齐),下次 Start
    /// 另起新卡片。代次不符的 Finish 节流记日志后忽略。
    async fn finish_reply(&self, chat_id: &str, generation: u64, full: &str) -> Result<(), String> {
        let Some(ctx) = self.take_current_ctx(chat_id, generation, "finish").await else {
            return Ok(());
        };
        let message_id = ctx.message_id;
        if full.is_empty() {
            // 空 Finish 收尾:占位卡 PATCH 成收尾态,不留「思考中…」。
            return match message_id.as_deref() {
                Some(id) => self.patch_card(id, empty_reply_note(self.locale)).await,
                None => Ok(()),
            };
        }
        if full.chars().count() <= CARD_CHAR_LIMIT {
            return match message_id.as_deref() {
                Some(id) => self.patch_card(id, full).await,
                None => self.send_text(chat_id, full).await,
            };
        }
        if let Some(id) = message_id.as_deref() {
            // 说明文案本身极短,patch 失败也不阻断正文分片。
            let note = format!("回复较长({} 字符),已分段发送 ⬇️", full.chars().count());
            let _ = self.patch_card(id, &note).await;
        }
        let mut first_err: Option<String> = None;
        for chunk in split_text_chunks(full, CARD_CHAR_LIMIT) {
            if let Err(e) = self.send_text(chat_id, &chunk).await {
                // 单片失败:节流记日志后继续尝试剩余分片,最后统一报告。
                // (as_str 借用不 move:错误本体留给 first_err 上抛。)
                super::log_channel_warn(
                    "feishu_finish_chunk_failed",
                    "feishu_finish_chunk_failed",
                    json!({
                        "kind": "feishu",
                        "chat_id": chat_id,
                        "error": e.as_str(),
                    }),
                )
                .await;
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            None => Ok(()),
            Some(e) => Err(format!("feishu 分片发送部分失败(首错): {e}")),
        }
    }

    /// Interrupted(full,2026-09-05 review):被打断的 turn 的收尾 —
    /// 此前 abort 轮映射成普通 Finish,占位卡被刷成「假装正常完成」
    /// (或空载荷时永久「思考中…」)。现在:
    /// - 有半截正文:卡片 PATCH 成「正文 + (已中断)」标记;
    /// - 空载荷:卡片 PATCH 成「该回复已被新消息取代」收尾说明;
    /// - 无卡片(Start 未成功):半截正文降级发文本,空载荷不动。
    /// 代次不符(signal-prev 重叠期旧 turn 的残余)节流记日志后忽略。
    async fn interrupt_reply(
        &self,
        chat_id: &str,
        generation: u64,
        full: &str,
    ) -> Result<(), String> {
        let Some(ctx) = self
            .take_current_ctx(chat_id, generation, "interrupted")
            .await
        else {
            return Ok(());
        };
        let message_id = ctx.message_id;
        if full.is_empty() {
            return match message_id.as_deref() {
                Some(id) => self.patch_card(id, superseded_note(self.locale)).await,
                None => Ok(()),
            };
        }
        let marked = format!("{full}\n\n{}", interrupted_marker(self.locale));
        match message_id.as_deref() {
            // 半截正文可能超长:复用流式软上限截断(截断语义对终态同样
            // 成立 —— 完整内容本会由后续 turn / 桌面端承载)。
            Some(id) => {
                let capped = if marked.chars().count() > CARD_CHAR_LIMIT {
                    marked
                        .chars()
                        .take(STREAM_CARD_BODY_LIMIT)
                        .collect::<String>()
                        + stream_truncated_tail(self.locale)
                } else {
                    marked
                };
                self.patch_card(id, &capped).await
            }
            None => self.send_text(chat_id, &marked).await,
        }
    }

    /// 测试注入点:跳过 Start 的占位卡片创建(HTTP),直接登记代次与
    /// 伪卡片 id —— 专供代次守卫的离线回归用。`test-helpers` feature
    /// 让 src-tauri 侧的跨层集成测试也能用(仅 dev/test build 启用)。
    #[cfg(any(test, feature = "test-helpers"))]
    pub async fn seed_chat(&self, chat_id: &str, generation: u64) {
        self.chats.lock().await.insert(
            chat_id.to_string(),
            (
                generation,
                ChatCtx {
                    message_id: Some("om_fake_card".into()),
                    ..ChatCtx::default()
                },
            ),
        );
    }

    /// 测试观察点:(chat_id) → (generation, message_id, content),
    /// 断言守卫对状态的影响。`test-helpers` feature 让 src-tauri 侧的
    /// 跨层集成测试也能用(仅 dev/test build 启用)。
    #[cfg(any(test, feature = "test-helpers"))]
    pub async fn chat_state(&self, chat_id: &str) -> Option<(u64, Option<String>, String)> {
        self.chats
            .lock()
            .await
            .get(chat_id)
            .map(|(gen, ctx)| (*gen, ctx.message_id.clone(), ctx.content.clone()))
    }

    /// Error:清掉流式上下文,给用户一条可读的错误文本消息。
    /// 代次守卫(final review F1):只有代次与当前一致的 Error 才清
    /// 上下文并推送 —— 旧 turn 的 Error 不得动新 turn 的卡片状态,
    /// 也不得把旧 turn 的失败文案推给用户;无活跃上下文时同样忽略
    /// (Error 总在 Start 之后产生,无上下文即过期)。
    ///
    /// 2026-09-05 review:错误文本发送失败此前只有日志( writer 侧)
    /// —— 现在先发详情文本,失败则降级补发一条不含详情的短文案
    /// (详情文本本身可能触发平台校验失败);两次都失败才把错误上抛
    /// (writer 记 app_log)。
    async fn send_error(&self, chat_id: &str, generation: u64, err: &str) -> Result<(), String> {
        if self
            .take_current_ctx(chat_id, generation, "error")
            .await
            .is_none()
        {
            return Ok(());
        }
        match self
            .send_text(chat_id, &format!("⚠️ kaya 出错了\n\n{err}"))
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => self
                .send_text(chat_id, error_fallback_text(self.locale))
                .await
                .map_err(|e2| format!("{e};降级补发亦失败: {e2}")),
        }
    }

    /// `ErrorNoDetail`(review round-4 I-5):无详情可拼,直接发本地化
    /// 收尾文案 —— 不走 `send_error` 的「⚠️ kaya 出错了\n\n{err}」
    /// 包装(双 ⚠️,且该包装仅 zh)。文本是静态短句(降级级内容),
    /// 不再叠加 send_error 的二次降级链;代次守卫与 send_error 同款。
    async fn send_no_detail_error(&self, chat_id: &str, generation: u64) -> Result<(), String> {
        if self
            .take_current_ctx(chat_id, generation, "error")
            .await
            .is_none()
        {
            return Ok(());
        }
        self.send_text(chat_id, no_detail_error_text(self.locale))
            .await
    }
}

#[async_trait::async_trait]
impl ChannelTransport for FeishuTransport {
    async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
        let gen = update.generation;
        match &update.update {
            OutboundUpdate::Start => self.start_card(chat_id, gen).await,
            OutboundUpdate::Delta(delta) => self.push_delta(chat_id, gen, delta).await,
            // 2026-09-05 review:ToolStatus 此前是 no-op,但入站侧用它发
            // 32KiB 截断提示(inbound.rs)—— IM 用户永远看不到。改为
            // 直发一条普通文本;走即发即弃路径、不读 chats 卡片表、不看
            // 代次 —— 截断提示与 Start 同批发出时上下文可能尚未登记
            // (Start 先发 REST 后才回填,代次守卫会误杀)。
            OutboundUpdate::ToolStatus(text) => self.send_text(chat_id, text).await,
            OutboundUpdate::Finish(full) => {
                // 空 Finish 不再跳过(2026-09-05 review):占位卡要 PATCH
                // 成收尾态,不留「思考中…」死卡。详见 finish_reply。
                self.finish_reply(chat_id, gen, full).await
            }
            // 被打断的 turn(2026-09-05 review):卡片收尾成「已中断」/
            // 「已被新消息取代」语义,不假装正常完成。
            OutboundUpdate::Interrupted(full) => self.interrupt_reply(chat_id, gen, full).await,
            OutboundUpdate::Error(err) => self.send_error(chat_id, gen, err).await,
            OutboundUpdate::ErrorNoDetail => self.send_no_detail_error(chat_id, gen).await,
            // 桌面用户输入的镜像回显(2026-08-22):以「你:」前缀文本
            // 单独发一条。不走 chats 卡片表、不看代次 —— 桌面输入不是
            // turn 产物,与在途流式卡片互不干扰。
            OutboundUpdate::UserEcho(text) => {
                self.send_text(chat_id, &format!("你:{}", text)).await
            }
            // 授权请求(2026-08-22 P2):带「批准/拒绝」按钮的交互卡片,
            // 直发不进 chats 卡片表、不看代次(同 UserEcho 的隔离语义)。
            OutboundUpdate::GrantRequest {
                title,
                detail,
                fingerprint,
            } => self
                .send_grant_card_inner(chat_id, title, detail, fingerprint)
                .await
                .map(|_| ()),
        }
    }

    /// 即发即弃文本推送:直发文本消息,不读不写 chats 卡片表 ——
    /// 与在途 turn 的流式卡片状态机完全隔离(避免互踩)。
    async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
        self.send_text(chat_id, text).await
    }

    async fn send_grant_card(
        &self,
        chat_id: &str,
        _generation: u64,
        title: &str,
        detail: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, String> {
        self.send_grant_card_inner(chat_id, title, detail, fingerprint)
            .await
            .map(Some)
    }

    /// 授权卡片决议后的原地收尾(2026-09-06,T13 遗留):把原卡片
    /// PATCH 成「已批准/已拒绝」终态(markdown 卡替换按钮卡,按钮
    /// 消失防重复点击)。复用 patch_card —— 99991663 强刷 / 传输层
    /// 重试随之继承;卡片 PATCH 按 message_id 定位,chat_id 不参与。
    async fn resolve_card_action(
        &self,
        _chat_id: &str,
        message_id: &str,
        resolved_text: &str,
    ) -> Result<(), String> {
        self.patch_card(message_id, resolved_text).await
    }
}

/// 构造 LarkClient(base_url 覆盖仅在显式给出时生效)。
/// pub:src-tauri 接线层(Task 7)需要拿同一个 client 构造
/// [`FeishuTransport`](与 bot 共享 tenant_access_token 缓存)。
///
/// Task 8:出站 REST 与 token refresh 共用**同一个**经应用代理适配器
/// 构造的 `Config.http_client`。不能只改 `LarkClient.config` —— `ImService`
/// 在构造时会把 Config clone 进 v1/v2 service,给 service 留一个直连
/// client 的写法会让 IM 请求绕过代理。这里显式构造 Config + LarkClient
/// (不走 `LarkClient::builder`):builder 的 `with_req_timeout(Some(..))`
/// 会在 `build()` 时重建 `http_client`,静默丢掉代理。
///
/// 代理运行态不可用时返回固定用户文案 fail closed;调用方
/// (`channel_start` / [`run_feishu_bot`])把该错误作为 channel 启动失败
/// 报给用户,而不是带着直连 client 静默启动。
pub fn build_lark_client(cfg: &FeishuConfig) -> Result<LarkClient, String> {
    // 2026-08-31 review W2-1:REST 出站显式 15s 超时(与 WS 端点协商段
    // feishu_ws.rs 的 15s 对齐)—— open-lark 0.13.2 的
    // `Config::req_timeout` 默认 None,TCP 黑洞(对端半开 / 代理丢包)
    // 下 send_update 会无限挂起:writer task 卡死,流式卡片永远停在
    // 中间态,且 FORCED_FINISH_AFTER 兜底也被同一个挂起的 await 挡住。
    // 超时设在 reqwest builder 上(req_timeout 字段只为保持既有观测
    // 契约),避免 `with_req_timeout` 重建 client。
    let http_client = crate::net::proxy_reqwest::build_reqwest12_for(
        crate::net::proxy::ProxyScope::Channels,
        reqwest::Client::builder().timeout(Duration::from_secs(15)),
    )
    .map_err(|_| crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;

    let mut config = open_lark::core::config::Config {
        app_id: cfg.app_id.clone(),
        app_secret: cfg.app_secret.clone(),
        http_client,
        req_timeout: Some(Duration::from_secs(15)),
        ..Default::default()
    };
    if let Some(url) = cfg.base_url.as_deref() {
        config.base_url = url.to_string();
    }
    // config.clone() 与 Arc::new(config) 共享同一个 token_manager /
    // app_ticket_manager(内部 Arc)与 http_client(reqwest Client 内部
    // Arc),token 缓存与代理语义在 LarkClient / ImService 两侧一致。
    //
    // 该结构体字面量假定 open-lark 仅启用 `im` feature(当前 Cargo.toml);
    // 以后启用其他 feature 时必须同步补齐 `LarkClient` 的其余字段
    // (否则编译失败,是故意的 tripwire)。
    Ok(LarkClient {
        config: config.clone(),
        im: open_lark::service::im::ImService::new(Arc::new(config)),
    })
}

/// 入口:自带重连循环(指数退避 1s→30s 封顶,节奏同 wecom.rs)。
/// shutdown 由接线层(Task 7)触发优雅退出。
pub async fn run_feishu_bot(
    cfg: FeishuConfig,
    inbound_tx: mpsc::UnboundedSender<WsInbound>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let client = Arc::new(build_lark_client(&cfg)?);
    // 无共享错误槽(本入口无调用方):实时错误仅留 stderr 观测。
    run_feishu_bot_with_client(client, cfg, inbound_tx, shutdown, None).await
}

/// 同 [`run_feishu_bot`],但客户端由调用方注入(接线层需要拿同一个
/// client 构造 [`FeishuTransport`],从而共享 tenant_access_token 缓存)。
///
/// B4(2026-08-26):`last_error` 是与桌面 `ChannelState.inner.last_error`
/// 共享的观测槽 —— 每次连接/协商失败写入 `Some(err)`,一次连接成功
/// 建立后清 `None`(由 `run_ws_connection` 的 on_connected 回调触发)。
/// bot task 不终结时 wrapper 永不写 last_error,这个槽是「假显运行中、
/// 实际连不上」在 UI 上的唯一观测点。None = 仅 stderr 观测(测试/CLI)。
pub async fn run_feishu_bot_with_client(
    client: Arc<LarkClient>,
    cfg: FeishuConfig,
    inbound_tx: mpsc::UnboundedSender<WsInbound>,
    shutdown: watch::Receiver<bool>,
    last_error: super::ConnErrorSlot,
) -> Result<(), String> {
    run_feishu_bot_with_client_live(client, cfg, inbound_tx, shutdown, last_error, None).await
}

/// 同 [`run_feishu_bot_with_client`],外加接收侧活性观测句柄
/// (2026-09-05 review):每次成功解码帧 / 路由出入站事件刷新
/// `liveness` 的时间戳,跨重连存活(连接死了句柄不死)。src-tauri
/// 接线层把同一 tracker 存进 RuntimeHandle,channel_status 据此
/// 输出 last_frame_at / last_inbound_at。None = 仅 stderr 观测
/// (测试/CLI)。
pub async fn run_feishu_bot_with_client_live(
    client: Arc<LarkClient>,
    cfg: FeishuConfig,
    inbound_tx: mpsc::UnboundedSender<WsInbound>,
    shutdown: watch::Receiver<bool>,
    last_error: super::ConnErrorSlot,
    liveness: Option<super::feishu_ws::LivenessTracker>,
) -> Result<(), String> {
    let _ = client; // REST 出站由 FeishuTransport 持有;WS 收事件不经过它
                    // 连接成功清错误的闭包,一次构建全程复用(重连循环每轮复用同一槽)。
    let on_connected: Option<std::sync::Arc<dyn Fn() + Send + Sync>> =
        last_error.as_ref().map(|slot| {
            let slot = slot.clone();
            std::sync::Arc::new(move || {
                super::clear_conn_error(&Some(slot.clone()));
            }) as std::sync::Arc<dyn Fn() + Send + Sync>
        });
    // 重连循环收进 reconnect_loop(2026-08-31 review R2 W2,可注入
    // connect 做离线行为测试);诊断边界注释见循环内。
    // 2026-09-01 编译修复:async closure 借捕获(&cfg 跨 await)会触发
    // "Send is not general enough" —— 改为普通 FnMut,每次调用把
    // clone 移进 Box::pin 的 async 块,产出的 future 是 'static + Send。
    let connect = move |shutdown_rx: watch::Receiver<bool>| {
        let cfg = cfg.clone();
        let inbound_tx = inbound_tx.clone();
        let on_connected = on_connected.clone();
        let liveness = liveness.clone();
        Box::pin(async move {
            let mut shutdown_rx = shutdown_rx;
            // 诊断边界(2026-08-22):attempt 行 + 下方 error 行成对阅读 ——
            // 反复 open+error = 连不上;一次 open 后无 error = 已连上在等事件
            // (此时收不到消息是平台侧问题:应用未发布/权限未开通/订阅非长连接)。
            eprintln!("[channel] feishu ws opening (new attempt)");
            // 2026-08-22:WS 收事件走自研通道(feishu_ws.rs),替代 open-lark
            // 的强类型事件反序列化(user_id=null 时整条事件被 SDK 丢弃)。
            super::feishu_ws::run_ws_connection(
                &cfg,
                &inbound_tx,
                &mut shutdown_rx,
                on_connected.as_deref(),
                liveness.as_ref(),
            )
            .await
        }) as super::ConnectFut
    };
    reconnect_loop("feishu", shutdown, last_error, connect).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::proxy_test_support::ProxyRuntimeTestGuard;

    /// 测试用 HOME 重定向守卫(与 inbound.rs::tests 的同款;配套锁是
    /// 跨模块共享的 `crate::history::io::HOME_ENV_LOCK`)。
    struct TestHomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl TestHomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-feishu-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            // Windows 上 get_home_dir 是 USERPROFILE 优先,双钉。
            std::env::set_var("HOME", &tmp);
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }

        /// 经统一入口读当前测试 HOME 分区的 app_log 内容(2026-09-05:守卫拦下 /
        /// 流式截断的节流 app_log 断言用)。
        fn app_log_content(&self) -> String {
            let dir = crate::app_log::io::app_log_dir();
            std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        }
    }

    impl Drop for TestHomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    /// 真实抓取的 im.message.receive_v1 文本事件(结构对照飞书官方样例
    /// 与 open-lark 自带 decode 测试抄录;群聊 @机器人 场景,content 为
    /// JSON 转义字符串)。
    const TEXT_EVENT_JSON: &str = include_str!("testdata/feishu_text_event.json");

    // ── Task 12:card.action.trigger 解析 ────────────────────────────
    // 2026-08-22:fixture 按飞书官方文档的 card.action.trigger 事件 v2
    // 形状编写,待 T11/T15 真机校准(T11 真机探针是人工 gate,未执行)。

    /// card.action.trigger 回调样本(文档 v2 形状,见 fixture 文件头注释)。
    const CARD_ACTION_JSON: &str = include_str!("testdata/feishu_card_action.json");

    #[test]
    fn card_action_fixture_parses_operator_and_fingerprint() {
        let action = parse_card_action(CARD_ACTION_JSON).expect("回调样本必须可解析");
        assert!(action.operator_open_id.starts_with("ou_"));
        // fixture 的 value 是 object,fingerprint 取其 JSON 字符串。
        assert!(action.fingerprint.contains("\"t\":\"tw\""));
        assert!(action.fingerprint.contains("\"d\":\"allow\""));
        assert_eq!(action.open_message_id.as_deref(), Some("om_test_card"));
        assert_eq!(action.open_chat_id.as_deref(), Some("oc_test_chat"));
    }

    // ── 2026-08-31 review R2 W2:优雅 shutdown 不睡 backoff ──────────

    /// Ok(优雅 shutdown)立即返回:虚拟时钟下 elapsed 保持为零
    /// (若走退避分支,paused 时钟会被当次 sleep 推进 ≥ RECONNECT_MIN),
    /// 且 connect 只被调用一次。
    #[tokio::test(start_paused = true)]
    async fn reconnect_loop_returns_immediately_on_graceful_ok() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls2 = calls.clone();
        let (_tx, rx) = watch::channel(false);
        // 必须用 tokio::time::Instant:模块顶部 import 的是 std Instant
        // (真实时钟),start_paused 下它不受虚拟时钟约束,== ZERO 恒假。
        // tokio Instant 才会被 paused 时钟冻结 —— 若 Ok 分支误入退避
        // sleep,runtime 空闲时虚拟时钟会被推到 sleep deadline(≥1s)。
        let started = tokio::time::Instant::now();
        let res = reconnect_loop("feishu", rx, None, move |_rx: watch::Receiver<bool>| {
            // 模拟 run_ws_connection 的优雅关闭路径:内部已消费
            // shutdown.changed(),返回 Ok。
            let calls3 = calls2.clone();
            Box::pin(async move {
                calls3.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }) as crate::channels::ConnectFut
        })
        .await;
        assert_eq!(res, Ok(()));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Ok 后不得再进下一轮连接"
        );
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "Ok 后不得睡当次 backoff(虚拟时钟不被推进)"
        );
    }

    /// Err 路径保持原语义:退避 sleep 期间收到 shutdown 则提前返回,
    /// 不发起第二次连接、不睡满当次 backoff。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(start_paused = true)]
    async fn reconnect_loop_sleeps_backoff_on_error_until_shutdown() {
        // R4 Minor:连接错误会经 ConnErrorLog 落 app_log(~/.kaya/logs)
        // —— 重定向 HOME 到 tempdir,不写真实用户目录(锁与
        // history/inbound 测试共享,串行化 process-global set_var)。
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let (tx, rx) = watch::channel(false);
        // 同上:tokio::time::Instant 才受 paused 虚拟时钟约束 —— shutdown
        // 打断 sleep 时时钟不被推进;若 shutdown 分支失效,runtime 空闲会
        // 把时钟推到当次 backoff deadline(jitter 下界 0.8×MIN),断言抓红。
        let started = tokio::time::Instant::now();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls2 = calls.clone();
        let handle = tokio::spawn(async move {
            reconnect_loop("feishu", rx, None, move |_rx: watch::Receiver<bool>| {
                let calls3 = calls2.clone();
                Box::pin(async move {
                    calls3.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err("mock 连接失败".to_string())
                }) as crate::channels::ConnectFut
            })
            .await
        });
        // 先确证首轮连接已失败、loop 进入退避 sleep(R3 复核:此前直接
        // send,循环顶 borrow_and_update 就把 shutdown 吃掉,connect 一次
        // 未跑,select 的 shutdown 分支实际零覆盖)。
        while calls.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        // 多让出几次,确保 loop 已推进到 select 的 sleep 臂再 signal。
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        tx.send(true).unwrap();
        let res = handle.await.unwrap();
        assert_eq!(res, Ok(()));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "shutdown 打断退避后不得发起第二次连接"
        );
        assert!(
            started.elapsed() < crate::channels::RECONNECT_MIN.mul_f64(0.8),
            "shutdown 应打断退避 sleep(jitter 下界 0.8×MIN): {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn card_action_malformed_returns_none() {
        assert!(parse_card_action("{}").is_none());
        assert!(parse_card_action("not json").is_none());
        // 缺 event / operator / action 的半成品全部 None。
        assert!(
            parse_card_action(r#"{"header":{"event_type":"card.action.trigger"},"event":{}}"#)
                .is_none()
        );
        assert!(parse_card_action(
            r#"{"header":{"event_type":"card.action.trigger"},
               "event":{"operator":{"open_id":"ou_x"}}}"#
        )
        .is_none());
    }

    #[test]
    fn card_action_empty_operator_open_id_returns_none() {
        let empty = r#"{
            "header": { "event_type": "card.action.trigger" },
            "event": {
                "operator": { "open_id": "" },
                "action": { "value": { "t": "tw", "d": "allow" } }
            }
        }"#;
        assert!(parse_card_action(empty).is_none(), "空 open_id 必须拒收");
    }

    #[test]
    fn card_action_string_value_used_verbatim_as_fingerprint() {
        // value 也可以是 string(另一种 wire 形状):原样作 fingerprint。
        let string_value = r#"{
            "header": { "event_type": "card.action.trigger" },
            "event": {
                "operator": { "open_id": "ou_s" },
                "action": { "value": "{\"t\":\"tw\",\"d\":\"deny\"}" }
            }
        }"#;
        let action = parse_card_action(string_value).unwrap();
        assert_eq!(action.fingerprint, r#"{"t":"tw","d":"deny"}"#);
        assert!(action.open_message_id.is_none());
        assert!(action.open_chat_id.is_none());
        // value 是数字等其他类型 → None(防御)。
        let num_value = r#"{
            "header": { "event_type": "card.action.trigger" },
            "event": { "operator": { "open_id": "ou_s" }, "action": { "value": 1 } }
        }"#;
        assert!(parse_card_action(num_value).is_none());
    }

    #[test]
    fn card_action_top_level_open_message_id_fallback() {
        // context.open_message_id 缺失时兼容顶层 open_message_id(v1 字段位置)。
        let top_level = r#"{
            "header": { "event_type": "card.action.trigger" },
            "event": {
                "operator": { "open_id": "ou_t" },
                "action": { "value": { "t": "tw", "d": "allow" } }
            },
            "open_message_id": "om_top_level"
        }"#;
        let action = parse_card_action(top_level).unwrap();
        assert_eq!(action.open_message_id.as_deref(), Some("om_top_level"));
        assert!(action.open_chat_id.is_none());
    }

    #[test]
    fn non_card_action_event_returns_none() {
        // 普通消息事件不被误判为卡片回调。
        assert!(parse_card_action(TEXT_EVENT_JSON).is_none());
        let read =
            r#"{"schema":"2.0","header":{"event_type":"im.message.message_read_v1"},"event":{}}"#;
        assert!(parse_card_action(read).is_none());
    }

    /// 2026-09-06(任务 3a):event.token 平台回调令牌被提取(幂等去重
    /// key);缺失 / 空串 → None(回退 (open_message_id, fingerprint)
    /// 复合键,接线层处理)。
    #[test]
    fn card_action_token_extracted_or_none() {
        let with_token = r#"{
            "header": { "event_type": "card.action.trigger" },
            "event": {
                "operator": { "open_id": "ou_t" },
                "token": "ct_abc",
                "action": { "value": { "t": "tw", "d": "allow" } }
            }
        }"#;
        let action = parse_card_action(with_token).unwrap();
        assert_eq!(action.token.as_deref(), Some("ct_abc"));

        let without_token = r#"{
            "header": { "event_type": "card.action.trigger" },
            "event": {
                "operator": { "open_id": "ou_t" },
                "action": { "value": { "t": "tw", "d": "allow" } }
            }
        }"#;
        assert!(parse_card_action(without_token).unwrap().token.is_none());
        // 空串 token 视同缺失。
        let empty_token = with_token.replace("ct_abc", "");
        assert!(parse_card_action(&empty_token).unwrap().token.is_none());
    }

    /// 从 FeishuInbound 中取 Message 变体(测试辅助)。
    fn expect_message(parsed: Option<FeishuInbound>) -> InboundMessage {
        match parsed {
            Some(FeishuInbound::Message(im)) => im,
            other => panic!("expect Message, got {}", feishu_inbound_name(&other)),
        }
    }

    /// 测试断言用的变体名(FeishuInbound 不实现 Debug,现场拼名字)。
    fn feishu_inbound_name(parsed: &Option<FeishuInbound>) -> &'static str {
        match parsed {
            None => "None",
            Some(FeishuInbound::Message(_)) => "Message",
            Some(FeishuInbound::Unsupported(_)) => "Unsupported",
            Some(FeishuInbound::MissingSender) => "MissingSender",
        }
    }

    #[test]
    fn parse_fixture_extracts_chat_msg_and_text() {
        let im = expect_message(parse_feishu_event(TEXT_EVENT_JSON));
        assert_eq!(im.kind, ChannelKind::Feishu);
        assert_eq!(im.chat_id, "oc_84d53efe245072c16ba4b4ff597f52f3");
        assert_eq!(im.msg_id, "om_b1e37040d3f888af8a7e47affae94360");
        assert_eq!(im.text, "帮我看看构建日志", "@_user_1 占位符应被剥掉");
        // 发送者 open_id 必须保留在 sender 字段(spec §3.3 准入用)。
        assert_eq!(im.sender, "ou_b434284f852b1531071855b16d19f40b");
    }

    #[test]
    fn p2p_event_keeps_text_without_mention_strip() {
        let p2p = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_p" } },
                "message": {
                    "chat_id": "oc_p",
                    "message_id": "om_p",
                    "message_type": "text",
                    "content": "{\"text\":\"ping\"}"
                }
            }
        }"#;
        let im = expect_message(parse_feishu_event(p2p));
        assert_eq!(im.text, "ping");
        assert_eq!(im.msg_id, "om_p");
        assert_eq!(im.sender, "ou_p");
    }

    /// 2026-09-05 review:图片等无法提取文本的类型不再静默丢,而是
    /// 返回 Unsupported(带齐 chat_id / msg_id / msg_type / sender,
    /// 接线层据此回复提示文本,per-chat 冷却)。
    #[test]
    fn non_text_message_returns_unsupported() {
        let image = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_x" } },
                "message": {
                    "chat_id": "oc_x",
                    "message_id": "om_img",
                    "message_type": "image",
                    "content": "{\"image_key\":\"img_v2_x\"}"
                }
            }
        }"#;
        match parse_feishu_event(image) {
            Some(FeishuInbound::Unsupported(u)) => {
                assert_eq!(u.chat_id, "oc_x");
                assert_eq!(u.msg_id, "om_img");
                assert_eq!(u.msg_type, "image");
                assert_eq!(u.sender, "ou_x", "准入过滤要用 sender,不能丢");
            }
            other => panic!(
                "image 应返回 Unsupported,got {}",
                feishu_inbound_name(&other)
            ),
        }
    }

    /// 2026-09-05 review:open_id 为 null(应用未开通「获取用户
    /// user ID」权限)的事件返回 MissingSender —— 准入无从判定只能
    /// 丢弃,但分发层据此留节流 app_log(此前零留痕)。
    #[test]
    fn null_open_id_returns_missing_sender() {
        let null_sender = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": null } },
                "message": {
                    "chat_id": "oc_x",
                    "message_id": "om_t",
                    "message_type": "text",
                    "content": "{\"text\":\"hi\"}"
                }
            }
        }"#;
        assert!(matches!(
            parse_feishu_event(null_sender),
            Some(FeishuInbound::MissingSender)
        ));
        // sender 字段整体缺失同样 MissingSender。
        let no_sender = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "message": {
                    "chat_id": "oc_x",
                    "message_type": "text",
                    "content": "{\"text\":\"hi\"}"
                }
            }
        }"#;
        assert!(matches!(
            parse_feishu_event(no_sender),
            Some(FeishuInbound::MissingSender)
        ));
    }

    /// 2026-09-05 review:post 富文本递归提取纯文本(title 置顶、
    /// 段落换行、text/a 段收集、at 段保留 @名字、img 段跳过),
    /// 继续走正常管线。
    #[test]
    fn post_rich_text_is_extracted_to_plain_text() {
        let post = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_x" } },
                "message": {
                    "chat_id": "oc_x",
                    "message_id": "om_post",
                    "message_type": "post",
                    "content": "{\"post\":{\"zh_cn\":{\"title\":\"构建结果\",\"content\":[[{\"tag\":\"text\",\"text\":\"分支 \"},{\"tag\":\"a\",\"text\":\"main 的流水线\",\"href\":\"https://x\"}],[{\"tag\":\"at\",\"user_id\":\"ou_bot\",\"user_name\":\"kaya\"},{\"tag\":\"text\",\"text\":\" 看下\"},{\"tag\":\"img\",\"image_key\":\"img_v2_x\"}]]}}}"
                }
            }
        }"#;
        let im = expect_message(parse_feishu_event(post));
        assert_eq!(im.msg_id, "om_post");
        assert_eq!(im.sender, "ou_x");
        assert_eq!(
            im.text, "构建结果\n分支 main 的流水线\n@kaya  看下",
            "title 置顶 + 段落换行 + at/img 段处理: {}",
            im.text
        );
    }

    /// post 提取为空(纯图富文本)→ Unsupported(msg_type="post"):
    /// 用户得到「不支持」提示而不是沉默。
    #[test]
    fn post_without_extractable_text_is_unsupported() {
        let post = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_x" } },
                "message": {
                    "chat_id": "oc_x",
                    "message_id": "om_post_img",
                    "message_type": "post",
                    "content": "{\"post\":{\"zh_cn\":{\"title\":\"\",\"content\":[[{\"tag\":\"img\",\"image_key\":\"img_v2_x\"}]]}}}"
                }
            }
        }"#;
        match parse_feishu_event(post) {
            Some(FeishuInbound::Unsupported(u)) => assert_eq!(u.msg_type, "post"),
            other => panic!(
                "纯图 post 应返回 Unsupported,got {}",
                feishu_inbound_name(&other)
            ),
        }
    }

    #[test]
    fn other_events_and_malformed_payload_return_none() {
        // 非目标事件类型(已读回执)忽略。
        let read =
            r#"{"schema":"2.0","header":{"event_type":"im.message.message_read_v1"},"event":{}}"#;
        assert!(parse_feishu_event(read).is_none());
        // 非法 JSON / 缺字段 / content 内层缺 text 都不算入站消息。
        assert!(parse_feishu_event("not json").is_none());
        assert!(parse_feishu_event(r#"{"schema":"2.0"}"#).is_none());
        let bad_content = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_x" } },
                "message": {
                    "chat_id": "oc_x", "message_type": "text",
                    "content": "{\"post\":{}}"
                }
            }
        }"#;
        assert!(parse_feishu_event(bad_content).is_none());
        // text 消息的 content 不是合法 JSON → None(畸形,不提示)。
        let bad_json_content = r#"{
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_x" } },
                "message": {
                    "chat_id": "oc_x", "message_type": "text",
                    "content": "{{{"
                }
            }
        }"#;
        assert!(parse_feishu_event(bad_json_content).is_none());
    }

    #[test]
    fn strip_mention_prefix_variants() {
        assert_eq!(strip_mention_prefix("@_user_1 你好"), "你好");
        assert_eq!(
            strip_mention_prefix("@_user_12"),
            "",
            "整条只有占位符剥成空串"
        );
        assert_eq!(
            strip_mention_prefix("@_user_x 伪占位符"),
            "@_user_x 伪占位符"
        );
        assert_eq!(strip_mention_prefix("no mention"), "no mention");
        assert_eq!(strip_mention_prefix("  @_user_3   前导空白"), "前导空白");
    }

    #[test]
    fn streaming_card_has_single_markdown_element() {
        let card = streaming_card("思考中…");
        assert_eq!(card["elements"].as_array().unwrap().len(), 1);
        assert_eq!(card["elements"][0]["tag"], "markdown");
        assert_eq!(card["elements"][0]["content"], "思考中…");
    }

    #[test]
    fn grant_card_has_two_buttons_with_fingerprint_values() {
        let card = grant_card("terminal_write 授权", "tab9 / kimi-code", "{\"t\":\"tw\"}");
        let s = card.to_string();
        assert!(s.contains("\"plain_text\""));
        assert!(s.contains("批准"));
        assert!(s.contains("拒绝"));
        // 批准/拒绝按钮各带指纹 + 决议
        assert!(s.contains("\"t\":\"tw\""));
        assert!(s.contains("\"d\":\"allow\""));
        assert!(s.contains("\"d\":\"deny\""));
    }

    /// 英文 locale:按钮文案 Approve/Deny,标题按类型码出英文;
    /// 指纹 + 决议的 value 结构与中文路径一致(T12/T14 对齐基准)。
    #[test]
    fn grant_card_en_labels_and_titles() {
        let card = grant_card_with_labels(
            &grant_title("ce", Locale::En),
            "agent=claude-code path=/tmp/x keys=env",
            r#"{"t":"ce","conv":"c2"}"#,
            "Approve",
            "Deny",
        );
        let s = card.to_string();
        assert!(s.contains("agent_config edit authorization"));
        assert!(s.contains("Approve"));
        assert!(s.contains("Deny"));
        assert!(!s.contains("批准"));
        assert!(s.contains(r#""d":"allow""#));
        // 批准按钮是 primary,拒绝是 default。
        let actions = card["elements"][1]["actions"].as_array().unwrap();
        assert_eq!(actions[0]["type"], "primary");
        assert_eq!(actions[1]["type"], "default");
        assert_eq!(actions[0]["value"]["conv"], "c2");
        assert_eq!(actions[1]["value"]["d"], "deny");
        // 中文标题映射。
        assert_eq!(grant_title("tw", Locale::ZhCn), "terminal_write 授权请求");
        assert_eq!(grant_title("ce", Locale::ZhCn), "agent_config 修改授权请求");

        // 跨机授权卡片:detail 展示目标设备名,按钮回调 value 带完整远程字段并可解析为 RemoteTerminalWrite
        let remote_fp = r#"{"t":"tw","grant_id":"g-7","device_id":"01ARZ3NDEKTSV4RRFFQ69G5FAB","pane_id":"tab-2","agent_id":"claude-code","generation":"gen-8","iat":1780000000}"#;
        let remote_card = grant_card_with_labels(
            &grant_title("tw", Locale::ZhCn),
            "device=Studio Mac (01ARZ3NDEKTSV4RRFFQ69G5FAB) tab=tab-2 agent=claude-code",
            remote_fp,
            "批准",
            "拒绝",
        );
        let rs = remote_card.to_string();
        assert!(rs.contains("Studio Mac"));
        let r_actions = remote_card["elements"][1]["actions"].as_array().unwrap();
        let allow_raw = r_actions[0]["value"].to_string();
        assert_eq!(
            super::super::parse_grant_decision(&allow_raw),
            Some(super::super::GrantDecision::RemoteTerminalWrite {
                grant_id: "g-7".into(),
                device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
                pane_id: "tab-2".into(),
                agent_id: "claude-code".into(),
                generation: "gen-8".into(),
                allow: true,
            })
        );
    }

    #[test]
    fn split_text_chunks_respects_char_limit_and_reassembles() {
        // 短文本单分片。
        assert_eq!(split_text_chunks("你好", 10), vec!["你好"]);
        // CJK 按 Unicode 字符切,不切半个字符(3 字符 × limit 2 → 2 片)。
        let chunks = split_text_chunks("一二三四五六", 2);
        assert_eq!(chunks, vec!["一二", "三四", "五六"]);
        // 多分片重组无损。
        let long: String = "字".repeat(9999);
        let joined: String = split_text_chunks(&long, 4000).concat();
        assert_eq!(joined, long);
    }

    #[test]
    fn split_text_chunks_prefers_newline_breaks() {
        // 窗口溢出时优先在最近的换行处断开(而非硬凑满 limit):
        // 连续两处都回退到 \n 边界,分片重组无损。
        assert_eq!(
            split_text_chunks("aaa\nbbb\nccc", 6),
            vec!["aaa\n", "bbb\n", "ccc"]
        );
        // 硬切兜底:窗口内没有换行就按 limit 切。
        assert_eq!(split_text_chunks("abcdefg", 4), vec!["abcd", "efg"]);
    }

    /// 离线可测的 transport 行为:无活跃上下文时 Finish(含空
    /// Finish)/ Interrupted / Error 按代次守卫语义忽略(Ok、零网络、
    /// 零状态;守卫拦下落节流 app_log,故重定向 HOME)。ToolStatus
    /// 2026-09-05 起不再是 no-op(截断提示要送达 IM 用户),走
    /// 即发即弃文本路径 —— 无网络时返回 Err 而非 panic,且不碰
    /// chats 卡片表。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn guard_misses_are_ignored_without_network() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let transport = FeishuTransport::new(
            Arc::new(LarkClient::builder("app", "sec").build()),
            Locale::default(),
        );
        let g = super::super::outbound::next_generation();
        // 无活跃上下文:Finish(空与非空)/ Interrupted / Error 全部
        // 被守卫忽略(Ok,零网络、零状态)。
        for update in [
            OutboundUpdate::Finish(String::new()),
            OutboundUpdate::Finish("hi".into()),
            OutboundUpdate::Interrupted(String::new()),
            OutboundUpdate::Interrupted("半截".into()),
            OutboundUpdate::Error("boom".into()),
        ] {
            transport
                .send_update("oc_x", &TaggedUpdate::new(g, update))
                .await
                .unwrap();
        }
        assert!(
            transport.chat_state("oc_x").await.is_none(),
            "忽略路径不得凭空创建上下文"
        );
    }

    /// ToolStatus(2026-09-05 起直发文本,不再 no-op):无网络时返回
    /// Err(连接失败)而不是 panic,且不读不写 chats 卡片表。
    #[tokio::test]
    async fn tool_status_sends_text_via_fire_and_forget_path() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let transport = FeishuTransport::new(
            std::sync::Arc::new(
                build_lark_client(&FeishuConfig {
                    app_id: "x".into(),
                    app_secret: "y".into(),
                    base_url: Some("http://127.0.0.1:1".into()), // 必失败地址
                    ws_endpoint_url: None,
                    locale: Locale::default(),
                })
                .expect("lark client via proxy adapter"),
            ),
            Locale::default(),
        );
        let g = super::super::outbound::next_generation();
        let r = transport
            .send_update(
                "oc_x",
                &TaggedUpdate::new(g, OutboundUpdate::ToolStatus("输入过长已截断".into())),
            )
            .await;
        assert!(r.is_err(), "无网络时 ToolStatus 发送应报错(非静默)");
        assert!(
            transport.chat_state("oc_x").await.is_none(),
            "ToolStatus 不得碰 chats 卡片表(代次未登记也不能误拦)"
        );
    }

    /// push_text 是即发即弃路径:不读不写 chats 卡片表(避免与在途
    /// turn 的流式卡片互踩)。无网络环境下应返回 Err(连接失败)而
    /// 不是 panic,且 chat_state 观察不到条目。
    #[tokio::test]
    async fn push_text_does_not_touch_chat_cards() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let transport = FeishuTransport::new(
            std::sync::Arc::new(
                build_lark_client(&FeishuConfig {
                    app_id: "x".into(),
                    app_secret: "y".into(),
                    base_url: Some("http://127.0.0.1:1".into()), // 必失败地址
                    ws_endpoint_url: None,
                    locale: Locale::default(),
                })
                .expect("lark client via proxy adapter"),
            ),
            Locale::default(),
        );
        let _ = transport.push_text("oc_x", "hello").await; // Err 可接受
        assert!(transport.chat_state("oc_x").await.is_none());
    }

    /// final review F1 回归(feishu 侧):同一 chat 先 Start(gen1)+
    /// Delta(gen1),再 Start(gen2)接管,随后旧 turn 残余的
    /// Delta(gen1)/ Finish(gen1)/ Error(gen1)必须被守卫拦下 ——
    /// 平台侧收不到 gen1 的任何残留,gen2 的卡片状态不受影响。
    /// 2026-09-05 review:守卫拦下不再静默,落节流 app_log(本测试
    /// 重定向 HOME 断言留痕)。
    ///
    /// 测试形态说明:Start/Delta/Finish 命中路径都会触达 LarkClient 的
    /// REST 调用,离线环境无法起 fake server 断言 HTTP 侧(与 wecom.rs
    /// 的 fake WS server 不同);故此处以「守卫短路 → 零网络 + 状态
    /// 不变」为断言面:seed_chat 跳过 Start 的占位卡片创建,gen2 由它
    /// 登记,gen1 全部走忽略路径(若守卫失效会真实发起 HTTPS 请求,
    /// 测试将以网络错误/挂起形式暴露)。wecom.rs 有同场景的 wire 级
    /// 集成测试(fake server 逐帧断言),两端守卫语义一致。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn stale_generation_updates_are_ignored() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let transport = FeishuTransport::new(
            Arc::new(LarkClient::builder("app", "sec").build()),
            Locale::default(),
        );
        let gen1 = super::super::outbound::next_generation();
        let gen2 = super::super::outbound::next_generation();
        assert!(gen2 > gen1);

        // gen1 先接管(seed 模拟其 Start 已完成),随后 gen2 接管。
        transport.seed_chat("oc_race", gen1).await;
        transport.seed_chat("oc_race", gen2).await;

        // 旧 turn 残余三连:Delta / Finish / Error,全部应 Ok 且零副作用。
        transport
            .send_update(
                "oc_race",
                &TaggedUpdate::new(gen1, OutboundUpdate::Delta("旧残留".into())),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "oc_race",
                &TaggedUpdate::new(gen1, OutboundUpdate::Finish("旧全文".into())),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "oc_race",
                &TaggedUpdate::new(gen1, OutboundUpdate::Error("旧错误".into())),
            )
            .await
            .unwrap();

        let (gen, message_id, content) = transport
            .chat_state("oc_race")
            .await
            .expect("gen2 的活跃上下文必须原样存活");
        assert_eq!(gen, gen2, "代次必须是新 turn 的 gen2");
        assert_eq!(
            message_id.as_deref(),
            Some("om_fake_card"),
            "旧 Error 不得清掉新 turn 的占位卡片"
        );
        assert_eq!(content, "", "旧 Delta 不得写进新 turn 的累计正文");
        // 2026-09-05 review:守卫拦下有节流 app_log 留痕(gen_guard_miss)。
        assert!(
            home.app_log_content().contains("gen_guard_miss"),
            "守卫拦下必须落节流 app_log"
        );
    }

    // ── 2026-09-05 review:Start 代次竞态倒挂修复(任务 1)──────────────

    /// 迟到的旧 Start(gen1 的 REST 尚未发出)不得覆盖已登记的新代次:
    /// 不登记、不发卡(零网络 —— 命中即返回,若失效会真实发起 HTTPS
    /// 请求以网络错误暴露)、gen2 条目原样保留。
    // 守卫拦下落节流 app_log,重定向 HOME(HOME_ENV_LOCK 串行化
    // process-global set_var)。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn stale_start_does_not_overwrite_newer_generation() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let transport = FeishuTransport::new(
            Arc::new(LarkClient::builder("app", "sec").build()),
            Locale::default(),
        );
        let gen1 = super::super::outbound::next_generation();
        let gen2 = super::super::outbound::next_generation();
        assert!(gen2 > gen1);

        transport.seed_chat("oc_race", gen2).await;
        // 迟到的旧 Start:应直接 Ok 返回,不触网、不动条目。
        transport
            .send_update("oc_race", &TaggedUpdate::new(gen1, OutboundUpdate::Start))
            .await
            .unwrap();

        let (gen, message_id, _) = transport
            .chat_state("oc_race")
            .await
            .expect("gen2 条目必须存活");
        assert_eq!(gen, gen2, "旧 Start 不得覆盖新代次");
        assert_eq!(
            message_id.as_deref(),
            Some("om_fake_card"),
            "ctx 不得被重置"
        );
    }

    /// Start 登记先于 REST:send_update(Start) 返回后条目已存在
    /// (message_id 可能尚未回填 —— 登记与回填是两步,CAS 保护)。
    /// 这里用必失败地址让 REST 失败:条目应被 CAS 清理(代次仍属本
    /// turn),错误原样上抛。
    #[tokio::test]
    async fn start_failure_cleans_entry_only_for_own_generation() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let transport = FeishuTransport::new(
            std::sync::Arc::new(
                build_lark_client(&FeishuConfig {
                    app_id: "x".into(),
                    app_secret: "y".into(),
                    base_url: Some("http://127.0.0.1:1".into()), // 必失败地址
                    ws_endpoint_url: None,
                    locale: Locale::default(),
                })
                .expect("lark client via proxy adapter"),
            ),
            Locale::default(),
        );
        let g = super::super::outbound::next_generation();
        let r = transport
            .send_update("oc_sf", &TaggedUpdate::new(g, OutboundUpdate::Start))
            .await;
        assert!(r.is_err(), "REST 失败必须上抛(调用方据此补发提示)");
        assert!(
            transport.chat_state("oc_sf").await.is_none(),
            "Start 失败后条目必须清掉(否则后续 Delta 会报「占位卡片 id 缺失」)"
        );
    }

    // ── 2026-09-05 review:收尾语义(任务 2/3/4)wire 级回归 ────────────

    /// 记录 PATCH 请求体的 responder(收尾 / 截断断言用)。
    struct RecordPatch {
        bodies: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl wiremock::Respond for RecordPatch {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            self.bodies
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&req.body).to_string());
            wiremock::ResponseTemplate::new(200).set_body_json(json!({"code": 0, "msg": "ok"}))
        }
    }

    /// 起一个 mock server:PATCH 全收(记录 body),token 用预置缓存
    /// (transport_with_stale_token 已把可用 token 写进 SDK 缓存,
    /// 命中路径不会再调 token 端点)。返回 (bodies, transport, server)。
    ///
    /// 2026-09-06 flake 修复:**server 必须随返回值保活** —— 此前
    /// server 在本函数返回时被 drop,wiremock 随即关停监听、端口释放;
    /// 并发测试的新 server 复用到同一端口时,本测试后续的 PATCH 会打到
    /// 别人的 server 上吃 404(空 body → 「响应解析失败」),模块并发
    /// 跑必现、单跑必过,极难排查。
    async fn patch_recorder() -> (
        Arc<std::sync::Mutex<Vec<String>>>,
        FeishuTransport,
        wiremock::MockServer,
    ) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        Mock::given(method("PATCH"))
            .respond_with(RecordPatch {
                bodies: bodies.clone(),
            })
            .mount(&server)
            .await;
        let (transport, _client) = transport_with_stale_token(server.uri()).await;
        (bodies, transport, server)
    }

    /// 空 Finish(任务 2):占位卡 PATCH 成「本次回复为空」收尾态,
    /// 不再永久停在「思考中…」;收尾后条目即删(与 send_error 对齐)。
    #[tokio::test]
    async fn empty_finish_patches_placeholder_to_closed_state() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (bodies, transport, _server) = patch_recorder().await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        transport
            .send_update(
                "oc_x",
                &TaggedUpdate::new(g, OutboundUpdate::Finish(String::new())),
            )
            .await
            .unwrap();
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1, "空 Finish 必须 PATCH 占位卡: {bodies:?}");
        assert!(
            bodies[0].contains("本次回复为空"),
            "收尾文案: {}",
            bodies[0]
        );
        drop(bodies);
        assert!(
            transport.chat_state("oc_x").await.is_none(),
            "收尾后条目即删,不留残余"
        );
    }

    /// Interrupted(任务 2):半截正文 PATCH 成「正文 + (已中断)」;
    /// 空载荷 PATCH 成「已被新消息取代」。两条各起独立 transport。
    #[tokio::test]
    async fn interrupted_patches_card_with_interrupted_semantics() {
        let _proxy = ProxyRuntimeTestGuard::new();
        // 半截正文 + 中断标记。
        let (bodies, transport, _server) = patch_recorder().await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        transport
            .send_update(
                "oc_x",
                &TaggedUpdate::new(g, OutboundUpdate::Interrupted("半截回答".into())),
            )
            .await
            .unwrap();
        {
            let bodies = bodies.lock().unwrap();
            assert_eq!(bodies.len(), 1);
            assert!(bodies[0].contains("半截回答"), "正文保留: {}", bodies[0]);
            assert!(bodies[0].contains("已中断"), "中断标记: {}", bodies[0]);
        }
        assert!(transport.chat_state("oc_x").await.is_none());

        // 空载荷 → 「已被新消息取代」收尾。
        let (bodies, transport, _server) = patch_recorder().await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_y", g).await;
        transport
            .send_update(
                "oc_y",
                &TaggedUpdate::new(g, OutboundUpdate::Interrupted(String::new())),
            )
            .await
            .unwrap();
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].contains("已被新消息取代"),
            "空 Interrupted 收尾文案: {}",
            bodies[0]
        );
    }

    /// 授权卡片决议收尾(2026-09-06,T13 遗留):resolve_card_action 把
    /// 原卡片 PATCH 成「已批准/已拒绝」终态文本(不读 chats 流式卡片
    /// 表、不看代次 —— 授权卡片不在该表内);PATCH 路径按 message_id。
    #[tokio::test]
    async fn resolve_card_action_patches_card_to_terminal_text() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_grant_card"))
            .respond_with(RecordPatch {
                bodies: bodies.clone(),
            })
            .expect(1)
            .mount(&server)
            .await;
        let (transport, _client) = transport_with_stale_token(server.uri()).await;

        ChannelTransport::resolve_card_action(&transport, "oc_x", "om_grant_card", "✅ 已批准")
            .await
            .expect("PATCH 应成功");

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].contains("已批准"),
            "终态文案进 PATCH body: {}",
            bodies[0]
        );
        drop(bodies);
        // 与流式卡片表互不干扰(不读不写)。
        assert!(transport.chat_state("oc_x").await.is_none());
    }

    /// 流式正文超长截断(任务 3):Delta 累计超过软上限后 PATCH 的
    /// 正文被截断并带尾部标注;后续 Delta 不再进卡片;截断记一次性
    /// app_log。
    // 截断落 app_log(log_channel_warn),重定向 HOME(HOME_ENV_LOCK
    // 串行化 process-global set_var)。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn delta_beyond_card_limit_is_truncated_with_tail_note() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let (bodies, transport, _server) = patch_recorder().await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;

        let big = "字".repeat(STREAM_CARD_BODY_LIMIT + 500);
        transport
            .send_update("oc_x", &TaggedUpdate::new(g, OutboundUpdate::Delta(big)))
            .await
            .unwrap();
        // 截断后再来的增量不再进卡片(内容保持截断态)。
        transport
            .send_update(
                "oc_x",
                &TaggedUpdate::new(g, OutboundUpdate::Delta("后续增量".into())),
            )
            .await
            .unwrap();

        let bodies = bodies.lock().unwrap();
        assert_eq!(
            bodies.len(),
            2,
            "两次 Delta 各 PATCH 一次: {}",
            bodies.len()
        );
        for (i, body) in bodies.iter().enumerate() {
            assert!(
                body.contains("内容过长已截断"),
                "第{i}次 PATCH 必须带截断标注"
            );
            assert!(
                !body.contains("后续增量"),
                "截断后增量不得进卡片: 第{i}次 PATCH"
            );
        }
        drop(bodies);
        // 一次性 app_log(每 turn 一条,不刷屏)。
        let log = home.app_log_content();
        assert!(
            log.contains("feishu_stream_truncated"),
            "截断必须记 app_log: {log}"
        );
        let (_gen, _mid, content) = transport.chat_state("oc_x").await.unwrap();
        assert!(
            content.chars().count() <= CARD_CHAR_LIMIT,
            "卡片正文必须压在平台上限内: {}",
            content.chars().count()
        );
    }

    /// 分片失败续发(任务 3):超限 Finish 的文本分片循环里,单片
    /// 失败(业务错误)不再中断 —— 剩余分片继续尝试,最后把首错
    /// 上抛。mock:第 1 次 POST 失败、第 2 次成功。
    // 分片失败落节流 app_log(log_channel_warn),重定向 HOME
    // (HOME_ENV_LOCK 串行化 process-global set_var)。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn finish_chunk_failure_does_not_drop_remaining_chunks() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        // PATCH(分段说明)全收。
        Mock::given(method("PATCH"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"code": 0})))
            .mount(&server)
            .await;
        let post_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with({
                let calls = post_calls.clone();
                move |_req: &wiremock::Request| {
                    let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n == 0 {
                        wiremock::ResponseTemplate::new(200)
                            .set_body_json(json!({"code": 230001, "msg": "mock 分片失败"}))
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_json(json!({
                            "code": 0, "msg": "ok",
                            "data": {
                                "message_id": "om_chunk", "msg_type": "text",
                                "create_time": "1", "update_time": "1",
                                "deleted": false, "updated": false, "chat_id": "oc_x",
                                "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                                "body": {"content": "{}"},
                            },
                        }))
                    }
                }
            })
            .mount(&server)
            .await;

        let (transport, _client) = transport_with_stale_token(server.uri()).await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        // 4000+ 字符 → 恰好 2 个分片。
        let full = "字".repeat(CARD_CHAR_LIMIT + 10);
        let r = transport
            .send_update("oc_x", &TaggedUpdate::new(g, OutboundUpdate::Finish(full)))
            .await;
        assert!(r.is_err(), "有分片失败时 Finish 应上抛首错(供 writer 降级)");
        assert_eq!(
            post_calls.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "第 1 片失败后第 2 片必须继续尝试"
        );
    }

    /// send_error 兜底(任务 5):错误详情文本发送失败(业务错误,
    /// 不可重试)→ 降级补发一条不含详情的短文案;补发成功则整体 Ok。
    #[tokio::test]
    async fn send_error_falls_back_to_plain_notice() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        let post_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with({
                let calls = post_calls.clone();
                let bodies = bodies.clone();
                move |req: &wiremock::Request| {
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&req.body).to_string());
                    let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n == 0 {
                        wiremock::ResponseTemplate::new(200)
                            .set_body_json(json!({"code": 230001, "msg": "mock 详情文本被拒"}))
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_json(json!({
                            "code": 0, "msg": "ok",
                            "data": {
                                "message_id": "om_fb", "msg_type": "text",
                                "create_time": "1", "update_time": "1",
                                "deleted": false, "updated": false, "chat_id": "oc_x",
                                "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                                "body": {"content": "{}"},
                            },
                        }))
                    }
                }
            })
            .mount(&server)
            .await;

        let (transport, _client) = transport_with_stale_token(server.uri()).await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        transport
            .send_update(
                "oc_x",
                &TaggedUpdate::new(g, OutboundUpdate::Error("内部细节".into())),
            )
            .await
            .expect("详情失败后降级补发成功,整体应 Ok");
        assert_eq!(
            post_calls.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "详情 + 降级补发恰好两次 POST"
        );
        let bodies = bodies.lock().unwrap();
        assert!(bodies[0].contains("内部细节"), "首发带详情: {}", bodies[0]);
        assert!(
            !bodies[1].contains("内部细节") && bodies[1].contains("kaya 出错了"),
            "降级补发不含详情但保留「出错了」语义: {}",
            bodies[1]
        );
        // Error 收尾后条目即删。
        assert!(transport.chat_state("oc_x").await.is_none());
    }

    /// review round-4 I-5:ErrorNoDetail → 本地化单行收尾文案,不走
    /// send_error 的「⚠️ kaya 出错了\n\n{err}」包装(避免双 ⚠️);
    /// sink 只发语义变体,locale 文案由本渲染层出(与 interrupted_marker
    /// 同一惯例)。
    #[tokio::test]
    async fn error_no_detail_sends_localized_single_notice() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with({
                let bodies = bodies.clone();
                move |req: &wiremock::Request| {
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&req.body).to_string());
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "code": 0, "msg": "ok",
                        "data": {
                            "message_id": "om_nd", "msg_type": "text",
                            "create_time": "1", "update_time": "1",
                            "deleted": false, "updated": false, "chat_id": "oc_x",
                            "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                            "body": {"content": "{}"},
                        },
                    }))
                }
            })
            .mount(&server)
            .await;

        let (transport, _client) = transport_with_stale_token(server.uri()).await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        transport
            .send_update("oc_x", &TaggedUpdate::new(g, OutboundUpdate::ErrorNoDetail))
            .await
            .expect("无详情收尾应发送成功");
        {
            let bodies = bodies.lock().unwrap();
            assert_eq!(
                bodies.len(),
                1,
                "单条收尾文本,不走详情+降级双发: {bodies:?}"
            );
            assert!(bodies[0].contains("无详情"), "zh 文案: {}", bodies[0]);
            assert!(
                !bodies[0].contains("kaya 出错了"),
                "不叠加 send_error 包装(双 ⚠️): {}",
                bodies[0]
            );
        } // guard 在块尾释放,不持过下方 await(clippy::await_holding_lock)。
        assert!(
            transport.chat_state("oc_x").await.is_none(),
            "收尾后条目即删"
        );
    }

    /// en transport → 英文收尾文案(locale 在渲染层,不在 sink)。
    #[tokio::test]
    async fn error_no_detail_follows_transport_locale_en() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with({
                let bodies = bodies.clone();
                move |req: &wiremock::Request| {
                    bodies
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&req.body).to_string());
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "code": 0, "msg": "ok",
                        "data": {
                            "message_id": "om_nd2", "msg_type": "text",
                            "create_time": "1", "update_time": "1",
                            "deleted": false, "updated": false, "chat_id": "oc_x",
                            "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                            "body": {"content": "{}"},
                        },
                    }))
                }
            })
            .mount(&server)
            .await;

        let (transport, _client) =
            transport_with_stale_token_locale(server.uri(), Locale::En).await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        transport
            .send_update("oc_x", &TaggedUpdate::new(g, OutboundUpdate::ErrorNoDetail))
            .await
            .expect("无详情收尾应发送成功");
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].contains("no details"), "en 文案: {}", bodies[0]);
    }

    /// W2-1(2026-08-31):`Config.req_timeout` 仅保留既有观测契约,
    /// **不是**真正的运行时限 —— 本实现刻意绕过 `LarkClientBuilder`,
    /// 该字段不会被消费;删掉它也不会重新引入 TCP 黑洞挂起。
    /// 真正的 15s deadline 是 `build_lark_client` 里
    /// `reqwest::Client::builder().timeout(..)` 的源码形态,由
    /// `net::proxy_app_exits_tests::every_application_http_exit_goes_through_proxy_adapter`
    /// 的 `kaya-core feishu REST timeout` site 锁住。
    /// 本测试只锁字段元数据,不声称验证运行时超时。
    #[test]
    fn build_lark_client_keeps_req_timeout_metadata() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let client = build_lark_client(&FeishuConfig {
            app_id: "x".into(),
            app_secret: "y".into(),
            base_url: None,
            ws_endpoint_url: None,
            locale: Locale::default(),
        })
        .expect("lark client via proxy adapter");
        assert_eq!(
            client.config.req_timeout,
            Some(Duration::from_secs(15)),
            "req_timeout 元数据应保持 15s(真实 deadline 由 reqwest builder 承担)"
        );
    }

    // ── Task 8:open-lark 出站传输统一经应用代理 ─────────────────────

    /// token refresh 与 IM REST 必须共用 `build_lark_client` 里那一个
    /// 经代理适配器构造的 `Config.http_client`。
    ///
    /// 回归面:只把 proxy client 塞进 `LarkClient.config`、却让
    /// `ImService` 保留 builder 自带(直连)client 的写法 —— 此时 token
    /// 刷新会走代理,但 `/open-apis/im/v1/messages` 会直连 target.test
    /// (不可解析)而失败,或根本不经过录制代理。
    #[tokio::test]
    async fn lark_token_refresh_and_im_rest_both_go_through_proxy() {
        use crate::net::proxy::install;
        use crate::net::proxy_test_support::{
            authenticated, expected_proxy_authorization, resolved, spawn_http_proxy, ProxyAuth,
            ProxyRuntimeTestGuard,
        };
        use std::sync::atomic::Ordering;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();
        let mut proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            crate::net::proxy::ProxyProtocol::Http,
            proxy.addr.port(),
        )));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(json!({
                        "code": 0, "msg": "ok", "tenant_access_token": "t-proxy", "expire": 7200,
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success",
                "data": {
                    "message_id": "om_proxy", "msg_type": "text",
                    "create_time": "1", "update_time": "1",
                    "deleted": false, "updated": false, "chat_id": "oc_proxy",
                    "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                    "body": {"content": "{}"},
                },
            })))
            .expect(1)
            .mount(&server)
            .await;

        // target.test 在本机不可解析 —— 请求能到达 wiremock 只可能经过
        // 录制代理(代理把 destination 落到 127.0.0.1:port)。
        let port = server.address().port();
        let client = Arc::new(
            build_lark_client(&FeishuConfig {
                app_id: "cli_proxy".into(),
                app_secret: "secret-proxy".into(),
                base_url: Some(format!("http://target.test:{port}")),
                ws_endpoint_url: None,
                locale: Locale::default(),
            })
            .expect("proxy-enabled lark client"),
        );

        // 1) token refresh:SDK 走 config.http_client。
        let token = client
            .config
            .token_manager
            .lock()
            .await
            .get_tenant_access_token(&client.config, "", "", &client.config.app_ticket_manager)
            .await
            .expect("token refresh through proxy");
        assert_eq!(token, "t-proxy");
        let token_head = proxy.request();
        assert!(
            token_head.starts_with(&format!(
                "POST http://target.test:{port}/open-apis/auth/v3/tenant_access_token/internal HTTP/1.1"
            )),
            "token refresh must use absolute-form proxy request, got: {token_head}"
        );
        assert!(
            token_head.contains(&expected_proxy_authorization()),
            "proxy auth header missing on token refresh: {token_head}"
        );

        // 2) IM REST:ImService 的 v1 service 也必须用同一个 client。
        let transport = FeishuTransport::new(client.clone(), Locale::default());
        transport
            .send_text("oc_proxy", "hi")
            .await
            .expect("IM send through proxy");
        let im_head = proxy.request();
        assert!(
            im_head.starts_with(&format!("POST http://target.test:{port}")),
            "IM REST must use absolute-form proxy request, got: {im_head}"
        );
        assert!(
            im_head.contains("/open-apis/im/v1/messages"),
            "IM REST path missing, got: {im_head}"
        );
        assert!(
            im_head.contains(&expected_proxy_authorization()),
            "proxy auth header missing on IM REST: {im_head}"
        );
        assert_eq!(
            proxy.hits.load(Ordering::SeqCst),
            2,
            "token refresh and IM REST must both hit the recording proxy"
        );
        server.verify().await;
    }

    /// Task 11:长生命周期的 `FeishuTransport` 在代理代次变化后必须重建
    /// REST client(共享token缓存 + 新代理),不能继续用启动时快照。
    #[tokio::test]
    async fn transport_rebuilds_rest_client_on_proxy_generation_change() {
        use crate::net::proxy::{install, ProxyProtocol};
        use crate::net::proxy_test_support::{
            resolved, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
        };
        use std::sync::atomic::Ordering;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();
        let mut proxy_a = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut proxy_b = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy_a.addr.port()));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(json!({
                        "code": 0, "msg": "ok", "tenant_access_token": "t-proxy", "expire": 7200,
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(json!({
                        "code": 0, "msg": "success",
                        "data": {
                            "message_id": "om_proxy", "msg_type": "text",
                            "create_time": "1", "update_time": "1",
                            "deleted": false, "updated": false, "chat_id": "oc_proxy",
                            "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                            "body": {"content": "{}"},
                        },
                    })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let port = server.address().port();
        let cfg = FeishuConfig {
            app_id: "cli_proxy".into(),
            app_secret: "secret-proxy".into(),
            base_url: Some(format!("http://target.test:{port}")),
            ws_endpoint_url: None,
            locale: Locale::default(),
        };
        let transport =
            FeishuTransport::with_config(&cfg, Locale::default()).expect("proxy-enabled transport");

        transport.send_text("oc_proxy", "one").await.unwrap();
        install(resolved(ProxyProtocol::Http, proxy_b.addr.port()));
        transport.send_text("oc_proxy", "two").await.unwrap();

        // 首轮token+正文经A;换代理保留token TTL,次轮仅正文经B。
        assert_eq!(
            proxy_a.hits.load(Ordering::SeqCst),
            2,
            "首轮 REST 必须全部经过代理 A"
        );
        assert_eq!(
            proxy_b.hits.load(Ordering::SeqCst),
            1,
            "代次变化后的 REST 必须全部经过代理 B"
        );
        for _ in 0..2 {
            assert!(proxy_a.request().starts_with("POST http://target.test:"));
        }
        assert!(proxy_b.request().starts_with("POST http://target.test:"));
        server.verify().await;
    }

    /// 代理运行态不可用时 fail closed:返回固定用户文案,不 panic,
    /// 也不把运行态原始错误(可能含本机配置路径)带进 channel 错误。
    #[test]
    fn build_lark_client_fails_closed_when_proxy_unavailable() {
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        crate::net::proxy::install_unavailable(
            "/Users/secret/Library/Application Support/kaya/config.toml denied".into(),
        );
        let error = match build_lark_client(&FeishuConfig {
            app_id: "x".into(),
            app_secret: "y".into(),
            base_url: None,
            ws_endpoint_url: None,
            locale: Locale::default(),
        }) {
            Ok(_) => panic!("proxy unavailable must fail closed"),
            Err(error) => error,
        };
        assert_eq!(error, crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE);
        assert!(!error.contains("/Users/secret"), "path leaked: {error}");
        assert!(
            !error.contains("config.toml"),
            "config path leaked: {error}"
        );
    }

    // ── 2026-09-05 睡眠唤醒丢回复修复(outbound_retry / 强刷 token)──────

    /// 错误分类器:99991663 → token 失效;SDK 的 `HTTP request failed`
    /// → 传输层瞬断;其余(如 99992402 参数错)两类都不是。
    #[test]
    fn outbound_error_classifiers() {
        assert!(is_invalid_token_error(
            "feishu 发送文本失败: API error: Invalid access token for authorization. (code: 99991663)"
        ));
        assert!(is_invalid_token_error(
            "feishu 更新流式卡片失败: code=99991663 msg=x"
        ));
        assert!(!is_invalid_token_error(
            "feishu 发送文本失败: HTTP request failed: boom"
        ));
        assert!(is_transport_error(
            "feishu 发送文本失败: HTTP request failed: error sending request for url (https://x)"
        ));
        assert!(is_transport_error(
            "feishu 更新流式卡片响应解析失败: error decoding response body"
        ));
        assert!(!is_transport_error(
            "feishu 发送文本失败: API error: bad param (code: 99992402)"
        ));
    }

    /// 本地拼的 SDK 缓存 key 必须能读到 SDK 自己写入的 tenant token
    /// —— SDK 的 `tenant_access_token_key` 是私有函数,key 形态是
    /// 私有契约,本测试把耦合锁死:SDK 升级改了 key 形态会在这里
    /// 立刻红,而不是线上 99991663 重试静默失效。
    #[tokio::test]
    async fn sdk_tenant_token_cache_key_matches_sdk_storage() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "ok", "tenant_access_token": "t-sdk", "expire": 7200,
            })))
            .mount(&server)
            .await;
        let client = build_lark_client(&FeishuConfig {
            app_id: "cli_key".into(),
            app_secret: "sec".into(),
            base_url: Some(server.uri()),
            ws_endpoint_url: None,
            locale: Locale::default(),
        })
        .expect("lark client via proxy adapter");
        let token = client
            .config
            .token_manager
            .lock()
            .await
            .get_tenant_access_token(&client.config, "", "", &client.config.app_ticket_manager)
            .await
            .expect("SDK 取 token 应成功");
        assert_eq!(token, "t-sdk");
        let cache = client.config.token_manager.lock().await.get_cache();
        assert_eq!(
            cache
                .read()
                .await
                .get(&sdk_tenant_token_cache_key("cli_key"))
                .as_deref(),
            Some("t-sdk"),
            "本地 key 必须能读到 SDK 缓存里的 token(耦合锁死)"
        );
    }

    /// 按 Authorization 头分派的 responder:旧 token → 99991663,
    /// 新 token("fresh-token")→ 成功。模拟「SDK 缓存里躺着睡眠前
    /// 的过期 token,平台只认新 token」。
    struct TokenAwareCreate {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl wiremock::Respond for TokenAwareCreate {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            use wiremock::ResponseTemplate;
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let auth = req
                .headers
                .get("Authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if auth == "Bearer fresh-token" {
                ResponseTemplate::new(200).set_body_json(json!({
                    "code": 0, "msg": "success",
                    "data": {
                        "message_id": "om_fresh", "msg_type": "text",
                        "create_time": "1", "update_time": "1",
                        "deleted": false, "updated": false, "chat_id": "oc_x",
                        "sender": {"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},
                        "body": {"content": "{}"},
                    },
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "code": 99991663,
                    "msg": "Invalid access token for authorization. Please make a request with token attached."
                }))
            }
        }
    }

    /// 预置「stale-token」进 SDK 缓存,返回 (transport, client)。
    async fn transport_with_stale_token(server_uri: String) -> (FeishuTransport, Arc<LarkClient>) {
        transport_with_stale_token_locale(server_uri, Locale::default()).await
    }

    /// [`transport_with_stale_token`] 的 locale 可配版(review round-4 I-5:
    /// en transport 的出站文案断言用)。
    async fn transport_with_stale_token_locale(
        server_uri: String,
        locale: Locale,
    ) -> (FeishuTransport, Arc<LarkClient>) {
        let client = Arc::new(
            build_lark_client(&FeishuConfig {
                app_id: "cli_x".into(),
                app_secret: "sec".into(),
                base_url: Some(server_uri),
                ws_endpoint_url: None,
                locale,
            })
            .expect("lark client via proxy adapter"),
        );
        client
            .config
            .token_manager
            .lock()
            .await
            .get_cache()
            .write()
            .await
            .set(
                &sdk_tenant_token_cache_key("cli_x"),
                "stale-token".into(),
                3600,
            );
        let transport = FeishuTransport::new(client.clone(), locale);
        (transport, client)
    }

    /// 挂载 token 刷新端点(应恰好被强刷调用 1 次)。
    async fn mount_token_refresh(server: &wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "ok", "tenant_access_token": "fresh-token", "expire": 7200,
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn read_cached_token(client: &LarkClient) -> Option<String> {
        client
            .config
            .token_manager
            .lock()
            .await
            .get_cache()
            .read()
            .await
            .get(&sdk_tenant_token_cache_key("cli_x"))
    }

    /// 主回归:SDK 缓存里的 token 已过期(睡眠唤醒场景),send_text
    /// 首发 99991663 → 强刷覆写缓存 → 重试成功;token 端点恰好调 1 次,
    /// 消息端点恰好 2 次(旧 token 失败 + 新 token 成功)。
    #[tokio::test]
    async fn send_text_recovers_from_stale_token() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        mount_token_refresh(&server).await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(TokenAwareCreate {
                calls: calls.clone(),
            })
            .mount(&server)
            .await;

        let (transport, client) = transport_with_stale_token(server.uri()).await;
        transport
            .send_text("oc_x", "hello")
            .await
            .expect("99991663 后应强刷 token 并重试成功");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "消息端点应恰好两次:旧 token 失败 + 新 token 成功"
        );
        assert_eq!(
            read_cached_token(&client).await.as_deref(),
            Some("fresh-token"),
            "强刷后 SDK 共享缓存必须存新 token"
        );
        server.verify().await; // token 端点恰好 1 次
    }

    /// 同主回归走 patch 路径(Delta → patch_card):PATCH 的 raw 错误
    /// 文案是 `code=99991663` 形态,分类器与重试同样要生效。
    #[tokio::test]
    async fn patch_card_recovers_from_stale_token() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        mount_token_refresh(&server).await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_fake_card"))
            .respond_with(TokenAwareCreate {
                calls: calls.clone(),
            })
            .mount(&server)
            .await;

        let (transport, client) = transport_with_stale_token(server.uri()).await;
        let g = super::super::outbound::next_generation();
        transport.seed_chat("oc_x", g).await;
        transport
            .send_update(
                "oc_x",
                &TaggedUpdate::new(g, OutboundUpdate::Delta("hi".into())),
            )
            .await
            .expect("patch 遇 99991663 应强刷并重试成功");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(
            read_cached_token(&client).await.as_deref(),
            Some("fresh-token")
        );
        server.verify().await;
    }

    /// 非 token 类业务错误(如 99992402 参数错)不得触发强刷 —
    /// 错误原样上抛,token 端点零调用(不挂 refresh mock,一旦误调
    /// 用会以 404 使断言失败)。
    #[tokio::test]
    async fn non_token_business_error_does_not_force_refresh() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"code": 99992402, "msg": "content is required"})),
            )
            .mount(&server)
            .await;

        let (transport, client) = transport_with_stale_token(server.uri()).await;
        let err = transport
            .send_text("oc_x", "hello")
            .await
            .expect_err("业务错误必须原样上抛");
        assert!(err.contains("99992402"), "实际: {err}");
        assert_eq!(
            read_cached_token(&client).await.as_deref(),
            Some("stale-token"),
            "非 token 错误不得动 SDK 缓存"
        );
    }

    /// 卡片创建路径(start_card / 授权卡片共用)的同款恢复:uuid 经
    /// create_card_message_once 透传、interactive msg_type、重试后
    /// message_id 正确取出。这是每条流式回复的入口,恢复链路必须
    /// 有自己的行为测试,不能只靠 send_text 覆盖公共 create 机制。
    #[tokio::test]
    async fn create_card_message_recovers_from_stale_token() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        mount_token_refresh(&server).await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(TokenAwareCreate {
                calls: calls.clone(),
            })
            .mount(&server)
            .await;

        let (transport, client) = transport_with_stale_token(server.uri()).await;
        let message_id = transport
            .create_card_message("oc_x", json!({"config": {}, "elements": []}))
            .await
            .expect("卡片创建遇 99991663 应强刷并重试成功");
        assert_eq!(message_id, "om_fresh", "重试成功后必须返回新 message_id");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(
            read_cached_token(&client).await.as_deref(),
            Some("fresh-token")
        );
        server.verify().await;
    }

    /// 有界性:强刷后重试仍 99991663(例如 app 被禁用)不得再次强刷 ——
    /// token 端点恰好 1 次、消息端点恰好 2 次,错误原样上抛。
    #[tokio::test]
    async fn second_invalid_token_error_does_not_refresh_again() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_token_refresh(&server).await; // expect(1):多一次强刷会在 verify 时红
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // 无论新旧 token 一律 99991663(wiremock 对 Fn(&Request)
        // -> ResponseTemplate 有 Respond 实现,闭包直接可用)。
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with({
                let calls = calls.clone();
                move |_req: &wiremock::Request| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    ResponseTemplate::new(200).set_body_json(json!({
                        "code": 99991663,
                        "msg": "Invalid access token for authorization."
                    }))
                }
            })
            .mount(&server)
            .await;

        let (transport, _client) = transport_with_stale_token(server.uri()).await;
        let err = transport
            .send_text("oc_x", "hello")
            .await
            .expect_err("重试仍 99991663 必须上抛,不得无限强刷");
        assert!(err.contains("99991663"), "实际: {err}");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "消息端点应恰好两次:首发 + 强刷后重试,不得更多"
        );
        server.verify().await;
    }

    /// 传输层失败(唤醒瞬断):间隔 [`TRANSPORT_RETRY_DELAY`] 重试一次
    /// 后成功;持续失败时恰好两次尝试后上抛。用 start_paused 让 2s
    /// 等待瞬时完成,测试不拖慢套件。
    #[tokio::test(start_paused = true)]
    async fn transport_error_retries_exactly_once() {
        let _proxy = ProxyRuntimeTestGuard::new();
        use std::sync::atomic::Ordering::Relaxed;

        // 纯控制流单测:闭包是合成的,不走网络;transport 只需一个
        // 实例,base_url 指向永不拨号的端口,wire 级错误文案由
        // `outbound_error_classifiers` 单独锁定。
        let (transport, _client) = transport_with_stale_token("http://127.0.0.1:1".into()).await;

        // 首次传输失败、第二次成功 → 恢复。暂停时钟下顺带锁定
        // 重试间隔恰好是 TRANSPORT_RETRY_DELAY(sleep 被删或常量
        // 归零会在这里红,而不是静默退化成立即重试)。
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        let r: Result<(), String> = transport
            .outbound_retry(|| {
                let calls = calls.clone();
                async move {
                    if calls.fetch_add(1, Relaxed) == 0 {
                        Err(
                            "feishu 发送文本失败: HTTP request failed: error sending request"
                                .to_string(),
                        )
                    } else {
                        Ok(())
                    }
                }
            })
            .await;
        assert!(r.is_ok(), "传输瞬断重试后应成功: {r:?}");
        assert_eq!(calls.load(Relaxed), 2, "应恰好两次尝试");
        assert_eq!(
            started.elapsed(),
            TRANSPORT_RETRY_DELAY,
            "首发失败后必须等待 TRANSPORT_RETRY_DELAY 再重试"
        );

        // 持续传输失败 → 恰好两次尝试后原样上抛。
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let err = transport
            .outbound_retry(|| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Relaxed);
                    Err::<(), _>(
                        "feishu 发送文本失败: HTTP request failed: error sending request"
                            .to_string(),
                    )
                }
            })
            .await
            .expect_err("持续传输失败必须上抛");
        assert!(err.contains("HTTP request failed"), "实际: {err}");
        assert_eq!(calls.load(Relaxed), 2, "重试以一次为界");
    }

    #[tokio::test]
    async fn send_grant_card_returns_feishu_message_id_and_preserves_card_payload() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0,
                "msg": "success",
                "data": { "message_id": "om_grant_card_42" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (transport, _client) = transport_with_stale_token(server.uri()).await;
        let msg_id = ChannelTransport::send_grant_card(
            &transport,
            "oc_chat_1",
            7,
            "tw",
            "device=Studio tab=p1 agent=claude-code",
            r#"{"t":"tw","grant_id":"g1"}"#,
        )
        .await
        .expect("send_grant_card should succeed");
        assert_eq!(msg_id.as_deref(), Some("om_grant_card_42"));
        server.verify().await;
    }
}

#[cfg(test)]
#[path = "feishu_proxy_wait_tests.rs"]
mod proxy_wait_tests;
