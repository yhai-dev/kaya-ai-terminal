//! Slack 机器人适配器(2026-09-20 Slack 通道接入,对齐飞书形态)。
//!
//! spec: docs/superpowers/specs/2026-09-20-slack-channel-design.md。
//! 平台文档: Socket Mode(envelope 帧模型)与 Block Kit
//! block_actions 回调。本文件含三层:入站解析纯函数
//! (`dispatch_envelope`,离线 fixture 驱动单测,不碰网络 —— 与飞书
//! 「事件解析走纯函数」同款取舍)、出站 `SlackTransport`(Web API,
//! Task 4)、Socket Mode 连接层(`run_slack_bot_live` /
//! `run_slack_connection`,Task 5,wiremock + fake WS server 测试)。
//!
//! Socket Mode envelope 语义(Socket Mode 与飞书 WS 的关键差异):
//! 每帧必须回 ack(`envelope_id` 回显),否则 Slack 会重投该帧;
//! `type=disconnect` 是平台主动断连指令(link_disabled 等),连接层
//! 必须立即重连(不能等心跳超时才发现)。

use serde_json::Value;

use super::feishu::CardAction;
use super::{ChannelKind, InboundMessage, UnsupportedContent, WsInbound};

/// Slack 渠道配置。`base_url` 是测试覆盖点(缺省 https://slack.com,
/// wiremock 指向本地),与 feishu `FeishuConfig.base_url` 同款形态。
/// Clone:reconnect_loop 的 connect 工厂每轮 clone 移进 boxed future
/// (对齐 FeishuConfig;见 run_slack_bot_live)。
#[derive(Clone)]
pub struct SlackConfig {
    pub bot_token: String,
    pub app_token: String,
    /// 测试覆盖用(缺省 https://slack.com);wiremock 指向本地。
    pub base_url: Option<String>,
    pub locale: crate::llm::locale::Locale,
}

impl SlackConfig {
    pub fn api_base(&self) -> &str {
        self.base_url.as_deref().unwrap_or("https://slack.com")
    }
}

pub enum SlackDispatch {
    Ignore,
    Inbound(WsInbound),
    /// Slack 发来 disconnect 控制帧(link_disabled 等),连接层立即重连。
    Reconnect,
}

pub struct EnvelopeOutcome {
    /// 需要回 ack 的 envelope_id(Socket Mode 每帧必须 ack,否则 Slack 重投)。
    pub ack_id: Option<String>,
    pub dispatch: SlackDispatch,
}

/// Socket Mode envelope 纯函数解析(对齐 feishu_ws::dispatch_payload 的
/// 测试模式):防御性解析,任何字段不符预期一律 Ignore,绝不 panic。
/// bot_user_id 用于滤掉自己发出的消息(回声)。
pub fn dispatch_envelope(text: &str, bot_user_id: &str) -> EnvelopeOutcome {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return EnvelopeOutcome {
            ack_id: None,
            dispatch: SlackDispatch::Ignore,
        };
    };
    let ack_id = v
        .get("envelope_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let dispatch = match v.get("type").and_then(Value::as_str) {
        Some("events_api") => parse_message_event(v.get("payload"), bot_user_id),
        Some("interactive") => parse_block_actions(v.get("payload")),
        Some("disconnect") => SlackDispatch::Reconnect,
        _ => SlackDispatch::Ignore,
    };
    EnvelopeOutcome { ack_id, dispatch }
}

fn parse_message_event(payload: Option<&Value>, bot_user_id: &str) -> SlackDispatch {
    let Some(ev) = payload.and_then(|p| p.get("event")) else {
        return SlackDispatch::Ignore;
    };
    if ev.get("type").and_then(Value::as_str) != Some("message") {
        return SlackDispatch::Ignore;
    }
    // 回声过滤优先于一切 subtype 分流:自己发出的消息(含自己发的
    // 文件)绝不入站,否则会把 Slack 上自己发的消息再喂回 agent loop。
    let user = ev.get("user").and_then(Value::as_str).unwrap_or("");
    if user.is_empty() || user == bot_user_id {
        return SlackDispatch::Ignore;
    }
    let chat_id = ev.get("channel").and_then(Value::as_str).unwrap_or("");
    if chat_id.is_empty() {
        return SlackDispatch::Ignore;
    }
    let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
    let msg_id = || {
        ev.get("client_msg_id")
            .and_then(Value::as_str)
            .or_else(|| ev.get("ts").and_then(Value::as_str))
            .unwrap_or("")
    };
    // subtype 分流(2026-09-20 Task 5,Task 3 评审遗留):控制型 subtype
    // (bot_message / message_changed / message_deleted / thread_broadcast
    // 等)维持 Ignore;内容型(判据:event 带 files / attachments 字段且
    // 无可用 text,file_share 是典型形态)产出 Unsupported —— 此前这类
    // 消息被静默丢弃,用户视角是「机器人挂了」(对齐飞书 2026-09-05
    // Unsupported 通路,接线层 dispatch_unsupported 准入 + 冷却 + 回提示,
    // 渠道无关零改动)。subtype 非字符串是畸形事件,fail closed 归 Ignore。
    if let Some(subtype_v) = ev.get("subtype") {
        let subtype = subtype_v.as_str().unwrap_or("");
        let has_rich_content = ev.get("files").is_some() || ev.get("attachments").is_some();
        if !subtype.is_empty() && has_rich_content && text.is_empty() {
            return SlackDispatch::Inbound(WsInbound::Unsupported(UnsupportedContent {
                kind: ChannelKind::Slack,
                chat_id: chat_id.to_owned(),
                msg_id: msg_id().to_owned(),
                msg_type: subtype.to_owned(),
                sender: user.to_owned(),
            }));
        }
        return SlackDispatch::Ignore;
    }
    if text.is_empty() {
        return SlackDispatch::Ignore;
    }
    SlackDispatch::Inbound(WsInbound::Message(InboundMessage {
        kind: ChannelKind::Slack,
        chat_id: chat_id.to_owned(),
        msg_id: msg_id().to_owned(),
        text: text.to_owned(),
        sender: user.to_owned(),
    }))
}

fn parse_block_actions(payload: Option<&Value>) -> SlackDispatch {
    let Some(p) = payload else {
        return SlackDispatch::Ignore;
    };
    if p.get("type").and_then(Value::as_str) != Some("block_actions") {
        return SlackDispatch::Ignore;
    }
    let Some(action) = p
        .get("actions")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return SlackDispatch::Ignore;
    };
    let Some(value) = action.get("value").and_then(Value::as_str) else {
        return SlackDispatch::Ignore;
    };
    let operator = p
        .get("user")
        .and_then(|u| u.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if operator.is_empty() {
        return SlackDispatch::Ignore; // 准入要用,fail closed
    }
    SlackDispatch::Inbound(WsInbound::Card(CardAction {
        operator_open_id: operator.to_owned(),
        fingerprint: value.to_owned(),
        // token 留 None:envelope_id 每次交互投递都换新(用户双击产生两个
        // 不同 envelope_id),用它做 dedup key 会让双击穿透去重(重复确认
        // 文案 + config-edit 授权无 write_watch 消费检测时必补第二回合)。
        // 回退 (open_message_id=message.ts, fingerprint) 复合 —— 重投与
        // 双击复合不变,同一授权重新发新卡是新 ts 不误伤(对齐飞书语义)。
        token: None,
        open_message_id: p
            .get("message")
            .and_then(|m| m.get("ts"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        open_chat_id: p
            .get("channel")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    }))
}

/// 构造授权按钮的 value(Slack button value 是 string,上限 2000 字符):
/// 指纹先整体 parse 校验必须是 JSON object(回调侧 parse_grant_decision
/// 按 object 解析,非 object 必被拒 —— 构造侧同一口径),再按原 key
/// 顺序追加 `"d"` 决议字段。decision 经 serde_json 转义,绝不裸拼;
/// 指纹非 JSON / 非 object(数组等,`Value["d"]` 赋值会 panic)一律
/// 以空对象为底,回调侧 parse_grant_decision fail closed 拒收。
///
/// 为什么不是「parse 成 Value 再 insert 后 to_string」:serde_json 的
/// Map 在本 workspace 未启 preserve_order feature(BTreeMap,零新依赖
/// 约束下不能改 Cargo.toml 开启),重序列化会把 key 按字母重排 ——
/// 语义无害(回调侧按字段解析、key 序不保证本就是既定契约,见
/// channels/mod.rs parse_grant_decision 头注释),但原序追加可读性
/// 更好且与 fixtures 快照逐字节一致。指纹已含 "d" 时追加在后,
/// 回调侧 Value 解析后者覆盖前者,语义与 insert 一致。
pub fn grant_button_value(fingerprint: &str, decision: &str) -> String {
    // decision 是内部静态字符串("allow" / "deny"),序列化不可能失败。
    let d = serde_json::to_string(decision).unwrap_or_else(|_| "\"deny\"".to_string());
    let trimmed = fingerprint.trim();
    let is_object = serde_json::from_str::<Value>(trimmed)
        .map(|v| v.is_object())
        .unwrap_or(false);
    if !is_object {
        return format!("{{\"d\":{d}}}");
    }
    // is_object 保证了 trimmed 以 '{' 开头、'}' 结尾。
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        format!("{{\"d\":{d}}}")
    } else {
        format!("{{{inner},\"d\":{d}}}")
    }
}

// ───────────────────────── 出站 transport(Task 4)─────────────────────────

use std::collections::HashMap;

use parking_lot::Mutex;
use serde_json::json;

use super::outbound::{ChannelTransport, OutboundUpdate, TaggedUpdate};
use crate::llm::locale::Locale;

/// Slack 单条消息文本上限(对齐飞书 CARD_CHAR_LIMIT 语义,超出分片续发)。
const SLACK_TEXT_LIMIT: usize = 4000;

/// 流式消息正文软上限(对齐飞书 STREAM_CARD_BODY_LIMIT 语义):Delta 累计
/// 正文超过本值即截断并追加尾部标注,此后增量不再上屏(Finish 仍发完整
/// 分片)—— 没有这层保护时,长 turn 中途超平台单消息上限后每次
/// chat.update 都被 Slack 拒、消息冻结在半途。预留空间容纳标注文本
/// (zh/en 取较长者)与瞬态状态行。
const SLACK_STREAM_BODY_LIMIT: usize = SLACK_TEXT_LIMIT - 128;

/// 单个 chat 的流式回复上下文(Start 占位消息 + 累计正文/状态行)。
struct SlackChatCtx {
    /// Start 占位消息的 ts(chat.update 的目标)。
    ts: String,
    /// 累计正文(Delta 增量累加 —— outbound.rs 契约:「按序拼接即为
    /// 已推送前缀」)+ 瞬态工具状态行,渲染时拼接,对齐 FeishuTransport
    /// 的卡片内容模型。
    text: String,
    status: Option<String>,
    /// 流式截断只发生一次(截断后增量不再上屏,一次性 app_log 据此
    /// 去重)—— 对齐飞书 ctx.truncation_noted。
    truncation_noted: bool,
}

/// Slack Web API 的代理代次缓存:代理设置变更会提升
/// `net::proxy::generation()`,旧 client 内嵌的代理配置随即失效 ——
/// 下次请求按新代次重建(对齐 `LLMState::tavily_http` 的失效语义),
/// 渠道长生命周期内绝不冻结启动时的 client。
struct SlackHttpCache {
    generation: u64,
    client: reqwest::Client,
}

/// 构造绑定**当前**代理运行态的 Slack REST client。
/// 代理运行态不可用 → Err(fail closed,绝不静默直连)。
fn build_slack_http() -> Result<reqwest::Client, String> {
    crate::net::proxy_reqwest::build_reqwest12_for(
        crate::net::proxy::ProxyScope::Channels,
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)),
    )
    .map_err(|_| crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())
}

/// Slack 渠道的出站传输实现:Web API(chat.postMessage / chat.update)。
/// `chats` 登记表按 (chat_id, generation) 做代次防护 —— 硬契约:
/// 代次不符的更新一律静默忽略(signal-prev 重叠期旧 turn 残余不得
/// 写进新 turn 的上下文,见 outbound.rs 模块头)。
pub struct SlackTransport {
    /// 代理代次缓存(见 [`SlackHttpCache`])。
    http: Mutex<Option<SlackHttpCache>>,
    base_url: String,
    bot_token: String,
    /// chat_id → (代次, 上下文)。
    chats: Mutex<HashMap<String, (u64, SlackChatCtx)>>,
    locale: Locale,
}

/// 思考占位文案(zh/en)。
fn thinking_text(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "思考中…"
    } else {
        "Thinking…"
    }
}

/// 批准/拒绝按钮文案(zh:批准/拒绝;en:Approve/Deny)—— 与飞书
/// grant_button_labels 同款口径。
fn grant_button_labels(locale: Locale) -> (&'static str, &'static str) {
    if locale.is_zh() {
        ("批准", "拒绝")
    } else {
        ("Approve", "Deny")
    }
}

/// 授权请求类型码(events_sink 的 GrantRequest.title,"tw"/"ce")→
/// 本地化标题文案。sink 只传类型码,locale 文案全部集中在渲染层
/// (本模块)—— 与 feishu grant_title 同一映射,用户绝不应看到字面
/// `*tw*`。
fn grant_title(type_code: &str, locale: Locale) -> String {
    match (type_code, locale.is_zh()) {
        ("tw", true) => "terminal_write 授权请求".into(),
        ("tw", false) => "terminal_write authorization".into(),
        ("ce", true) => "agent_config 修改授权请求".into(),
        ("ce", false) => "agent_config edit authorization".into(),
        (other, _) => other.to_string(),
    }
}

/// 空 Finish(LLM 回合零产出)的占位消息收尾说明 —— 不留「思考中…」
/// 死消息(对齐飞书 empty_reply_note)。
fn empty_reply_note(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "(本次回复为空)"
    } else {
        "(Empty reply)"
    }
}

/// 流式正文超长截断的尾部标注(zh/en,与飞书 stream_truncated_tail
/// 同文案)。
fn stream_truncated_tail(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "\n\n…(内容过长已截断,完整回复稍后分段发送)"
    } else {
        "\n\n… (truncated — the full reply will be sent in parts when finished)"
    }
}

/// 流式截断:按 Unicode 字符截到软上限(不切半个字符)+ 尾部标注。
fn cap_stream_text(text: &str, locale: Locale) -> String {
    text.chars()
        .take(SLACK_STREAM_BODY_LIMIT)
        .collect::<String>()
        + stream_truncated_tail(locale)
}

/// 中断标记(Interrupted 有半截正文时附在尾部)。
fn interrupted_marker(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "(已中断)"
    } else {
        "(Interrupted)"
    }
}

/// 空载荷 Interrupted 的收尾说明(对齐飞书 superseded_note 语义:
/// 不留「思考中…」死消息)。
fn interrupted_empty_note(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "(该回复已被新消息取代)"
    } else {
        "(This reply was superseded by a newer message)"
    }
}

/// `Error(detail)` 的收尾文案(详情随文,双语)。
fn error_text(locale: Locale, detail: &str) -> String {
    if locale.is_zh() {
        format!("⚠️ kaya 出错了\n\n{detail}")
    } else {
        format!("⚠️ kaya ran into an error\n\n{detail}")
    }
}

/// 错误终态消息 chat.update 失败后的降级补发文案(不含错误详情 —
/// 详情文本本身可能触发平台校验失败,对齐飞书 error_fallback_text)。
fn error_fallback_text(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "⚠️ kaya 出错了,详情见 kaya 桌面端。"
    } else {
        "⚠️ kaya ran into an error — see the kaya desktop app for details."
    }
}

/// `ErrorNoDetail`(LLM 异常收尾但无错误详情)的收尾文案。
fn no_detail_error_text(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "⚠️ LLM 出错了(无详情),本轮已结束 —— 请重试。"
    } else {
        "⚠️ The LLM hit an error (no details) — this turn has ended; please try again."
    }
}

/// 流式渲染:累计正文 + 瞬态工具状态行拼接(对齐飞书卡片内容模型)。
fn render(text: &str, status: &Option<String>) -> String {
    match status {
        Some(s) if !s.is_empty() => format!("{text}\n{s}"),
        _ => text.to_owned(),
    }
}

/// Slack Web API 调用:HTTP 200 也可能是逻辑失败(`{"ok":false,"error":…}`),
/// 必须显式检查;429 按 Retry-After 头退避后重试一次;传输层失败 2s 后
/// 重试一次(对齐飞书 outbound_retry 形态)。
type SlackHttpFactory<'a> = &'a (dyn Fn() -> Result<reqwest::Client, String> + Send + Sync);

pub(crate) async fn slack_api(
    http: SlackHttpFactory<'_>,
    base_url: &str,
    token: &str,
    method: &str,
    body: Value,
) -> Result<Value, String> {
    let url = format!("{}/api/{method}", base_url.trim_end_matches('/'));
    async fn send(
        http: SlackHttpFactory<'_>,
        url: &str,
        token: &str,
        body: &Value,
    ) -> Result<reqwest::Response, String> {
        // factory必须在每次attempt、所有退避之后调用;不得借入固定快照。
        http()?
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())
    }
    // 传输层失败 2s 后重试一次。
    let mut resp = match send(http, &url, token, &body).await {
        Ok(r) => r,
        Err(e) => {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            send(http, &url, token, &body)
                .await
                .map_err(|e2| format!("{e};重试仍失败: {e2}"))?
        }
    };
    // 429:按 Retry-After 退避后重试一次(缺省 1s)。封顶 30s:该函数
    // 同时服务出站 writer(单一写任务,大值会冻结在途 turn 的 Finish/
    // 错误收尾)与连接层(auth.test / connections.open,sleep 不与
    // shutdown 竞速),服务器给的任意值不能无界阻塞。
    if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let wait = resp
            .headers()
            .get("Retry-After")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1)
            .min(30);
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        resp = send(http, &url, token, &body).await?;
    }
    let status = resp.status();
    let v: Value = resp
        .json()
        .await
        .map_err(|e| format!("{method} 响应非 JSON: {e}"))?;
    if !status.is_success() {
        return Err(format!("{method} HTTP {status}: {v}"));
    }
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v)
    } else {
        let err = v.get("error").and_then(Value::as_str).unwrap_or("unknown");
        Err(format!("{method}: {err}"))
    }
}

impl SlackTransport {
    pub fn new(cfg: &SlackConfig) -> Result<Self, String> {
        // 应用级代理(2026-10-30):REST 出口统一走代理感知构造器。
        // 启动即 fail fast(代理运行态不可用 → Err),运行时设置变化由
        // [`Self::http`] 按代次重建。
        // 代次先读再建:构建期间若有变化,缓存代次偏旧 → 下次请求重建
        // (偏新会把旧 client 当新代次复用,不可取)。
        let generation = crate::net::proxy::generation();
        let client = build_slack_http()?;
        Ok(Self {
            http: Mutex::new(Some(SlackHttpCache { generation, client })),
            base_url: cfg.api_base().to_owned(),
            bot_token: cfg.bot_token.clone(),
            chats: Mutex::new(HashMap::new()),
            locale: cfg.locale,
        })
    }

    /// 返回绑定当前代理代次的 REST client(代次变化则重建并回填缓存)。
    fn http(&self) -> Result<reqwest::Client, String> {
        // 同步锁竞争也可能跨代次:先获锁再读generation,构建/回填/返回
        // 均在同一锁范围内,不能拿等待前的代次匹配旧缓存。
        let mut cache = self.http.lock();
        let generation = crate::net::proxy::generation();
        if let Some(cached) = cache.as_ref() {
            if cached.generation == generation {
                return Ok(cached.client.clone());
            }
        }
        let client = build_slack_http()?;
        *cache = Some(SlackHttpCache {
            generation,
            client: client.clone(),
        });
        Ok(client)
    }

    async fn post_message(
        &self,
        chat_id: &str,
        text: &str,
        blocks: Option<Value>,
    ) -> Result<String, String> {
        let mut body = json!({ "channel": chat_id, "text": text });
        if let Some(b) = blocks {
            body["blocks"] = b;
        }
        let v = slack_api(
            &|| self.http(),
            &self.base_url,
            &self.bot_token,
            "chat.postMessage",
            body,
        )
        .await?;
        v.get("ts")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "chat.postMessage 响应缺 ts".to_string())
    }

    async fn update_message(
        &self,
        chat_id: &str,
        ts: &str,
        text: &str,
        blocks: Option<Value>,
    ) -> Result<(), String> {
        let mut body = json!({ "channel": chat_id, "ts": ts, "text": text });
        if let Some(b) = blocks {
            body["blocks"] = b;
        }
        slack_api(
            &|| self.http(),
            &self.base_url,
            &self.bot_token,
            "chat.update",
            body,
        )
        .await
        .map(|_| ())
    }

    /// 代次守卫地取出并移除当前上下文:只有 (chat_id, generation)
    /// 相符才摘除(返回 Some);无上下文或代次不符一律 None —— 旧
    /// turn 的残余收尾不得动新 turn 的上下文(硬契约)。
    fn take_ctx(&self, chat_id: &str, generation: u64) -> Option<SlackChatCtx> {
        let mut chats = self.chats.lock();
        match chats.get(chat_id) {
            Some((gen, _)) if *gen == generation => chats.remove(chat_id).map(|(_, ctx)| ctx),
            _ => None,
        }
    }

    /// 终态收尾统一路径(Interrupted / Error / ErrorNoDetail):占位
    /// 消息 chat.update 成终态文案;update 失败时降级 push_text 补发
    /// `fallback`(占位消息可能已删/过期),两次都失败才上抛。
    async fn finalize_terminal(
        &self,
        chat_id: &str,
        generation: u64,
        text: &str,
        fallback: &str,
    ) -> Result<(), String> {
        let Some(ctx) = self.take_ctx(chat_id, generation) else {
            return Ok(());
        };
        self.update_or_fallback(chat_id, &ctx.ts, text, fallback)
            .await
    }

    /// chat.update 失败时降级 push_text 补发(占位消息可能已删/过期),
    /// 两次都失败才上抛。
    async fn update_or_fallback(
        &self,
        chat_id: &str,
        ts: &str,
        text: &str,
        fallback: &str,
    ) -> Result<(), String> {
        match self.update_message(chat_id, ts, text, None).await {
            Ok(()) => Ok(()),
            Err(e) => self
                .push_text(chat_id, fallback)
                .await
                .map_err(|e2| format!("{e};降级补发亦失败: {e2}")),
        }
    }

    /// 流式截断的一次性 app_log(每 turn 至多一条,由
    /// `SlackChatCtx.truncation_noted` 去重;节流键对齐飞书
    /// `feishu_stream_truncated` 先例)。
    async fn note_stream_truncated(&self, chat_id: &str) {
        super::log_channel_warn(
            "slack_stream_truncated",
            "slack_stream_truncated",
            json!({
                "kind": "slack",
                "chat_id": chat_id,
                "error": format!("流式消息正文超 {SLACK_STREAM_BODY_LIMIT} 字符,已截断"),
            }),
        )
        .await;
    }
}

#[async_trait::async_trait]
impl ChannelTransport for SlackTransport {
    async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
        match &update.update {
            OutboundUpdate::Start => {
                let ts = self
                    .post_message(chat_id, thinking_text(self.locale), None)
                    .await?;
                self.chats.lock().insert(
                    chat_id.to_owned(),
                    (
                        update.generation,
                        SlackChatCtx {
                            ts,
                            text: String::new(),
                            status: None,
                            truncation_noted: false,
                        },
                    ),
                );
                Ok(())
            }
            // Delta 是**增量**(outbound.rs 契约:「按序拼接即为已推送
            // 前缀」,writer 每次 flush 只发 pending 增量)—— 必须
            // push_str 累加,覆写会让流式回复只剩最新一片(review C1)。
            OutboundUpdate::Delta(text) => {
                let mut truncated_now = false;
                let (ts, combined) = {
                    let mut chats = self.chats.lock();
                    let Some((gen, ctx)) = chats.get_mut(chat_id) else {
                        return Ok(());
                    };
                    if *gen != update.generation {
                        return Ok(()); // 代次不符静默忽略
                    }
                    if !ctx.truncation_noted {
                        ctx.text.push_str(text);
                        // 流式长度上限保护(review I3,对齐飞书 2026-09-05
                        // STREAM_CARD_BODY_LIMIT 修复):超软上限即截断 +
                        // 尾部标注,后续增量不再上屏(Finish 仍发完整分片)
                        // —— 否则长 turn 中途超平台单消息上限后每次
                        // chat.update 都被拒、消息冻结在半途。
                        if ctx.text.chars().count() > SLACK_STREAM_BODY_LIMIT {
                            ctx.text = cap_stream_text(&ctx.text, self.locale);
                            ctx.truncation_noted = true;
                            truncated_now = true;
                        }
                    }
                    let combined = render(&ctx.text, &ctx.status);
                    // 防御性截断(同 ToolStatus 分支):状态行叠在已截断
                    // 正文之后可能顶破平台单消息上限。
                    let combined = if combined.chars().count() > SLACK_TEXT_LIMIT {
                        cap_stream_text(&combined, self.locale)
                    } else {
                        combined
                    };
                    (ctx.ts.clone(), combined)
                };
                if truncated_now {
                    self.note_stream_truncated(chat_id).await;
                }
                self.update_message(chat_id, &ts, &combined, None).await
            }
            OutboundUpdate::ToolStatus(line) => {
                let mut truncated_now = false;
                let (ts, combined) = {
                    let mut chats = self.chats.lock();
                    let Some((gen, ctx)) = chats.get_mut(chat_id) else {
                        return Ok(());
                    };
                    if *gen != update.generation {
                        return Ok(());
                    }
                    ctx.status = Some(line.clone());
                    let combined = render(&ctx.text, &ctx.status);
                    // 防御性截断:状态行叠在已截断正文之后仍可能顶破平台
                    // 单消息上限(软上限的 128 字符预留只够常规短状态行)。
                    let combined = if combined.chars().count() > SLACK_TEXT_LIMIT {
                        if !ctx.truncation_noted {
                            ctx.truncation_noted = true;
                            truncated_now = true;
                        }
                        cap_stream_text(&combined, self.locale)
                    } else {
                        combined
                    };
                    (ctx.ts.clone(), combined)
                };
                if truncated_now {
                    self.note_stream_truncated(chat_id).await;
                }
                self.update_message(chat_id, &ts, &combined, None).await
            }
            OutboundUpdate::Finish(full) => {
                let Some(ctx) = self.take_ctx(chat_id, update.generation) else {
                    return Ok(());
                };
                // 空 Finish(LLM 回合零产出,events_sink 实发 Finish(""))
                // —— review I2:split_text_chunks("") 是空 Vec,分片循环
                // 零次执行会留下永久「思考中…」死消息;占位消息 update 成
                // 收尾说明(对齐飞书 2026-09-05 empty_reply_note 修复)。
                if full.is_empty() {
                    let note = empty_reply_note(self.locale);
                    return self.update_or_fallback(chat_id, &ctx.ts, note, note).await;
                }
                // 首段 update 原消息,余段 postMessage 续发;单片失败不丢
                // 后续分片(对齐 feishu finish_chunk_failure 语义,记 stderr)。
                let chunks = super::split_text_chunks(full, SLACK_TEXT_LIMIT);
                for (i, chunk) in chunks.iter().enumerate() {
                    let r = if i == 0 {
                        self.update_message(chat_id, &ctx.ts, chunk, None).await
                    } else {
                        self.post_message(chat_id, chunk, None).await.map(|_| ())
                    };
                    if let Err(e) = r {
                        eprintln!("[channel] slack finish chunk {i} failed: {e}");
                    }
                }
                Ok(())
            }
            // 被打断的 turn:半截正文收尾成「正文 + (已中断)」;空载荷
            // 给「已被新消息取代」说明 —— 不留「思考中…」死消息(对齐
            // 飞书 interrupt_reply 语义)。
            OutboundUpdate::Interrupted(full) => {
                let text = if full.is_empty() {
                    interrupted_empty_note(self.locale).to_string()
                } else {
                    // 半截正文可能超长:先截正文(对齐飞书 interrupt_reply
                    // 复用流式软上限)再附中断标记 —— 不截断时 chat.update
                    // 被平台拒,降级补发只剩裸 (已中断),正文永远缺中断
                    // 标记;若整体截 marked 反而会把尾部标记一起切掉。
                    let capped_full = if full.chars().count() > SLACK_STREAM_BODY_LIMIT {
                        cap_stream_text(full, self.locale)
                    } else {
                        full.clone()
                    };
                    format!("{capped_full}\n{}", interrupted_marker(self.locale))
                };
                let fallback = interrupted_marker(self.locale).to_string();
                self.finalize_terminal(chat_id, update.generation, &text, &fallback)
                    .await
            }
            OutboundUpdate::Error(detail) => {
                let text = error_text(self.locale, detail);
                self.finalize_terminal(
                    chat_id,
                    update.generation,
                    &text,
                    error_fallback_text(self.locale),
                )
                .await
            }
            OutboundUpdate::ErrorNoDetail => {
                let text = no_detail_error_text(self.locale);
                self.finalize_terminal(chat_id, update.generation, text, text)
                    .await
            }
            // 桌面用户输入的镜像回显:直发一条,不进 chats 表、不看
            // 代次(与在途流式消息互不干扰,对齐飞书 UserEcho 隔离语义)。
            OutboundUpdate::UserEcho(text) => {
                let prefix = if self.locale.is_zh() { "你:" } else { "You: " };
                self.post_message(chat_id, &format!("{prefix}{text}"), None)
                    .await
                    .map(|_| ())
            }
            // 授权请求:Block Kit 双按钮卡片,直发不进 chats 表、不看
            // 代次(同 UserEcho)。按钮 value = 指纹 JSON + "d" 决议,
            // 回调侧 parse_grant_decision 按它路由。title 是裸类型码
            // ("tw"/"ce"),本地化标题由渲染层 grant_title 映射
            // (review I1,对齐 feishu grant_title)。
            OutboundUpdate::GrantRequest {
                title,
                detail,
                fingerprint,
            } => {
                let (approve, deny) = grant_button_labels(self.locale);
                let title_text = grant_title(title, self.locale);
                let blocks = json!([
                    { "type": "section", "text": { "type": "mrkdwn",
                        "text": format!("*{title_text}*\n{detail}") } },
                    { "type": "actions", "elements": [
                        { "type": "button", "action_id": "kaya_grant_allow",
                          "text": { "type": "plain_text", "text": approve },
                          "style": "primary",
                          "value": grant_button_value(fingerprint, "allow") },
                        { "type": "button", "action_id": "kaya_grant_deny",
                          "text": { "type": "plain_text", "text": deny },
                          "style": "danger",
                          "value": grant_button_value(fingerprint, "deny") },
                    ]},
                ]);
                let fallback = format!("{title_text}\n{detail}");
                self.post_message(chat_id, &fallback, Some(blocks))
                    .await
                    .map(|_| ())
            }
        }
    }

    /// 即发即弃文本推送(迁移/主动通知等):直发,不读不写 chats 表。
    async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
        self.post_message(chat_id, text, None).await.map(|_| ())
    }

    /// 授权卡片决议后的原地收尾:chat.update 把原卡改写成终态文本,
    /// `blocks: []` 摘掉按钮(防重复点击)。
    async fn resolve_card_action(
        &self,
        chat_id: &str,
        message_id: &str,
        resolved_text: &str,
    ) -> Result<(), String> {
        self.update_message(chat_id, message_id, resolved_text, Some(json!([])))
            .await
    }
}

// ───────────────────────── 连接层(Task 5,Socket Mode)─────────────────────

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};

use super::feishu_ws::LivenessTracker;

/// Socket Mode 帧看门狗:120s 无帧判死(对齐 feishu_ws HEARTBEAT_TIMEOUT)。
/// 区分「连不上」(connect/协商 Err)与「连上了但平台不推事件」的唯一
/// 兜底 —— 没有它后者会让连接假活(2026-09-05 飞书同因加观测)。
const FRAME_WATCHDOG: std::time::Duration = std::time::Duration::from_secs(120);

/// WS 建连超时(对齐 feishu_ws CONNECT_TIMEOUT 的理由:连接器内部虽有
/// 10s 超时,外层再包一层保证对端半开(不回握手指)时不会无限挂起,
/// shutdown 期间外层 select 等不到连接返回就无法收敛。超时按连接失败
/// 处理,走外层退避重连)。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 代理配置代次变化期间连接需要主动退出、交给外层 `reconnect_loop`
/// 退避重连的固定原因(Task 11:复用既有 supervisor,不自建循环)。
pub(crate) const PROXY_CHANGED_REASON: &str = "slack ws 代理配置已变更,重连";

/// auth.test 拿 bot 自己的 user_id(回声过滤用)。拿不到是硬失败 ——
/// 不过滤回声会把 Slack 上自己发的消息再喂回 agent loop。
async fn fetch_bot_user_id(
    http: SlackHttpFactory<'_>,
    base_url: &str,
    bot_token: &str,
) -> Result<String, String> {
    let v = slack_api(http, base_url, bot_token, "auth.test", json!({})).await?;
    v.get("user_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "auth.test 响应缺 user_id".to_string())
}

/// 单次 Socket Mode 连接的生命周期(对齐 feishu_ws::run_ws_connection):
/// auth.test(取 bot user_id,回声过滤)→ apps.connections.open 换
/// WSS URL → connect → 逐帧 ack + dispatch → 看门狗。Ok 只在优雅
/// shutdown 时返回;其余一律 Err 交给 reconnect_loop 退避重连。
async fn run_slack_connection(
    cfg: &SlackConfig,
    http: SlackHttpFactory<'_>,
    inbound_tx: mpsc::UnboundedSender<WsInbound>,
    shutdown: watch::Receiver<bool>,
    on_connected: Option<&(dyn Fn() + Send + Sync)>,
    liveness: Option<&LivenessTracker>,
) -> Result<(), String> {
    run_slack_connection_inner(
        cfg,
        http,
        inbound_tx,
        shutdown,
        on_connected,
        liveness,
        FRAME_WATCHDOG,
    )
    .await
}

/// [`run_slack_connection`] 本体;`watchdog` 是测试注入点(生产恒
/// FRAME_WATCHDOG,测试注入毫秒级短路,不占墙钟)。
#[allow(clippy::too_many_arguments)]
async fn run_slack_connection_inner(
    cfg: &SlackConfig,
    http: SlackHttpFactory<'_>,
    inbound_tx: mpsc::UnboundedSender<WsInbound>,
    mut shutdown: watch::Receiver<bool>,
    on_connected: Option<&(dyn Fn() + Send + Sync)>,
    liveness: Option<&LivenessTracker>,
    watchdog: std::time::Duration,
) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::Message as M;

    let bot_user_id = fetch_bot_user_id(http, cfg.api_base(), &cfg.bot_token).await?;
    // Socket Mode 连接凭证是 app-level token(xapp-…),不是 bot token。
    let open = slack_api(
        http,
        cfg.api_base(),
        &cfg.app_token,
        "apps.connections.open",
        json!({}),
    )
    .await?;
    let wss = open
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "apps.connections.open 响应缺 url".to_string())?;
    // 先订阅再建连:两条 REST 协商期间若代理已变化,immediate 标志让
    // 本条连接直接作废,外层下一轮用新代理重谈(不白建一条连接)。
    // 目标命中隐式直连时不订阅:路由不经过代理,变更不该打断它。
    let mut proxy_changes = if crate::net::proxy_ws::target_bypasses_proxy(wss) {
        None
    } else {
        let (proxy_changed, changes) =
            crate::net::proxy::subscribe_proxy_changes_since(crate::net::proxy::generation());
        if proxy_changed {
            return Err(PROXY_CHANGED_REASON.to_string());
        }
        Some(changes)
    };
    // 2026-10-30 应用级代理:WSS 升级统一走 `net::proxy_ws::connect_proxy_ws`
    // (直连 / HTTP(S) CONNECT / SOCKS5 由应用代理运行态决定;运行态
    // 不可用 → Err fail closed,绝不回落直连)。
    let ws = tokio::time::timeout(
        CONNECT_TIMEOUT,
        crate::net::proxy_ws::connect_proxy_ws_for(crate::net::proxy::ProxyScope::Channels, wss),
    )
    .await
    .map_err(|_| format!("slack ws 连接超时({}s)", CONNECT_TIMEOUT.as_secs()))?
    .map_err(|e| format!("slack ws 连接失败: {e}"))?;
    eprintln!("[channel] slack ws connected");
    // WSS 握手成功 → 外层清掉连接级错误共享槽(status.last_error 恢复
    // None;对齐 feishu on_connected 语义)。协商与 connect 失败都直接
    // return Err,天然不会误清。
    if let Some(cb) = on_connected {
        cb();
    }
    let (mut write, mut read) = ws.split();
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                let _ = write.send(M::Close(None)).await;
                return Ok(());
            }
            changed = crate::net::proxy_ws::wait_proxy_change(&mut proxy_changes) => {
                // 代理代次变化 → 关闭本条连接后返回 Err,由外层
                // reconnect_loop 退避重连(唯一一次,不会重复触发)。
                if !changed {
                    return Err("slack 代理配置监听已关闭".to_string());
                }
                let _ = write.send(M::Close(None)).await;
                return Err(PROXY_CHANGED_REASON.to_string());
            }
            frame = tokio::time::timeout(watchdog, read.next()) => {
                let frame =
                    frame.map_err(|_| "slack ws 帧看门狗超时,判定连接死亡".to_string())?;
                let Some(Ok(msg)) = frame else {
                    // None(流结束)/ Err(读帧失败)→ 连接视为终结。
                    return Err("slack ws 连接终结(流结束或读帧失败)".to_string());
                };
                if let Some(t) = liveness {
                    t.note_frame();
                }
                let text = match msg {
                    M::Text(t) => t,
                    M::Ping(d) => {
                        // 显式回 Pong:split 后 tungstenite 自动排队的
                        // pong 要等下一次写才 flush,安静连接上可能被
                        // 平台判死(对齐 feishu_ws 的显式 Ping→Pong)。
                        if write.send(M::Pong(d)).await.is_err() {
                            return Err("slack ws 回 Pong 失败".to_string());
                        }
                        continue;
                    }
                    M::Close(_) => return Err("slack ws 收到 Close 帧".to_string()),
                    // Binary / Pong 等:Socket Mode 载荷恒为文本 JSON,
                    // 其余帧忽略(不处理、不断连 —— 见模块头 envelope 语义)。
                    _ => continue,
                };
                let out = dispatch_envelope(&text, &bot_user_id);
                // Socket Mode 每帧必须 ack(envelope_id 回显),否则 Slack
                // 重投该帧 —— 与飞书「恒 200 ACK」同款协议约束。
                if let Some(id) = out.ack_id {
                    let ack = json!({"envelope_id": id}).to_string();
                    if write.send(M::Text(ack.into())).await.is_err() {
                        return Err("slack ws 回 ack 失败".to_string());
                    }
                }
                match out.dispatch {
                    SlackDispatch::Inbound(msg) => {
                        if let Some(t) = liveness {
                            t.note_inbound();
                        }
                        // 接线层拆了(dispatch task 退出,通道关闭)→
                        // 优雅退出,不当连接错误重连。
                        if inbound_tx.send(msg).is_err() {
                            return Ok(());
                        }
                    }
                    // disconnect 控制帧(link_disabled 等):平台主动断连
                    // 指令,立即 Err 让外层重连(不等看门狗才发现)。
                    SlackDispatch::Reconnect => {
                        return Err("slack 要求断开重连(disconnect 帧)".to_string());
                    }
                    SlackDispatch::Ignore => {}
                }
            }
        }
    }
}

/// Slack bot 主循环(src-tauri channel_start 接线用):REST 出口经
/// 应用级代理感知构造器(**每轮连接尝试重建**,代理设置变化后的下一轮
/// 即用新配置,不冻结启动时 client)+ reconnect_loop 指数退避重连。
/// 观测三层(stderr + ConnErrorSlot + app_log 去重)由
/// reconnect_loop 统一承担,本层只补「连接建立清错误槽」的
/// on_connected 回调与接收侧活性打点(均对齐飞书
/// run_feishu_bot_with_client_live)。`liveness` None = 不观测
/// (测试/CLI);channel_start 接线层传入并把同一 tracker 存进
/// RuntimeHandle,channel_status 据此输出 last_frame_at /
/// last_inbound_at。
pub async fn run_slack_bot_live(
    cfg: SlackConfig,
    inbound_tx: mpsc::UnboundedSender<WsInbound>,
    shutdown: watch::Receiver<bool>,
    last_error: super::ConnErrorSlot,
    liveness: Option<LivenessTracker>,
) -> Result<(), String> {
    // 连接成功清错误的闭包,一次构建全程复用(重连循环每轮复用同一槽)。
    let on_connected: Option<std::sync::Arc<dyn Fn() + Send + Sync>> =
        last_error.as_ref().map(|slot| {
            let slot = slot.clone();
            std::sync::Arc::new(move || {
                super::clear_conn_error(&Some(slot.clone()));
            }) as std::sync::Arc<dyn Fn() + Send + Sync>
        });
    // async closure 借捕获跨 await 会触发 "Send is not general enough"
    // (feishu.rs 2026-09-01 同款教训):普通 FnMut,每轮把 clone 移进
    // Box::pin 的 async 块,产出的 future 是 'static + Send。
    let connect = move |sd: watch::Receiver<bool>| {
        let cfg = cfg.clone();
        let inbound_tx = inbound_tx.clone();
        let on_connected = on_connected.clone();
        let liveness = liveness.clone();
        Box::pin(async move {
            // 每轮按当前代理代次重建 REST client:代理不可用 → Err,
            // 由 reconnect_loop 退避重试(fail closed,绝不静默直连)。
            run_slack_connection(
                &cfg,
                &build_slack_http,
                inbound_tx,
                sd,
                on_connected.as_deref(),
                liveness.as_ref(),
            )
            .await
        }) as super::ConnectFut
    };
    super::reconnect_loop("slack", shutdown, last_error, connect).await
}

#[cfg(test)]
mod tests {
    use super::super::outbound::{OutboundUpdate, TaggedUpdate};
    use super::*;
    use crate::llm::locale::Locale;
    use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // REST/WS夹具会经过生产代理运行态,必须在整条用例持guard。
    // 构造器内短暂stability等待不能隔离等待结束后的并行代理变更。
    fn test_transport(base_url: &str) -> SlackTransport {
        SlackTransport::new(&SlackConfig {
            bot_token: "xoxb-test".into(),
            app_token: "xapp-test".into(),
            base_url: Some(base_url.into()),
            locale: Locale::ZhCn,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn start_posts_placeholder_and_registers_generation() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .and(body_partial_json(serde_json::json!({"channel": "C1"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 3,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        // 代次不符的 Delta 静默忽略(不发任何请求)
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 2,
                update: OutboundUpdate::Delta("旧".into()),
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn delta_updates_registered_message() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .and(body_partial_json(
                serde_json::json!({"channel": "C1", "ts": "111.222", "text": "累计文本"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Delta("累计文本".into()),
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn finish_over_4000_chars_chunks_into_followup_posts() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .expect(3)
            .mount(&server)
            .await; // Start 占位 1 次 + 续段 2 次
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await; // 首段 update
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        let long = "字".repeat(9000);
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Finish(long),
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn grant_request_posts_block_kit_buttons() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .and(body_partial_json(serde_json::json!({
                "channel": "C1",
                "blocks": [{ "type": "section" }, { "type": "actions" }]
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "333.444"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::GrantRequest {
                    title: "授权请求".into(),
                    detail: "terminal_write → tab9".into(),
                    fingerprint: r#"{"t":"tw","tab":"tab9","agent":"kimi-code","pid":42}"#.into(),
                },
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn resolve_card_action_replaces_blocks_with_resolved_text() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .and(body_partial_json(serde_json::json!({
                "channel": "C1", "ts": "333.444", "text": "✅ 已批准", "blocks": []
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.resolve_card_action("C1", "333.444", "✅ 已批准")
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn api_logical_error_ok_false_is_err() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": false, "error": "channel_not_found"})),
            )
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        let err = t.push_text("C1", "hi").await.unwrap_err();
        assert!(err.contains("channel_not_found"));
    }

    #[tokio::test]
    async fn rate_limit_429_retries_once_after_retry_after() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        // 第一次 429(Retry-After: 0),第二次 200 —— up_to_n_times(1) 让首个
        // mock 命中一次后退出匹配,后续请求落到后面的 200 mock。
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "1.1"})),
            )
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.push_text("C1", "hi").await.unwrap();
    }

    /// Interrupted:半截正文收尾成「正文 + (已中断)」并清掉上下文;
    /// 终态文本经 chat.update 落在 Start 占位消息上。
    #[tokio::test]
    async fn interrupted_marks_placeholder_and_clears_context() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .and(body_partial_json(
                serde_json::json!({"channel": "C1", "ts": "111.222", "text": "半截回答\n(已中断)"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Interrupted("半截回答".into()),
            },
        )
        .await
        .unwrap();
        // 上下文已清:代次相符的迟到 Delta 也静默忽略,不再有请求。
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Delta("迟到".into()),
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    #[test]
    fn dispatch_message_event_maps_to_inbound_message() {
        let out = dispatch_envelope(include_str!("testdata/slack_message_event.json"), "UBOT");
        assert_eq!(out.ack_id.as_deref(), Some("env-msg-1"));
        let SlackDispatch::Inbound(WsInbound::Message(m)) = out.dispatch else {
            panic!()
        };
        assert!(matches!(m.kind, ChannelKind::Slack));
        assert_eq!(m.chat_id, "C123");
        assert_eq!(m.sender, "U456");
        assert_eq!(m.text, "帮我看看终端里卡在哪");
        assert_eq!(m.msg_id, "cmid-1"); // client_msg_id 优先,缺失回退 ts
    }

    #[test]
    fn dispatch_block_actions_maps_to_card_action() {
        let out = dispatch_envelope(include_str!("testdata/slack_block_actions.json"), "UBOT");
        assert_eq!(out.ack_id.as_deref(), Some("env-act-1"));
        let SlackDispatch::Inbound(WsInbound::Card(c)) = out.dispatch else {
            panic!()
        };
        assert_eq!(c.operator_open_id, "U456");
        assert!(c.fingerprint.contains(r#""d":"allow""#));
        // token 恒为 None:envelope_id 每次交互投递换新,不能当去重 key
        // (双击穿透);路由方回退 (message.ts, fingerprint) 复合去重。
        assert_eq!(c.token, None);
        assert_eq!(c.open_message_id.as_deref(), Some("1758300000.000200"));
        assert_eq!(c.open_chat_id.as_deref(), Some("C123"));
    }

    /// 双击/重投去重回归:两个 envelope_id 不同、message.ts 与按钮
    /// value 相同的 block_actions 回调,dedup 复合 key 必须一致
    /// (CardActionDedup::key_for 在 src-tauri channel_tauri.rs,token
    /// 为 None 时走 (open_message_id, fingerprint) 复合 —— 这里锁的
    /// 是「Slack 侧绝不把 envelope_id 塞进 token」这个前提)。
    #[test]
    fn block_actions_double_click_yields_same_dedup_key_material() {
        let frame = |env: &str| {
            format!(
                r#"{{"envelope_id":"{env}","type":"interactive","payload":{{"type":"block_actions","user":{{"id":"U1"}},"channel":{{"id":"C1"}},"message":{{"ts":"123.456"}},"actions":[{{"value":"{{\"k\":\"tw\",\"d\":\"allow\"}}"}}]}}}}"#
            )
        };
        let key_material = |text: String| {
            let SlackDispatch::Inbound(WsInbound::Card(c)) =
                dispatch_envelope(&text, "UBOT").dispatch
            else {
                panic!()
            };
            (c.token, c.open_message_id, c.fingerprint)
        };
        assert_eq!(key_material(frame("env-a")), key_material(frame("env-b")));
    }

    #[test]
    fn dispatch_ignores_bot_echo_and_subtypes() {
        for frame in [
            // bot_message subtype(别的 bot 发的)
            r#"{"envelope_id":"e1","type":"events_api","payload":{"event":{"type":"message","subtype":"bot_message","bot_id":"B1","channel":"C1","text":"x","ts":"1"}}}"#,
            // 自己发的(user == bot_user_id)
            r#"{"envelope_id":"e2","type":"events_api","payload":{"event":{"type":"message","channel":"C1","user":"UBOT","text":"x","ts":"1"}}}"#,
            // message_changed 编辑事件
            r#"{"envelope_id":"e3","type":"events_api","payload":{"event":{"type":"message","subtype":"message_changed","channel":"C1","ts":"1"}}}"#,
            // hello 控制帧
            r#"{"type":"hello"}"#,
        ] {
            let out = dispatch_envelope(frame, "UBOT");
            assert!(matches!(out.dispatch, SlackDispatch::Ignore), "{frame}");
        }
    }

    /// Task 5(Task 3 评审遗留):内容型 subtype —— file_share(event 带
    /// files 字段且无可用 text)产出 WsInbound::Unsupported,接线层
    /// dispatch_unsupported 走准入 + 冷却 + 回提示(渠道无关)。
    #[test]
    fn dispatch_file_share_maps_to_unsupported() {
        let out = dispatch_envelope(include_str!("testdata/slack_file_share_event.json"), "UBOT");
        assert_eq!(out.ack_id.as_deref(), Some("env-file-1"));
        let SlackDispatch::Inbound(WsInbound::Unsupported(u)) = out.dispatch else {
            panic!("file_share 必须以 Unsupported 入站")
        };
        assert!(matches!(u.kind, ChannelKind::Slack));
        assert_eq!(u.chat_id, "C123");
        assert_eq!(u.sender, "U456");
        assert_eq!(u.msg_type, "file_share");
        assert_eq!(u.msg_id, "1758300001.000300"); // 无 client_msg_id,回退 ts
    }

    /// 分流边界:控制型 subtype 维持 Ignore;file_share 带 comment
    /// (有可提取 text)也维持 Ignore —— v1 只收无 subtype 的纯文本
    /// 消息,带附件消息统一走「不支持类型」提示,绝不静默吞掉。
    #[test]
    fn dispatch_subtype_without_rich_content_stays_ignore() {
        for frame in [
            // message_deleted:无 files/attachments,控制型 → Ignore
            r#"{"envelope_id":"e1","type":"events_api","payload":{"event":{"type":"message","subtype":"message_deleted","channel":"C1","user":"U9","ts":"1"}}}"#,
            // thread_broadcast:控制型(有 text 也忽略)
            r#"{"envelope_id":"e2","type":"events_api","payload":{"event":{"type":"message","subtype":"thread_broadcast","channel":"C1","user":"U9","text":"广播","ts":"1"}}}"#,
            // file_share 带 comment(text 非空):不产 Unsupported,维持 Ignore
            r#"{"envelope_id":"e3","type":"events_api","payload":{"event":{"type":"message","subtype":"file_share","channel":"C1","user":"U9","text":"看这个日志","files":[{"id":"F1"}],"ts":"1"}}}"#,
            // 自己发的文件(回声):即使带 files 也必须 Ignore(回声过滤优先)
            r#"{"envelope_id":"e4","type":"events_api","payload":{"event":{"type":"message","subtype":"file_share","channel":"C1","user":"UBOT","files":[{"id":"F1"}],"ts":"1"}}}"#,
        ] {
            let out = dispatch_envelope(frame, "UBOT");
            assert!(matches!(out.dispatch, SlackDispatch::Ignore), "{frame}");
        }
    }

    #[test]
    fn dispatch_disconnect_requests_reconnect() {
        let out = dispatch_envelope(
            r#"{"envelope_id":"e9","type":"disconnect","reason":"link_disabled"}"#,
            "UBOT",
        );
        assert!(matches!(out.dispatch, SlackDispatch::Reconnect));
    }

    #[test]
    fn dispatch_malformed_frame_is_ignore_not_panic() {
        for bad in [
            "",
            "not json",
            r#"{"type":"events_api"}"#,
            r#"{"envelope_id":1}"#,
        ] {
            assert!(matches!(
                dispatch_envelope(bad, "UBOT").dispatch,
                SlackDispatch::Ignore
            ));
        }
    }

    #[test]
    fn grant_button_value_embeds_decision() {
        let v = grant_button_value(r#"{"t":"tw","tab":"t1","agent":"a","pid":7}"#, "allow");
        assert_eq!(
            v,
            r#"{"t":"tw","tab":"t1","agent":"a","pid":7,"d":"allow"}"#
        );
        // 指纹不是 JSON 时以空对象为底(回调侧 parse_grant_decision fail closed 拒收)
        assert_eq!(grant_button_value("junk", "deny"), r#"{"d":"deny"}"#);
    }

    // ── review fix 回归测试(C1/I1/I2/I3,2026-09-20)──

    /// C1:Delta 是**增量**(outbound.rs 契约「按序拼接即为已推送前缀」),
    /// 必须累计 —— 两条 Delta 后消息文本是「第一段第二段」,不是只留
    /// 最新一片。
    #[tokio::test]
    async fn two_deltas_accumulate_into_full_text() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        // 先挂「累计全文」mock:挂载顺序即匹配优先级,第二条 Delta 的
        // update 落这里;第一条的中间态 update 落后面的通用 mock。
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .and(body_partial_json(
                serde_json::json!({"channel": "C1", "ts": "111.222", "text": "第一段第二段"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .and(body_partial_json(
                serde_json::json!({"channel": "C1", "ts": "111.222", "text": "第一段"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Delta("第一段".into()),
            },
        )
        .await
        .unwrap();
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Delta("第二段".into()),
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    /// I1:GrantRequest.title 是裸类型码("tw"/"ce",events_sink 实发),
    /// locale 标题文案由渲染层映射(对齐 feishu grant_title)—— 用户
    /// 绝不应看到字面 `*tw*`。
    #[tokio::test]
    async fn grant_request_maps_type_code_to_localized_title() {
        let _proxy = ProxyRuntimeTestGuard::new();
        // zh:"tw" → 「terminal_write 授权请求」
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .and(body_partial_json(serde_json::json!({
                "channel": "C1",
                "text": "terminal_write 授权请求\ntab=tab9",
                "blocks": [
                    { "type": "section", "text": { "type": "mrkdwn",
                        "text": "*terminal_write 授权请求*\ntab=tab9" } },
                    { "type": "actions" }
                ]
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "1.1"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::GrantRequest {
                    title: "tw".into(),
                    detail: "tab=tab9".into(),
                    fingerprint: r#"{"t":"tw"}"#.into(),
                },
            },
        )
        .await
        .unwrap();
        server.verify().await;

        // en:"ce" → "agent_config edit authorization"
        let server_en = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .and(body_partial_json(serde_json::json!({
                "blocks": [
                    { "type": "section", "text": { "type": "mrkdwn",
                        "text": "*agent_config edit authorization*\npath=x" } },
                    { "type": "actions" }
                ]
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "1.1"})),
            )
            .expect(1)
            .mount(&server_en)
            .await;
        let t_en = SlackTransport::new(&SlackConfig {
            bot_token: "xoxb-test".into(),
            app_token: "xapp-test".into(),
            base_url: Some(server_en.uri()),
            locale: Locale::En,
        })
        .unwrap();
        t_en.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::GrantRequest {
                    title: "ce".into(),
                    detail: "path=x".into(),
                    fingerprint: r#"{"t":"ce"}"#.into(),
                },
            },
        )
        .await
        .unwrap();
        server_en.verify().await;
    }

    /// I2:空 Finish(LLM 回合零产出,events_sink 实发 Finish(""))
    /// 必须把占位消息 update 成收尾说明 —— 不留永久「思考中…」死消息
    /// (对齐飞书 2026-09-05 empty_reply_note 修复)。
    #[tokio::test]
    async fn empty_finish_closes_placeholder_with_note() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .expect(1) // 只有 Start 占位;空 Finish 不再 postMessage 续段
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .and(body_partial_json(
                serde_json::json!({"channel": "C1", "ts": "111.222", "text": "(本次回复为空)"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Finish(String::new()),
            },
        )
        .await
        .unwrap();
        server.verify().await;
    }

    /// I3:流式正文超软上限(SLACK_STREAM_BODY_LIMIT)即截断 + 尾部标注
    /// (双语),后续增量不再上屏;截断记一次性 app_log(log_channel_warn)。
    /// 没有这层保护时,长 turn 中途超平台单消息上限后每次 chat.update
    /// 都被拒、消息冻结在半途(飞书 2026-09-05 同因修复)。
    // 截断落 app_log(写 ~/.kaya/logs),重定向 HOME;HOME_ENV_LOCK
    // 跨 await 持有是刻意的:串行化 process-global 的 set_var。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn delta_beyond_limit_truncates_with_tail_note() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat.postMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "111.222"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = RecordText(bodies.clone());
        Mock::given(method("POST"))
            .and(path("/api/chat.update"))
            .respond_with(recorder)
            .expect(2)
            .mount(&server)
            .await;
        let t = test_transport(&server.uri());
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Start,
            },
        )
        .await
        .unwrap();
        let big = "字".repeat(SLACK_STREAM_BODY_LIMIT + 500);
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Delta(big),
            },
        )
        .await
        .unwrap();
        // 截断后再来的增量不再上屏(内容保持截断态,Finish 才发完整分片)。
        t.send_update(
            "C1",
            &TaggedUpdate {
                generation: 1,
                update: OutboundUpdate::Delta("后续增量".into()),
            },
        )
        .await
        .unwrap();
        server.verify().await;

        let bodies = bodies.lock().unwrap();
        for (i, body) in bodies.iter().enumerate() {
            let v: Value = serde_json::from_str(body).unwrap();
            let text = v.get("text").and_then(Value::as_str).unwrap_or("");
            assert!(
                text.contains("内容过长已截断"),
                "第{i}次 update 必须带截断标注: {text}"
            );
            assert!(
                text.chars().count() <= SLACK_TEXT_LIMIT,
                "第{i}次 update 文本超平台单消息上限: {}",
                text.chars().count()
            );
            assert!(!text.contains("后续增量"), "截断后增量不得上屏: {text}");
        }
        drop(bodies);
        // 一次性截断 app_log 已落盘(重定向后的 tempdir HOME)。
        assert!(
            home.app_log_content().contains("slack_stream_truncated"),
            "截断必须记 app_log"
        );
    }

    /// chat.update 请求体录制器(I3 截断测试断言文本长度/标注用,
    /// 对齐 feishu RecordPatch 先例)。
    struct RecordText(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl wiremock::Respond for RecordText {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&req.body).into_owned());
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true}))
        }
    }

    /// HOME 重定向守卫(I3 截断测试的 app_log 落盘断言用,对齐 feishu
    /// TestHomeGuard 先例:Windows 上 get_home_dir 是 USERPROFILE 优先,双钉)。
    struct TestHomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl TestHomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-slack-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("HOME", &tmp);
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }

        /// 经统一入口读当前测试 HOME 分区的 app_log 内容。
        fn app_log_content(&self) -> String {
            let dir = crate::app_log::io::app_log_dir();
            std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                        .collect::<String>()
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

    // ── Task 5:Socket Mode 连接层(auth.test → connections.open → WS)──

    const RECV_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    fn conn_test_config(base_url: String) -> SlackConfig {
        SlackConfig {
            bot_token: "xoxb-test".into(),
            app_token: "xapp-test".into(),
            base_url: Some(base_url),
            locale: Locale::ZhCn,
        }
    }

    /// 连接层测试的 HTTP 侧公共脚手架:wiremock 出 auth.test(取
    /// bot user_id)+ apps.connections.open(url 指向 fake WS)。
    async fn mock_slack_http(ws_url: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth.test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "user_id": "UBOT"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/apps.connections.open"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer xapp-test",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "url": ws_url})),
            )
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// fake Slack Socket Mode 服务端(对齐 wecom.rs 测试的
    /// spawn_fake_server 模式):接受一条 WS 连接;客户端文本帧(ack)
    /// 进 `received`,测试经 `outbox` 下发 envelope 文本帧。outbox
    /// 由测试持有期间连接保持静默可用(看门狗测试);测试收尾 drop
    /// outbox → 服务端 task 退出。
    struct FakeSlackWs {
        url: String,
        received: mpsc::UnboundedReceiver<String>,
        outbox: mpsc::UnboundedSender<String>,
    }

    async fn spawn_fake_slack_ws() -> FakeSlackWs {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (recv_tx, received) = mpsc::unbounded_channel::<String>();
        let (outbox, mut outbox_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message as M;
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            let (mut sink, mut stream) = ws.split();
            loop {
                tokio::select! {
                    frame = stream.next() => match frame {
                        Some(Ok(M::Text(t))) => {
                            if recv_tx.send(t.to_string()).is_err() {
                                return;
                            }
                        }
                        Some(Ok(_)) => {} // ping/pong 等控制帧忽略
                        Some(Err(_)) | None => return,
                    },
                    out = outbox_rx.recv() => match out {
                        Some(t) => {
                            if sink.send(M::Text(t.into())).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    },
                }
            }
        });
        FakeSlackWs {
            url: format!("ws://{addr}/link/"),
            received,
            outbox,
        }
    }

    /// brief Step 1:apps.connections.open 用 app-level token 的 Bearer
    /// 头,响应取 url 换 WSS 地址。
    #[tokio::test]
    async fn connections_open_uses_app_token_bearer() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/apps.connections.open"))
            .and(wiremock::matchers::header("authorization", "Bearer xapp-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"ok": true, "url": "wss://wss-primary.slack.com/link/?ticket=x"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let v = slack_api(
            &|| Ok(http.clone()),
            &server.uri(),
            "xapp-test",
            "apps.connections.open",
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(v["url"], "wss://wss-primary.slack.com/link/?ticket=x");
    }

    /// auth.test 拿 bot 自己的 user_id(回声过滤用)。
    #[tokio::test]
    async fn auth_test_returns_bot_user_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth.test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "user_id": "UBOT"})),
            )
            .mount(&server)
            .await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let uid = fetch_bot_user_id(&|| Ok(http.clone()), &server.uri(), "xoxb-test")
            .await
            .unwrap();
        assert_eq!(uid, "UBOT");
    }

    /// auth.test 缺 user_id 是硬失败 —— 拿不到回声过滤标识就绝不进
    /// WS 阶段(否则把自己发的消息再喂回 agent loop)。
    #[tokio::test]
    async fn auth_test_missing_user_id_is_hard_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth.test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = fetch_bot_user_id(&|| Ok(http.clone()), &server.uri(), "xoxb-test")
            .await
            .unwrap_err();
        assert!(err.contains("user_id"), "{err}");
    }

    /// auth.test 逻辑失败(invalid_auth 等凭证错误)直接 Err 上抛,
    /// 不进入 WS 阶段(由外层 reconnect_loop 退避重连)。
    #[tokio::test]
    async fn connection_auth_test_failure_aborts_before_ws() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let ws = spawn_fake_slack_ws().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth.test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": false, "error": "invalid_auth"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let cfg = conn_test_config(server.uri());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (_sd_tx, sd_rx) = watch::channel(false);
        let err = run_slack_connection(&cfg, &|| Ok(http.clone()), tx, sd_rx, None, None)
            .await
            .unwrap_err();
        assert!(err.contains("invalid_auth"), "{err}");
        server.verify().await;
        drop(ws);
    }

    /// WS 全链路:消息 envelope 路由进 inbound_tx + envelope_id ack
    /// 回帧 + liveness 打点;shutdown 优雅退出返回 Ok。
    #[tokio::test]
    async fn connection_full_link_acks_and_routes_message() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let ws = spawn_fake_slack_ws().await;
        let server = mock_slack_http(&ws.url).await;
        let cfg = conn_test_config(server.uri());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<WsInbound>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let tracker = LivenessTracker::new();
        let mut received = ws.received;
        let http_factory = || Ok(http.clone());
        let client = run_slack_connection(&cfg, &http_factory, tx, sd_rx, None, Some(&tracker));
        let driver = async {
            ws.outbox
                .send(include_str!("testdata/slack_message_event.json").to_owned())
                .unwrap();
            let inbound = tokio::time::timeout(RECV_TIMEOUT, rx.recv())
                .await
                .expect("inbound 超时")
                .expect("inbound 通道关闭");
            let WsInbound::Message(m) = inbound else {
                panic!("消息事件必须走 Message 分支")
            };
            assert_eq!(m.chat_id, "C123");
            assert_eq!(m.sender, "U456");
            assert_eq!(m.text, "帮我看看终端里卡在哪");
            // Socket Mode 每帧必须 ack(envelope_id 回显)。
            let ack = tokio::time::timeout(RECV_TIMEOUT, received.recv())
                .await
                .expect("ack 超时")
                .expect("服务端通道关闭");
            let v: Value = serde_json::from_str(&ack).unwrap();
            assert_eq!(v["envelope_id"], "env-msg-1");
            // 接收侧活性打点(帧 + 入站两枚时间戳)。
            let snap = tracker.snapshot();
            assert!(snap.last_frame_at > 0, "帧打点");
            assert!(snap.last_inbound_at > 0, "入站打点");
            sd_tx.send(true).unwrap();
        };
        let (res, ()) = tokio::join!(client, driver);
        assert_eq!(res, Ok(()), "优雅 shutdown 必须返回 Ok");
        server.verify().await;
    }

    /// disconnect 控制帧(link_disabled 等)→ Err 上抛,外层
    /// reconnect_loop 立即退避重连(不等看门狗)。
    #[tokio::test]
    async fn connection_disconnect_frame_returns_reconnect_error() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let ws = spawn_fake_slack_ws().await;
        let server = mock_slack_http(&ws.url).await;
        let cfg = conn_test_config(server.uri());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (_sd_tx, sd_rx) = watch::channel(false);
        ws.outbox
            .send(r#"{"envelope_id":"e9","type":"disconnect","reason":"link_disabled"}"#.to_owned())
            .unwrap();
        let res = tokio::time::timeout(
            RECV_TIMEOUT,
            run_slack_connection(&cfg, &|| Ok(http.clone()), tx, sd_rx, None, None),
        )
        .await
        .expect("看门狗前必须返回");
        let err = res.unwrap_err();
        assert!(err.contains("disconnect"), "{err}");
    }

    /// 帧看门狗(注入短超时):连接活着但平台不下发任何帧 → 判死 Err,
    /// 外层重连(对齐 feishu HEARTBEAT_TIMEOUT 语义)。
    #[tokio::test]
    async fn connection_watchdog_kills_silent_connection() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let ws = spawn_fake_slack_ws().await;
        let server = mock_slack_http(&ws.url).await;
        let cfg = conn_test_config(server.uri());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (_sd_tx, sd_rx) = watch::channel(false);
        let res = tokio::time::timeout(
            RECV_TIMEOUT,
            run_slack_connection_inner(
                &cfg,
                &|| Ok(http.clone()),
                tx,
                sd_rx,
                None,
                None,
                std::time::Duration::from_millis(300),
            ),
        )
        .await
        .expect("注入的短看门狗必须触发");
        let err = res.unwrap_err();
        assert!(err.contains("看门狗"), "{err}");
        drop(ws);
    }

    /// run_slack_bot_live 接线:连接建立后经 on_connected 清掉
    /// last_error 共享槽(channel_status 恢复 None);shutdown 优雅
    /// 退出返回 Ok(reconnect_loop R2 W2:不睡退避)。
    #[tokio::test]
    async fn bot_live_clears_error_slot_and_exits_on_shutdown() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let ws = spawn_fake_slack_ws().await;
        let server = mock_slack_http(&ws.url).await;
        let cfg = conn_test_config(server.uri());
        let slot: std::sync::Arc<parking_lot::Mutex<Option<String>>> = Default::default();
        *slot.lock() = Some("上一次连接错误".to_owned());
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let bot = run_slack_bot_live(cfg, tx, sd_rx, Some(slot.clone()), None);
        let driver = async {
            tokio::time::timeout(RECV_TIMEOUT, async {
                while slot.lock().is_some() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("连接建立后必须清掉错误槽");
            sd_tx.send(true).unwrap();
        };
        let (res, ()) = tokio::join!(bot, driver);
        assert!(res.is_ok(), "{res:?}");
        server.verify().await;
        drop(ws);
    }

    // ── Task 11:WSS 升级统一走应用级代理 ─────────────────────────────

    async fn wait_for(mut cond: impl FnMut() -> bool, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "等待 {what} 超时");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// ① REST 出口按代理代次重建(切到 B 后的下一轮 auth.test /
    /// connections.open 经 B);② WSS 升级经代理隧道;③ 代次变化后
    /// 既有 reconnect_loop 只重连一次,不重复触发。
    #[tokio::test]
    async fn bot_live_rebuilds_rest_client_and_reconnects_once_on_generation_change() {
        use crate::net::proxy::{install, ProxyProtocol};
        use crate::net::proxy_test_support::{
            resolved, spawn_http_proxy, spawn_ws_target, ProxyAuth, ProxyRuntimeTestGuard,
            WsTargetBehavior,
        };

        let _guard = ProxyRuntimeTestGuard::new();
        let _trust = crate::net::proxy_ws::trust_test_certificate();
        let mut proxy_a = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut proxy_b = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy_a.addr.port()));

        let mut target = spawn_ws_target(
            Some(crate::net::proxy_test_support::test_certificate()),
            WsTargetBehavior::Silence,
        )
        .await;
        let target_port = target.addr.port();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth.test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(serde_json::json!({"ok": true, "user_id": "UBOT"})),
            )
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/apps.connections.open"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(serde_json::json!({
                        "ok": true,
                        "url": format!("wss://target.test:{target_port}/socket?ticket=abc&app=1"),
                    })),
            )
            .expect(2)
            .mount(&server)
            .await;

        // REST 走非回环域名 → 由录制代理转发(回环会被隐式 bypass)。
        let cfg = conn_test_config(format!("http://api.slack.test:{}", server.address().port()));
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let bot = run_slack_bot_live(cfg, tx, sd_rx, None, None);
        let driver = async {
            wait_for(
                || target.active.load(std::sync::atomic::Ordering::SeqCst) == 1,
                "首条 WSS 连接",
            )
            .await;
            wait_for(
                || proxy_a.hits.load(std::sync::atomic::Ordering::SeqCst) >= 3,
                "首轮 REST + CONNECT 经代理 A",
            )
            .await;
            install(resolved(ProxyProtocol::Http, proxy_b.addr.port()));
            wait_for(
                || target.hits.load(std::sync::atomic::Ordering::SeqCst) == 2,
                "代理变更后重连",
            )
            .await;
            wait_for(
                || proxy_b.hits.load(std::sync::atomic::Ordering::SeqCst) >= 3,
                "第二轮 REST + CONNECT 经代理 B",
            )
            .await;
            // 只应重连一次:再等一段时间不得出现第三条连接。
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert_eq!(
                target.hits.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "代理代次变化只允许触发一次重连"
            );
            sd_tx.send(true).unwrap();
        };
        let (res, ()) = tokio::join!(bot, driver);
        assert!(res.is_ok(), "shutdown 后 supervisor 应优雅退出:{res:?}");

        // WSS 握手路径/query/headers 原样保留。
        let mut first = target.request();
        let mut second = target.request();
        if !first.starts_with("GET ") {
            std::mem::swap(&mut first, &mut second);
        }
        for request in [&first, &second] {
            assert!(
                request.starts_with("GET /socket?ticket=abc&app=1"),
                "路径/query 被改写:{request}"
            );
            assert!(
                request.contains(&format!("\nhost: target.test:{target_port}")),
                "Host 头被改写:{request}"
            );
            assert!(
                request.contains("\nupgrade: websocket"),
                "Upgrade 头缺失:{request}"
            );
        }

        // 代理 A/B 各收到两条 REST(absolute-form)+ 一条 CONNECT。
        let mut a_requests = vec![proxy_a.request(), proxy_a.request(), proxy_a.request()];
        let mut a_has_connect = false;
        let mut a_has_auth = false;
        let mut a_has_open = false;
        for head in a_requests.drain(..) {
            a_has_connect |=
                head.starts_with(&format!("CONNECT target.test:{target_port} HTTP/1.1"));
            a_has_auth |= head.starts_with(&format!(
                "POST http://api.slack.test:{}/api/auth.test HTTP/1.1",
                server.address().port()
            ));
            a_has_open |= head.starts_with(&format!(
                "POST http://api.slack.test:{}/api/apps.connections.open HTTP/1.1",
                server.address().port()
            ));
        }
        assert!(
            a_has_connect && a_has_auth && a_has_open,
            "首轮 REST/CONNECT 未全部经过代理 A"
        );

        let mut b_requests = vec![proxy_b.request(), proxy_b.request(), proxy_b.request()];
        let mut b_has_connect = false;
        let mut b_has_auth = false;
        let mut b_has_open = false;
        for head in b_requests.drain(..) {
            b_has_connect |=
                head.starts_with(&format!("CONNECT target.test:{target_port} HTTP/1.1"));
            b_has_auth |= head.starts_with(&format!(
                "POST http://api.slack.test:{}/api/auth.test HTTP/1.1",
                server.address().port()
            ));
            b_has_open |= head.starts_with(&format!(
                "POST http://api.slack.test:{}/api/apps.connections.open HTTP/1.1",
                server.address().port()
            ));
        }
        assert!(
            b_has_connect && b_has_auth && b_has_open,
            "代理切换后 REST/CONNECT 未全部经过代理 B"
        );
        server.verify().await;
    }

    /// 代理不可用:WSS 升级 fail closed(固定用户文案,不含目标),
    /// 绝不直连;supervisor 持续重试不 panic,shutdown 后收敛。
    #[tokio::test]
    async fn connection_fails_closed_when_proxy_unavailable() {
        use crate::net::proxy_test_support::{
            spawn_ws_target, ProxyRuntimeTestGuard, WsTargetBehavior,
        };
        use std::sync::atomic::Ordering;

        let _guard = ProxyRuntimeTestGuard::new();
        let _trust = crate::net::proxy_ws::trust_test_certificate();
        crate::net::proxy::install_unavailable(
            "/Users/secret/Library/Application Support/kaya/config.toml denied".into(),
        );
        let target = spawn_ws_target(
            Some(crate::net::proxy_test_support::test_certificate()),
            WsTargetBehavior::Silence,
        )
        .await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth.test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(serde_json::json!({"ok": true, "user_id": "UBOT"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/apps.connections.open"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(serde_json::json!({
                        "ok": true,
                        "url": format!("wss://target.test:{}/socket", target.addr.port()),
                    })),
            )
            .mount(&server)
            .await;

        // 测试注入的 REST client 直连本地 wiremock;WS 连接器仍必须
        // fail closed(不会因 REST 能直连而回落直连目标)。
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let cfg = conn_test_config(server.uri());
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (_sd_tx, sd_rx) = watch::channel(false);
        let error = run_slack_connection(&cfg, &|| Ok(http.clone()), tx, sd_rx, None, None)
            .await
            .unwrap_err();
        assert!(
            error.contains(crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE),
            "代理不可用必须 fail closed:{error}"
        );
        assert!(!error.contains("/Users/secret"), "配置路径泄漏:{error}");
        assert!(!error.contains("target.test"), "目标泄漏:{error}");
        assert_eq!(
            target.hits.load(Ordering::SeqCst),
            0,
            "代理不可用时绝不能直连目标"
        );

        // supervisor:每轮 client 构造失败 → 退避重试,不 panic。
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let bot = run_slack_bot_live(cfg, tx, sd_rx, None, None);
        let driver = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(
                target.hits.load(Ordering::SeqCst),
                0,
                "重试期间也不得直连目标"
            );
            sd_tx.send(true).unwrap();
        };
        let (res, ()) = tokio::join!(bot, driver);
        assert!(res.is_ok(), "shutdown 后 supervisor 应优雅退出:{res:?}");
    }
}

#[cfg(test)]
#[path = "slack_proxy_wait_tests.rs"]
mod proxy_wait_tests;
