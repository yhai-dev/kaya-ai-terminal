//! 企业微信「智能机器人」WebSocket 长连接客户端(Task 5)。
//!
//! 协议出处:企微官方文档 developer.work.weixin.qq.com/path/101463
//! (智能机器人 WS 回调 / 流式回复协议),本模块依赖的关键事实:
//!
//! - 连接 `wss://openws.work.weixin.qq.com`,连接后发订阅帧
//!   `aibot_subscribe`(bot_id + secret),响应 errcode==0 才算成功;
//!   服务端有频率保护,**不要循环重发订阅** —— 重连节奏由外层指数退避控制。
//! - 收消息帧 `aibot_msg_callback`:单聊取 `from.userid` 作 chat_id,
//!   群聊取 `chatid`;v1 只处理 `msgtype=="text"`,且要去掉开头
//!   @机器人名前缀。
//! - 回复帧 `aibot_respond_msg`:`headers.req_id` **透传回调帧的 req_id**,
//!   body 用 `msgtype:"stream"`:`stream.id` 自生成、同 id 重复推送即刷新,
//!   `finish:true` 结束(10 分钟内必须 finish)。
//! - 心跳:30s 一条 `{"cmd":"ping"}`,服务端回 pong(errcode 0)。
//! - 单机器人同时只允许一条长连接,新连踢旧连 —— 重连前必须确保旧
//!   socket 已关,否则会自己把自己踢下线。
//!
//! 本模块的连接级错误经返回值 / `send_update` 的 `Err` 上抛,由接线层
//! (Task 7)决定是否记录;消息级观测(2026-09-05 review:无回调时的
//! 主动推送失败)经 `super::log_channel_warn` 节流落 app_log —— 触及
//! 该路径的单测必须重定向 HOME(HOME_ENV_LOCK 先例)。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use uuid::Uuid;

use super::outbound::{ChannelTransport, OutboundUpdate, TaggedUpdate};
use super::{ChannelKind, InboundMessage};
use crate::llm::locale::Locale;

/// 官方长连接地址(spec 出处见模块注释)。
const OFFICIAL_WS_URL: &str = "wss://openws.work.weixin.qq.com";

/// 心跳间隔:30s 一条 ping(官方约定)。
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// 重连指数退避:1s 起步,30s 封顶。
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// WS 连接建立超时(final review F4):连接器内部虽有 10s 超时,外层
/// 再包一层保证对端半开(不回握手指)时不会无限挂起 —— shutdown 期间
/// 外层 select 等不到连接返回就无法收敛。10s 超时按连接失败处理,
/// 走既有退避重连路径。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 代理配置代次变化期间连接需要主动退出、交给外层退避重连的固定原因
/// (Task 11:复用既有单连接 supervisor,不新增第二套重连循环)。
pub(crate) const PROXY_CHANGED_REASON: &str = "wecom ws 代理配置已变更,重连";

/// 订阅 ack 等待上限:对端不回 ack 时不能永久挂死在
/// `wait_subscribe_ack` 上 —— 超时按订阅失败返回 Err,走外层
/// 退避重连(频率保护语义不变:仍是一次连接只发一次订阅帧)。
const SUBSCRIBE_ACK_TIMEOUT: Duration = Duration::from_secs(15);

/// 读存活看门狗:TCP 半开时 `stream.next()` 永久挂起而心跳照发
/// 成功,渠道假显「运行中」却永不重连。任何入站帧(pong 也算)
/// 都刷新存活时间,超过 3 个心跳周期无帧即判连接死亡,返回 Err
/// 走退避重连(feishu_ws.rs `HEARTBEAT_TIMEOUT` + `last_seen`
/// 同款模式)。
const READ_TIMEOUT: Duration = Duration::from_secs(HEARTBEAT_INTERVAL.as_secs() * 3);

/// 一条连接存活超过该时长才把退避重置回 1s —— 防止「秒断秒重连」
/// 场景下退避被无限重置(抖动保护)。
const CONNECTION_STABLE: Duration = Duration::from_secs(60);

/// 底层 WS 流类型(应用级代理连接器 `net::proxy_ws` 的统一流类型:
/// 直连 / HTTP(S) CONNECT / SOCKS5 都装箱成 `BoxedProxyStream`,
/// TLS 根证书由连接器内部处理)。
type WsStream = WebSocketStream<crate::net::proxy_ws::BoxedProxyStream>;
type WsSink = SplitSink<WsStream, Message>;
type WsRead = SplitStream<WsStream>;

/// 企微机器人连接配置。
///
/// - `bot_id` / `secret`:智能机器人的凭据(管理后台获取)。
/// - `ws_url`:**测试覆盖字段**。生产传 `None`(用官方地址);单测指向
///   本地 fake WS server。
#[derive(Clone, Debug)]
pub struct WecomConfig {
    pub bot_id: String,
    pub secret: String,
    pub ws_url: Option<String>,
}

/// chat_id → 当前回复上下文。req_id 来自最近一条回调帧(透传用),
/// stream_id 在 Start 时生成、Finish/Error 后清空,content 是已推送的
/// 累计全文(Delta 刷新语义要求每次推全量)。
#[derive(Default)]
struct ChatCtx {
    req_id: String,
    stream_id: Option<String>,
    content: String,
}

/// chats 表的值:回复上下文 + **当前 turn 代次**(final review F1)。
/// 代次 0 是保留初始态(回调帧刚登记 req_id、尚无活跃 turn),任何
/// 非 Start 更新都会被代次守卫拦下;Start 登记新代次后,只有携带同
/// 代次的更新才被放行 —— signal-prev 重叠期旧 turn 的残余更新不得
/// 写进新 turn 的流式上下文。
#[derive(Default)]
struct ChatEntry {
    generation: u64,
    ctx: ChatCtx,
}

/// 连接与 transport 共享的状态:sink 由连接循环在每次连上后原位替换,
/// chats 由读循环在收到回调时写入、transport 在出站时读取 —— 连接断了 /
/// 换了新连接,transport 无需重建。
#[derive(Default)]
pub struct WecomShared {
    sink: Mutex<Option<WsSink>>,
    chats: Mutex<HashMap<String, ChatEntry>>,
}

impl WecomShared {
    /// 经当前 sink 发一条文本帧。未连接 / 发送失败一律 `Err(String)`,
    /// 不 panic(writer 侧吞错继续)。
    async fn send_text(&self, text: String) -> Result<(), String> {
        let mut guard = self.sink.lock().await;
        match guard.as_mut() {
            Some(sink) => sink
                .send(Message::text(text))
                .await
                .map_err(|e| format!("wecom ws 发送失败: {e}")),
            None => Err("wecom ws 未连接".into()),
        }
    }

    /// 关闭并移除当前 sink(发 Close 帧尽力而为)。单连接约束:
    /// 重连前必调,避免旧 socket 未关被新连接踢掉后产生竞态。
    async fn close_sink(&self) {
        let mut guard = self.sink.lock().await;
        if let Some(mut sink) = guard.take() {
            let _ = sink.close().await;
        }
    }

    /// 代次守卫:仅当该 chat 存在回调登记的上下文且代次与当前一致时
    /// 放行,并在锁内执行 `f` 完成状态变更、返回要发送的帧。过期更新
    /// (signal-prev 重叠期旧 turn 的残余)返回 None,调用方静默忽略
    /// (final review F1)。
    async fn with_current_gen<R>(
        &self,
        chat_id: &str,
        generation: u64,
        f: impl FnOnce(&mut ChatCtx) -> R,
    ) -> Option<R> {
        let mut chats = self.chats.lock().await;
        let entry = chats.get_mut(chat_id)?;
        if entry.generation != generation {
            return None;
        }
        Some(f(&mut entry.ctx))
    }

    /// 测试注入点:跳过 Start 直接登记活跃代次(不产生出站帧),
    /// 供既有单测在守卫语义下复现「turn 已开始」的前置状态。
    #[cfg(test)]
    async fn set_generation(&self, chat_id: &str, generation: u64) {
        let mut chats = self.chats.lock().await;
        chats.entry(chat_id.to_string()).or_default().generation = generation;
    }
}

/// 创建共享状态。接线层(Task 7)用它同时构造 [`WecomTransport`]
/// 并喂给 [`run_wecom_bot_with_shared`]。
pub fn new_shared() -> Arc<WecomShared> {
    Arc::new(WecomShared::default())
}

/// 企微渠道的出站传输实现。内部只持有共享状态的句柄。
#[derive(Clone)]
pub struct WecomTransport {
    shared: Arc<WecomShared>,
    /// 出站文案语言(review Fix 2,2026-08-22):授权请求降级纯文本
    /// 的 zh/en,由接线层(channel_start)按 `args.locale` 解析传入
    /// —— 与 [`crate::channels::feishu::FeishuTransport`] 的 locale
    /// 字段同款先例。
    locale: Locale,
}

impl WecomTransport {
    pub fn new(shared: Arc<WecomShared>, locale: Locale) -> Self {
        Self { shared, locale }
    }

    /// Start:为该 chat 创建 stream 占位(finish=false、content 空),
    /// 并登记本轮 turn 的代次(无条件覆盖 —— 新 turn 接管后旧 turn
    /// 的后续更新全部被守卫拦下)。无回调登记(req_id 缺失)时报错。
    async fn start_stream(&self, chat_id: &str, generation: u64) -> Result<(), String> {
        let frame = {
            let mut chats = self.shared.chats.lock().await;
            let entry = chats
                .get_mut(chat_id)
                .ok_or_else(|| format!("wecom: chat {chat_id} 无活跃回调,无法回复"))?;
            entry.generation = generation;
            let ctx = &mut entry.ctx;
            if ctx.stream_id.is_none() {
                ctx.stream_id = Some(Uuid::new_v4().to_string());
            }
            ctx.content.clear();
            let (req_id, stream_id) = (
                ctx.req_id.clone(),
                ctx.stream_id.clone().unwrap_or_default(),
            );
            respond_frame(&req_id, &stream_id, false, "")
        };
        self.shared.send_text(frame).await
    }

    /// Delta:追加增量并以累计全文刷新同一 stream.id(代次不符则忽略)。
    async fn push_delta(&self, chat_id: &str, generation: u64, delta: &str) -> Result<(), String> {
        let frame = match self
            .shared
            .with_current_gen(chat_id, generation, |ctx| {
                ctx.content.push_str(delta);
                let stream_id = ctx
                    .stream_id
                    .get_or_insert_with(|| Uuid::new_v4().to_string())
                    .clone();
                respond_frame(&ctx.req_id, &stream_id, false, &ctx.content)
            })
            .await
        {
            // 过期 / 无活跃回调:直接忽略(writer 侧吞 Ok 继续)。
            None => return Ok(()),
            Some(frame) => frame,
        };
        self.shared.send_text(frame).await
    }

    /// Finish:以载荷(累计全文)为准推终态帧 finish=true,并结束
    /// 当前 stream(下次 Start 另起新 id)。代次不符的 Finish 直接忽略。
    async fn finish_stream(
        &self,
        chat_id: &str,
        generation: u64,
        full: &str,
    ) -> Result<(), String> {
        let frame = match self
            .shared
            .with_current_gen(chat_id, generation, |ctx| {
                let stream_id = ctx
                    .stream_id
                    .get_or_insert_with(|| Uuid::new_v4().to_string())
                    .clone();
                ctx.stream_id = None;
                ctx.content.clear();
                respond_frame(&ctx.req_id, &stream_id, true, full)
            })
            .await
        {
            None => return Ok(()),
            Some(frame) => frame,
        };
        self.shared.send_text(frame).await
    }

    /// Interrupted(full,2026-09-05 review):被打断的 turn 的收尾。
    /// 企微无卡片,语义与 feishu 对齐:有半截正文时附「(已中断)」
    /// 标记推 finish 帧;空载荷推 finish=true 的空内容帧 —— 把 Start
    /// 已发出的 stream 关掉(否则它在平台侧挂到 10 分钟超时),但不
    /// 产生用户可见噪音。代次不符(signal-prev 重叠期旧 turn 残余,
    /// 回调帧已把代次重置为 0 / 新 Start 已接管)守卫拦下,静默忽略。
    async fn interrupt_stream(
        &self,
        chat_id: &str,
        generation: u64,
        full: &str,
    ) -> Result<(), String> {
        let marker = if self.locale.is_zh() {
            "(已中断)"
        } else {
            "(Interrupted)"
        };
        let frame = match self
            .shared
            .with_current_gen(chat_id, generation, |ctx| {
                let stream_id = ctx
                    .stream_id
                    .get_or_insert_with(|| Uuid::new_v4().to_string())
                    .clone();
                ctx.stream_id = None;
                ctx.content.clear();
                let content = if full.is_empty() {
                    String::new()
                } else {
                    format!("{full}\n\n{marker}")
                };
                respond_frame(&ctx.req_id, &stream_id, true, &content)
            })
            .await
        {
            None => return Ok(()),
            Some(frame) => frame,
        };
        self.shared.send_text(frame).await
    }

    /// Error:转 markdown 文本帧 `aibot_send_msg`(流式通道已不适合
    /// 续写时给用户一条可读的错误说明),同时清掉流式上下文。
    /// 代次守卫(final review F1):只有代次一致的 Error 才清上下文并
    /// 发帧 —— 旧 turn 的错误**不得**拿新 turn 的 req_id 发旧错误帧,
    /// 也不得清掉新 turn 的 stream 状态;无活跃回调 / 代次不符一律忽略。
    async fn send_error(&self, chat_id: &str, generation: u64, err: &str) -> Result<(), String> {
        let frame = match self
            .shared
            .with_current_gen(chat_id, generation, |ctx| {
                ctx.stream_id = None;
                ctx.content.clear();
                error_frame(&ctx.req_id, err)
            })
            .await
        {
            None => return Ok(()),
            Some(frame) => frame,
        };
        self.shared.send_text(frame).await
    }

    /// `ErrorNoDetail`(2026-09-07,review round-4 I-5):与 send_error
    /// 同款代次守卫与上下文清理,但发本地化单行收尾文案 —— 不叠
    /// [`error_frame`] 的「⚠️ kaya 出错了」包装(双 ⚠️,且包装仅 zh)。
    async fn send_no_detail_error(&self, chat_id: &str, generation: u64) -> Result<(), String> {
        let locale = self.locale;
        let frame = match self
            .shared
            .with_current_gen(chat_id, generation, |ctx| {
                ctx.stream_id = None;
                ctx.content.clear();
                no_detail_error_frame(&ctx.req_id, no_detail_error_text(locale))
            })
            .await
        {
            None => return Ok(()),
            Some(frame) => frame,
        };
        self.shared.send_text(frame).await
    }
}

#[async_trait::async_trait]
impl ChannelTransport for WecomTransport {
    async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
        let gen = update.generation;
        match &update.update {
            OutboundUpdate::Start => self.start_stream(chat_id, gen).await,
            OutboundUpdate::Delta(delta) => self.push_delta(chat_id, gen, delta).await,
            // 2026-09-05 review:ToolStatus 此前是 no-op,但入站侧用它发
            // 32KiB 截断提示(inbound.rs)—— IM 用户永远看不到。改为
            // 经 push_text 直发一条单帧文本:不读写在途 stream 状态、
            // 不看代次(截断提示与 Start 同批发出时上下文可能未登记,
            // 代次守卫会误杀)。
            OutboundUpdate::ToolStatus(text) => self.push_text(chat_id, text).await,
            OutboundUpdate::Finish(full) => {
                // 空 Finish 不发消息(2026-09-05 review 对齐语义):
                // 非 abort 的空回复在企微侧没有需要收尾的卡片,stream
                // 由 finish 帧缺失自然收口(平台 10 分钟超时),不产生
                // 用户可见噪音。
                if full.is_empty() {
                    return Ok(());
                }
                self.finish_stream(chat_id, gen, full).await
            }
            // 被打断的 turn(2026-09-05 review):收尾成「已中断」语义
            // —— 半截正文附中断标记,空载荷仅关闭 stream,不假装正常
            // 完成。
            OutboundUpdate::Interrupted(full) => self.interrupt_stream(chat_id, gen, full).await,
            OutboundUpdate::Error(err) => self.send_error(chat_id, gen, err).await,
            OutboundUpdate::ErrorNoDetail => self.send_no_detail_error(chat_id, gen).await,
            // 桌面用户输入的镜像回显(2026-08-22):与 push_text 同款
            // 单帧文本(`你:{text}`),不读写在途 turn 的 stream 状态、
            // 不看代次 —— 桌面输入不是 turn 产物。
            OutboundUpdate::UserEcho(text) => {
                self.push_text(chat_id, &format!("你:{}", text)).await
            }
            // 授权请求(2026-08-22 P2):企微侧不做按钮卡片(飞书 /
            // Slack 才有交互卡片),降级为一条纯文本告知(标题 + 详情 +
            // 请在 kaya 端处理)。复用 push_text 单帧路径,不读写在途
            // stream 状态、不看代次(授权请求不是 turn 产物)。
            // 文案按 transport locale 出 zh/en(review Fix 2:原先硬编码
            // 中文;en 标题与 feishu.rs grant_title 的英文文案对齐)。
            OutboundUpdate::GrantRequest { title, detail, .. } => {
                let zh = self.locale.is_zh();
                let label = match (title.as_str(), zh) {
                    ("tw", true) => "terminal_write 授权请求",
                    ("tw", false) => "terminal_write authorization",
                    ("ce", true) => "agent_config 修改授权请求",
                    ("ce", false) => "agent_config edit authorization",
                    (other, _) => other,
                };
                let trailer = if zh {
                    "请在 kaya 端处理授权"
                } else {
                    "Please handle the authorization in the kaya app"
                };
                self.push_text(chat_id, &format!("🔐 {label}\n{detail}\n{trailer}"))
                    .await
            }
        }
    }

    /// 即发即弃文本推送:企微智能机器人协议没有独立的「主动发文本」
    /// 帧,回复只能走 `aibot_respond_msg`(req_id 透传最近一条回调),
    /// 故实现为一条 `finish=true` 的完整流式消息 —— 新生成独立
    /// stream.id、单帧即终态,不登记代次、不读写在途 turn 的
    /// stream_id/content,与流式回复状态机互不影响。该 chat 尚无
    /// 回调登记(无 req_id 可透传)时返回 Err。
    ///
    /// 2026-08-22:镜像通知本轮只在飞书真机验证,企微实现未经真机。
    ///
    /// 2026-09-05 review(任务 19):无近期入站回调时主动推送(镜像
    /// 迁移通知 / interaction 通知)此前直接 Err,调用方多为即发即弃
    /// 上下文,失败近乎静默。企微智能机器人凭据(bot_id + secret)
    /// 不支持应用消息 API 主动发送(那是企业应用的 corpid +
    /// corpsecret 能力,本配置不含),故把失败升级为 warn 级 app_log
    /// (节流),错误文案说明「企微主动推送需要近期用户消息触达」。
    async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
        let frame = {
            let chats = self.shared.chats.lock().await;
            match chats.get(chat_id) {
                Some(entry) => {
                    respond_frame(&entry.ctx.req_id, &Uuid::new_v4().to_string(), true, text)
                }
                None => {
                    let err = format!(
                        "wecom: chat {chat_id} 无活跃回调,无法推送(企微主动推送需要近期用户消息触达;智能机器人协议无主动发消息通道)"
                    );
                    drop(chats);
                    super::log_channel_warn(
                        "wecom_push_text_no_callback",
                        "wecom_push_text_no_callback",
                        json!({
                            "kind": "wecom",
                            "chat_id": chat_id,
                            // as_str 借用不 move:错误本体还要作为返回值。
                            "error": err.as_str(),
                        }),
                    )
                    .await;
                    return Err(err);
                }
            }
        };
        self.shared.send_text(frame).await
    }
}

/// 入口:自带重连循环(指数退避 1s→30s 封顶)。shutdown 由接线层
/// (Task 7)触发优雅退出;收到信号后发 Close 帧并返回 Ok。
pub async fn run_wecom_bot(
    cfg: WecomConfig,
    inbound_tx: mpsc::UnboundedSender<InboundMessage>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    // 无共享错误槽(本入口无调用方):实时错误仅留 stderr 观测。
    run_wecom_bot_with_shared(new_shared(), cfg, inbound_tx, shutdown, None).await
}

/// 同 [`run_wecom_bot`],但共享状态由调用方注入(测试 / 接线层需要
/// 拿同一个 shared 构造 transport)。
///
/// B4(2026-08-26):`last_error` 语义与 feishu.rs
/// [`run_feishu_bot_with_client`] 一致 —— 每次连接/订阅失败写入
/// `Some(err)`,WS 连接建立后清 `None`(on_connected 回调)。
pub async fn run_wecom_bot_with_shared(
    shared: Arc<WecomShared>,
    cfg: WecomConfig,
    inbound_tx: mpsc::UnboundedSender<InboundMessage>,
    mut shutdown: watch::Receiver<bool>,
    last_error: super::ConnErrorSlot,
) -> Result<(), String> {
    // 连接成功清错误的闭包,一次构建全程复用(同 feishu.rs)。
    let on_connected: Option<std::sync::Arc<dyn Fn() + Send + Sync>> =
        last_error.as_ref().map(|slot| {
            let slot = slot.clone();
            std::sync::Arc::new(move || {
                super::clear_conn_error(&Some(slot.clone()));
            }) as std::sync::Arc<dyn Fn() + Send + Sync>
        });
    let mut backoff = RECONNECT_MIN;
    // 连接错误落 app_log 的去重器(同 feishu.rs,2026-08-26):Windows GUI
    // 构建 stderr 无人接收,重连错误只在 app_log 可查;同文本只记第一行。
    let mut conn_err_log = super::ConnErrorLog::default();
    // 2026-08-31 review W2-7(同 feishu.rs):退避 ±20% jitter + 连续
    // 失败计数(达阈值且疑似凭证错误时 last_error 升级为「请检查配置」
    // 文案;重连不停止,配置修复后自愈)。
    let mut jitter = super::BackoffJitter::new();
    let mut consecutive_failures: u32 = 0;
    loop {
        if *shutdown.borrow_and_update() {
            return Ok(());
        }
        let started = Instant::now();
        let res = run_connection(
            &cfg,
            &shared,
            &inbound_tx,
            &mut shutdown,
            on_connected.as_deref(),
        )
        .await;
        // 单连接约束:无论成败,重连前确保旧 socket 已关。
        shared.close_sink().await;
        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                // 存活够久才重置退避 + 去重器清零(顺序敏感,同 feishu.rs
                // 2026-08-26 review round-2:reset 必须先于 log_on_change,
                // 否则终结这条稳定连接的同文本错误被旧去重态吞掉);短命
                // 连接继续翻倍,防抖动。
                if started.elapsed() >= CONNECTION_STABLE {
                    backoff = RECONNECT_MIN;
                    conn_err_log.reset();
                    consecutive_failures = 0;
                }
                consecutive_failures += 1;
                // 连接错误观测三层(同 feishu.rs,2026-08-26):stderr 一行 +
                // last_error 共享槽 + app_log 去重落盘(Windows GUI 构建
                // stderr 无人接收 —— 2026-08-22 排查事故教训)。
                eprintln!("[channel] wecom connection ended with error (will retry): {e}");
                // B4:同步写进共享观测槽(status.last_error 实时可见)。
                // W2-7b:连续失败达阈值且疑似凭证错误时升级为
                // 「请检查配置」文案(重连仍继续,同 feishu.rs)。
                let shown =
                    super::credential_hint(&e, consecutive_failures).unwrap_or_else(|| e.clone());
                super::record_conn_error(&last_error, &shown);
                conn_err_log.log_on_change("wecom", &e).await;
                // W2-7a:±20% jitter 作用于当次 sleep;指数翻倍节奏不变。
                tokio::select! {
                    _ = tokio::time::sleep(super::jittered_backoff(backoff, jitter.next01())) => {}
                    _ = shutdown.changed() => return Ok(()),
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

/// 单条连接的完整生命周期:连接 → 订阅 → 心跳 + 读循环。
/// 返回 `Err` 表示连接异常断开(外层负责退避重连);`Ok` 表示优雅退出。
/// B4(2026-08-26):`on_connected` 在 WS 握手成功后触发一次(外层据此
/// 清连接级错误共享槽;订阅 ack 失败仍走 Err → 错误照常记录)。
async fn run_connection(
    cfg: &WecomConfig,
    shared: &Arc<WecomShared>,
    inbound_tx: &mpsc::UnboundedSender<InboundMessage>,
    shutdown: &mut watch::Receiver<bool>,
    on_connected: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<(), String> {
    let url = cfg
        .ws_url
        .clone()
        .unwrap_or_else(|| OFFICIAL_WS_URL.to_string());
    // 先订阅再建连:订阅前的代次变化由 `subscribe_proxy_changes_since`
    // 的 immediate 标志覆盖,建连/等 ack/读循环期间的变化由 watch 唤醒
    // 覆盖(immediate → 直接返回,让外层立刻用新代理重连)。目标命中
    // 隐式直连时不订阅:路由不经过代理,变更不该打断它。
    let mut proxy_changes = if crate::net::proxy_ws::target_bypasses_proxy(&url) {
        None
    } else {
        let (proxy_changed, changes) =
            crate::net::proxy::subscribe_proxy_changes_since(crate::net::proxy::generation());
        if proxy_changed {
            return Err(PROXY_CHANGED_REASON.to_string());
        }
        Some(changes)
    };
    // 连接建立带超时(F4):超时按连接失败返回,外层照常退避重连,
    // shutdown 期间最多 10s 即可收敛。
    // 2026-10-30 应用级代理:WSS 升级统一走 `net::proxy_ws::connect_proxy_ws`
    // (直连 / HTTP(S) CONNECT / SOCKS5 由应用代理运行态决定);运行态
    // 不可用时连接器 Err(fail closed,绝不回落直连)。
    let ws = tokio::time::timeout(
        CONNECT_TIMEOUT,
        crate::net::proxy_ws::connect_proxy_ws_for(
            crate::net::proxy::ProxyScope::Channels,
            url.as_str(),
        ),
    )
    .await
    .map_err(|_| format!("wecom ws 连接超时({}s)", CONNECT_TIMEOUT.as_secs()))?
    .map_err(|e| format!("wecom ws 连接失败: {e}"))?;
    if let Some(cb) = on_connected {
        cb();
    }
    let (sink, mut stream) = ws.split();
    *shared.sink.lock().await = Some(sink);

    // 订阅帧只发一次(频率保护:失败靠外层退避后再连再订,不在连接内重发)。
    let subscribe = json!({
        "cmd": "aibot_subscribe",
        "headers": { "req_id": Uuid::new_v4().to_string() },
        "body": { "bot_id": cfg.bot_id, "secret": cfg.secret },
    });
    shared.send_text(subscribe.to_string()).await?;

    let ack = match tokio::time::timeout(
        SUBSCRIBE_ACK_TIMEOUT,
        wait_subscribe_ack(&mut stream, shutdown, &mut proxy_changes),
    )
    .await
    {
        Ok(res) => res?,
        Err(_) => {
            return Err(format!(
                "wecom 订阅 ack 超时({}s)",
                SUBSCRIBE_ACK_TIMEOUT.as_secs()
            ))
        }
    };
    if ack != 0 {
        return Err(format!("wecom 订阅被拒: errcode={ack}"));
    }

    // 心跳首跳延后一个周期(interval_at 避免 interval 首 tick 立即触发)。
    // 注意用 tokio::time::Instant(interval_at 的参数类型)。
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
        HEARTBEAT_INTERVAL,
    );
    // 读存活看门狗(READ_TIMEOUT 注释):任何入站帧都刷新 last_seen,
    // 每秒巡检一次,超时判死重连。
    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    let mut last_seen = Instant::now();

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                shared.send_text(ping_frame()).await?;
            }
            _ = watchdog.tick() => {
                if last_seen.elapsed() > READ_TIMEOUT {
                    return Err(format!(
                        "wecom ws 超过 {}s 无入站帧,判定连接死亡",
                        READ_TIMEOUT.as_secs()
                    ));
                }
            }
            _ = shutdown.changed() => {
                // 优雅退出:close_sink 发 Close 帧,外层看到 Ok 直接返回。
                shared.close_sink().await;
                return Ok(());
            }
            changed = crate::net::proxy_ws::wait_proxy_change(&mut proxy_changes) => {
                // 代理代次变化 → 只退出本条连接,由外层既有退避重连拉一条
                // 新连接(唯一一次,不会自建第二套循环)。
                if !changed {
                    return Err("wecom 代理配置监听已关闭".to_string());
                }
                shared.close_sink().await;
                return Err(PROXY_CHANGED_REASON.to_string());
            }
            msg = stream.next() => {
                // 任何入站帧(含 pong / Ping)都是存活证据;Err / None
                // 下面立即 return,刷新与否无影响。
                last_seen = Instant::now();
                match msg {
                Some(Ok(message)) => match message {
                    Message::Text(t) => {
                        if let Some((im, req_id)) = parse_callback(&t) {
                            // 回调登记重置为初始态(代次 0 = 尚无活跃
                            // turn):新消息意味着「即将开启新一轮回复」,
                            // 在途旧 turn 的残余推送自此被守卫拦下,直到
                            // 它自己的 Start 登记新代次为止(F1)。ctx 整体重置
                            // 与既有行为一致(req_id 取最新回调帧)。
                            let mut chats = shared.chats.lock().await;
                            let entry = chats.entry(im.chat_id.clone()).or_default();
                            entry.generation = 0;
                            entry.ctx = ChatCtx {
                                req_id,
                                ..ChatCtx::default()
                            };
                            drop(chats);
                            if inbound_tx.send(im).is_err() {
                                return Err("wecom inbound 接收端已关闭".into());
                            }
                        }
                        // 其余 cmd(pong 等)静默忽略。
                    }
                    Message::Close(_) => return Err("wecom 连接被对端关闭".into()),
                    // Ping/Pong 由 tungstenite 自动应答,无需处理。
                    _ => {}
                },
                None => return Err("wecom 连接被对端关闭".into()),
                Some(Err(e)) => return Err(format!("wecom ws 读错误: {e}")),
                }
            }
        }
    }
}

/// 等订阅 ack:读到第一条带 errcode 的文本帧为止。整体超时
/// (`SUBSCRIBE_ACK_TIMEOUT`)在调用方包 —— 本函数只管「读到 ack
/// 或连接断了/shutdown 就返回」。
async fn wait_subscribe_ack(
    stream: &mut WsRead,
    shutdown: &mut watch::Receiver<bool>,
    proxy_changes: &mut Option<watch::Receiver<u64>>,
) -> Result<i64, String> {
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Err("wecom 订阅等待期间收到退出信号".into()),
            changed = crate::net::proxy_ws::wait_proxy_change(proxy_changes) => {
                return Err(if changed {
                    PROXY_CHANGED_REASON.to_string()
                } else {
                    "wecom 代理配置监听已关闭".to_string()
                });
            }
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        if let Some(code) = extract_errcode(&v) {
                            return Ok(code);
                        }
                    }
                    // 非 ack 文本帧(理论上不会先于 ack 到达):忽略继续等。
                }
                Some(Ok(_)) => {} // Ping/Pong 由 tungstenite 自动处理
                None => return Err("wecom 连接在订阅确认前被关闭".into()),
                Some(Err(e)) => return Err(format!("wecom ws 读错误: {e}")),
            }
        }
    }
}

/// 解析回调帧为入站消息 + 待透传的 req_id。非回调 / 非 text 消息
/// 返回 None(v1 只处理 text,spec 安全基线)。
fn parse_callback(text: &str) -> Option<(InboundMessage, String)> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("cmd")?.as_str()? != "aibot_msg_callback" {
        return None;
    }
    let body = v.get("body")?;
    if body.get("msgtype")?.as_str()? != "text" {
        return None;
    }
    let userid = body.get("from")?.get("userid")?.as_str()?;
    let req_id = v
        .get("headers")
        .and_then(|h| h.get("req_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let chat_id = match body.get("chattype")?.as_str()? {
        // 单聊没有 chatid 字段,以对方 userid 为会话标识(spec 约定)。
        "single" => userid.to_string(),
        "group" => body.get("chatid")?.as_str()?.to_string(),
        _ => return None,
    };
    let raw = body.get("text")?.get("content")?.as_str()?;
    Some((
        InboundMessage {
            kind: ChannelKind::Wecom,
            chat_id,
            msg_id: body
                .get("msgid")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            text: strip_at_prefix(raw),
            // 发送者身份:from.userid(单聊与 chat_id 同值,群聊才是
            // 独立的个人标识 —— spec §3.3 准入 allowlist 用它)。
            sender: userid.to_string(),
        },
        req_id,
    ))
}

/// 去掉开头 @机器人名前缀:"@kaya 你好" → "你好"。
///
/// v1 简化:不校验 @ 后面是不是本机器人名(单聊里用户 @ 的必然是
/// 本机器人;群聊多机器人场景留待后续任务),只要首 token 以 @ 开头
/// 就整体剥掉。
fn strip_at_prefix(content: &str) -> String {
    let trimmed = content.trim_start();
    let Some(rest) = trimmed.strip_prefix('@') else {
        return trimmed.to_string();
    };
    match rest.find(char::is_whitespace) {
        Some(i) => rest[i..].trim_start().to_string(),
        // 整条只有 "@名字":剥完剩空串。
        None => String::new(),
    }
}

/// `aibot_respond_msg` 流式回复帧:req_id 透传回调帧的 req_id,
/// 同 stream.id 重复推送即刷新,finish=true 结束。
fn respond_frame(req_id: &str, stream_id: &str, finish: bool, content: &str) -> String {
    json!({
        "cmd": "aibot_respond_msg",
        "headers": { "req_id": req_id },
        "body": {
            "msgtype": "stream",
            "stream": { "id": stream_id, "finish": finish, "content": content },
        },
    })
    .to_string()
}

/// `aibot_send_msg` markdown 文本帧(Error 收尾用)。
fn error_frame(req_id: &str, err: &str) -> String {
    json!({
        "cmd": "aibot_send_msg",
        "headers": { "req_id": req_id },
        "body": {
            "msgtype": "markdown",
            "markdown": { "content": format!("⚠️ kaya 出错了\n\n{err}") },
        },
    })
    .to_string()
}

/// `OutboundUpdate::ErrorNoDetail`(LLM 异常收尾但无错误详情)的收尾
/// 文案(2026-09-07,review round-4 I-5):sink 只发语义变体,locale
/// 文案集中在渲染层(与 feishu.rs `no_detail_error_text` 同文案)。
fn no_detail_error_text(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "⚠️ LLM 出错了(无详情),本轮已结束 —— 请重试。"
    } else {
        "⚠️ The LLM hit an error (no details) — this turn has ended; please try again."
    }
}

/// `ErrorNoDetail` 帧:不走 [`error_frame`] 的「⚠️ kaya 出错了」包装
/// (双 ⚠️,且该包装仅 zh)。
fn no_detail_error_frame(req_id: &str, text: &str) -> String {
    json!({
        "cmd": "aibot_send_msg",
        "headers": { "req_id": req_id },
        "body": {
            "msgtype": "markdown",
            "markdown": { "content": text },
        },
    })
    .to_string()
}

/// 心跳帧:30s 一条,服务端回 pong(errcode 0)。
fn ping_frame() -> String {
    json!({
        "cmd": "ping",
        "headers": { "req_id": Uuid::new_v4().to_string() },
    })
    .to_string()
}

/// 订阅 ack 的 errcode:兼容顶层与 body 两级放置。
fn extract_errcode(v: &Value) -> Option<i64> {
    v.get("errcode").and_then(Value::as_i64).or_else(|| {
        v.get("body")
            .and_then(|b| b.get("errcode"))
            .and_then(Value::as_i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::net::TcpListener;
    use tokio::sync::broadcast;
    use tokio::time::{timeout, timeout_at};
    use tokio_tungstenite::accept_async;

    const TEST_BOT_ID: &str = "bot_kaya";
    const TEST_SECRET: &str = "sec_kaya";
    const RECV_TIMEOUT: Duration = Duration::from_secs(5);

    /// 测试用 HOME 重定向守卫(2026-09-05 review:push_text 无回调
    /// 时会落节流 app_log;与 inbound.rs::tests 的 TestHomeGuard 同款,
    /// 配套锁是跨模块共享的 `crate::history::io::HOME_ENV_LOCK`)。
    struct PushTextHomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl PushTextHomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-wecom-test-{}", uuid::Uuid::new_v4()));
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

        /// 经统一入口读当前测试 HOME 分区的 app_log 内容(供断言)。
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

    impl Drop for PushTextHomeGuard {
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

    /// 测试用 turn 代次:配合 [`WecomShared::set_generation`] 模拟
    /// 「该 chat 已由某轮 turn Start 接管」的前置状态(生产路径里
    /// 代次由 inbound::run_im_turn 经 next_generation() 分配)。
    const TEST_GEN: u64 = 42;

    /// 官方文档样例抄录(developer.work.weixin.qq.com/path/101463):
    /// 单聊 text 回调,req_id="r1",content 带 @机器人名前缀。
    const CALLBACK_SINGLE_TEXT: &str = r#"{
        "cmd": "aibot_msg_callback",
        "headers": { "req_id": "r1" },
        "body": {
            "msgid": "MSG1",
            "chattype": "single",
            "from": { "userid": "u_alice" },
            "msgtype": "text",
            "text": { "content": "@kaya 你好" }
        }
    }"#;

    /// 群聊 text 回调样例(chatid 才是会话标识)。
    const CALLBACK_GROUP_TEXT: &str = r#"{
        "cmd": "aibot_msg_callback",
        "headers": { "req_id": "r2" },
        "body": {
            "msgid": "MSG2",
            "chatid": "wr_group1",
            "chattype": "group",
            "from": { "userid": "u_bob" },
            "msgtype": "text",
            "text": { "content": "@kaya 帮我看看构建日志" }
        }
    }"#;

    /// fake server 控制命令:broadcast 分发(旧连接任务结束后不再消费,
    /// 新连接只收订阅之后的命令)。
    #[derive(Clone, Debug)]
    enum FakeCmd {
        Push(String),
        DropConn,
    }

    struct FakeServer {
        url: String,
        /// 客户端发来的所有文本帧按序转发到这里(含订阅帧)。
        frames: mpsc::UnboundedReceiver<String>,
        control: broadcast::Sender<FakeCmd>,
        conn_count: Arc<AtomicUsize>,
    }

    /// 起 fake 企微 WS 服务端:校验首帧 aibot_subscribe 凭据 → 回
    /// errcode 0 → 进入「转发上行帧 / 执行控制命令」循环。可接受多次
    /// 连接(重连测试用)。
    async fn spawn_fake_server() -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (frame_tx, frames) = mpsc::unbounded_channel();
        let (control, _) = broadcast::channel::<FakeCmd>(16);
        let conn_count = Arc::new(AtomicUsize::new(0));
        let creds = (TEST_BOT_ID.to_string(), TEST_SECRET.to_string());
        // accept 循环任务持有自己的克隆,FakeServer 保留原件给测试发命令。
        let control_for_task = control.clone();
        let conn_count_for_task = conn_count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    return;
                };
                conn_count_for_task.fetch_add(1, Ordering::SeqCst);
                let frame_tx = frame_tx.clone();
                let mut control_rx = control_for_task.subscribe();
                let creds = creds.clone();
                tokio::spawn(async move {
                    let Ok(ws) = accept_async(tcp).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    // 首帧必须是 aibot_subscribe 且凭据正确 —— 这是
                    // brief Step 1 的服务端侧校验。
                    let first = match timeout(RECV_TIMEOUT, stream.next()).await {
                        Ok(Some(Ok(Message::Text(t)))) => t,
                        _ => return,
                    };
                    let v: Value = serde_json::from_str(&first).unwrap();
                    assert_eq!(v["cmd"], "aibot_subscribe");
                    assert_eq!(v["body"]["bot_id"], creds.0);
                    assert_eq!(v["body"]["secret"], creds.1);
                    let _ = frame_tx.send(first.to_string());
                    let ack = json!({
                        "cmd": "aibot_subscribe",
                        "headers": { "req_id": "srv" },
                        "body": { "errcode": 0, "errmsg": "ok" },
                    });
                    if sink.send(Message::text(ack.to_string())).await.is_err() {
                        return;
                    }
                    loop {
                        tokio::select! {
                            cmd = control_rx.recv() => match cmd {
                                Ok(FakeCmd::Push(s)) => {
                                    if sink.send(Message::text(s)).await.is_err() {
                                        return;
                                    }
                                }
                                Ok(FakeCmd::DropConn)
                                | Err(broadcast::error::RecvError::Closed) => {
                                    let _ = sink.close().await;
                                    return;
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => {}
                            },
                            msg = stream.next() => match msg {
                                Some(Ok(Message::Text(t))) => {
                                    let _ = frame_tx.send(t.to_string());
                                }
                                Some(Ok(Message::Close(_))) | None => return,
                                Some(Ok(_)) => {}
                                Some(Err(_)) => return,
                            }
                        }
                    }
                });
            }
        });
        FakeServer {
            url: format!("ws://{addr}"),
            frames,
            control,
            conn_count,
        }
    }

    /// 起一个连到 fake server 的 bot,等到订阅帧被服务端转发回来
    /// (说明连接 + 订阅 + ack 全部完成)。irx / sh_tx 由调用方持有保活
    /// (receiver 掉线会让 bot 报「接收端已关闭」;sender 掉线会触发 shutdown)。
    #[allow(clippy::type_complexity)]
    async fn start_bot() -> (
        FakeServer,
        Arc<WecomShared>,
        WecomTransport,
        mpsc::UnboundedReceiver<InboundMessage>,
        watch::Sender<bool>,
    ) {
        start_bot_with_locale(Locale::ZhCn).await
    }

    /// [`start_bot`] 的 locale 可配版(review Fix 2,2026-08-22):
    /// 授权请求降级文案的 en 路径测试用。
    #[allow(clippy::type_complexity)]
    async fn start_bot_with_locale(
        locale: Locale,
    ) -> (
        FakeServer,
        Arc<WecomShared>,
        WecomTransport,
        mpsc::UnboundedReceiver<InboundMessage>,
        watch::Sender<bool>,
    ) {
        let mut srv = spawn_fake_server().await;
        let shared = new_shared();
        let cfg = WecomConfig {
            bot_id: TEST_BOT_ID.into(),
            secret: TEST_SECRET.into(),
            ws_url: Some(srv.url.clone()),
        };
        let (sh_tx, sh_rx) = watch::channel(false);
        let (itx, irx) = mpsc::unbounded_channel();
        // 任务 detach 运行;测试结束时 runtime 整体销毁。
        // B4:last_error 槽本组测试不观测,传 None。
        let _bot = tokio::spawn(run_wecom_bot_with_shared(
            shared.clone(),
            cfg,
            itx,
            sh_rx,
            None,
        ));
        let sub = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .expect("等订阅帧超时")
            .expect("frames channel 关闭");
        let v: Value = serde_json::from_str(&sub).unwrap();
        assert_eq!(v["cmd"], "aibot_subscribe");
        assert_eq!(v["body"]["bot_id"], TEST_BOT_ID);
        assert_eq!(v["body"]["secret"], TEST_SECRET);
        assert!(
            v["headers"]["req_id"].as_str().is_some(),
            "订阅帧 headers.req_id 缺失"
        );
        let transport = WecomTransport::new(shared.clone(), locale);
        (srv, shared, transport, irx, sh_tx)
    }

    /// Push 单聊回调并等入站消息送达(多数用例的前置步骤)。
    async fn push_callback_and_wait_inbound(
        srv: &FakeServer,
        irx: &mut mpsc::UnboundedReceiver<InboundMessage>,
    ) -> InboundMessage {
        srv.control
            .send(FakeCmd::Push(CALLBACK_SINGLE_TEXT.into()))
            .unwrap();
        timeout(RECV_TIMEOUT, irx.recv())
            .await
            .expect("等入站消息超时")
            .expect("inbound channel 关闭")
    }

    /// 回调送达后把该 chat 的活跃代次登记为 [`TEST_GEN`](模拟 Start 已
    /// 发生;回调本身把代次重置为 0,不登记则守卫会拦下一切更新)。
    async fn activate_turn(shared: &WecomShared, chat_id: &str) {
        shared.set_generation(chat_id, TEST_GEN).await;
    }

    #[tokio::test]
    async fn subscribes_and_delivers_single_chat_text_inbound() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        let im = push_callback_and_wait_inbound(&srv, &mut irx).await;
        assert_eq!(im.kind, ChannelKind::Wecom);
        assert_eq!(im.chat_id, "u_alice", "单聊应以 from.userid 为 chat_id");
        assert_eq!(im.msg_id, "MSG1");
        assert_eq!(im.text, "你好", "应去掉 @机器人名 前缀");

        // brief Step 1 尾巴:客户端对 r1 能回 aibot_respond_msg(req_id 透传)。
        activate_turn(&shared, "u_alice").await;
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Finish("你好".into())),
            )
            .await
            .unwrap();
        let resp = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["cmd"], "aibot_respond_msg");
        assert_eq!(v["headers"]["req_id"], "r1");
        assert_eq!(v["body"]["stream"]["finish"], true);
        assert_eq!(v["body"]["stream"]["content"], "你好");
    }

    #[tokio::test]
    async fn respond_stream_frames_carry_req_id_and_stable_stream_id() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;
        activate_turn(&shared, "u_alice").await;

        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Start),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Delta("你".into())),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Delta("好".into())),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Finish("你好".into())),
            )
            .await
            .unwrap();

        let expects = [("", false), ("你", false), ("你好", false), ("你好", true)];
        let mut stream_ids = Vec::new();
        for (i, (want_content, want_finish)) in expects.iter().enumerate() {
            let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
                .await
                .unwrap_or_else(|_| panic!("等第{i}帧 respond 超时"))
                .unwrap();
            let v: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(v["cmd"], "aibot_respond_msg", "第{i}帧 cmd");
            assert_eq!(
                v["headers"]["req_id"], "r1",
                "第{i}帧 req_id 未透传回调的 req_id"
            );
            assert_eq!(
                v["body"]["stream"]["content"], *want_content,
                "第{i}帧 content"
            );
            assert_eq!(
                v["body"]["stream"]["finish"], *want_finish,
                "第{i}帧 finish"
            );
            stream_ids.push(v["body"]["stream"]["id"].as_str().unwrap().to_string());
        }
        assert_eq!(
            stream_ids.iter().collect::<HashSet<_>>().len(),
            1,
            "同一条回复的 stream.id 必须稳定: {stream_ids:?}"
        );
    }

    #[tokio::test]
    async fn empty_finish_from_cancelled_turn_is_ignored() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;
        activate_turn(&shared, "u_alice").await;

        // 被取消旧 turn 的已知行为:空文本 Finish("") 直接忽略。
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Finish(String::new())),
            )
            .await
            .unwrap();
        let leaked = timeout(Duration::from_millis(300), srv.frames.recv()).await;
        assert!(leaked.is_err(), "空 Finish 不应产生任何出站帧");

        // 忽略不影响后续正常收尾。
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Finish("hi".into())),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            frame.contains("\"finish\":true"),
            "正常 Finish 应推终态帧: {frame}"
        );
    }

    #[tokio::test]
    async fn error_sends_markdown_frame() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;
        activate_turn(&shared, "u_alice").await;

        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Error("boom".into())),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["cmd"], "aibot_send_msg");
        assert_eq!(v["headers"]["req_id"], "r1");
        assert_eq!(v["body"]["msgtype"], "markdown");
        assert!(
            v["body"]["markdown"]["content"]
                .as_str()
                .unwrap()
                .contains("boom"),
            "错误内容应进入 markdown 正文"
        );
    }

    /// review round-4 I-5:ErrorNoDetail → 本地化收尾文案(zh 默认),
    /// 与 Error 同走 markdown 帧通道;sink 只发语义变体,locale 文案
    /// 由本渲染层出。
    #[tokio::test]
    async fn error_no_detail_sends_localized_markdown_frame() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;
        activate_turn(&shared, "u_alice").await;

        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::ErrorNoDetail),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["cmd"], "aibot_send_msg");
        assert_eq!(v["body"]["msgtype"], "markdown");
        let content = v["body"]["markdown"]["content"].as_str().unwrap();
        assert!(content.contains("无详情"), "zh 文案: {content}");
    }

    /// en transport → 英文收尾文案。
    #[tokio::test]
    async fn error_no_detail_follows_transport_locale_en() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot_with_locale(Locale::En).await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;
        activate_turn(&shared, "u_alice").await;

        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::ErrorNoDetail),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        let content = v["body"]["markdown"]["content"].as_str().unwrap();
        assert!(content.contains("no details"), "en 文案: {content}");
    }

    /// push_text(即发即弃):不需要活跃 turn,凭回调登记的 req_id 发
    /// 一条 finish=true 的完整流式帧;不读写在途 stream 状态(后续
    /// Start/Delta 的 stream.id 不受影响)。
    #[tokio::test]
    async fn push_text_sends_single_finish_frame_without_stream_state() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;

        // 不登记代次(无活跃 turn):push_text 不走代次守卫。
        transport.push_text("u_alice", "迁移通知").await.unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["cmd"], "aibot_respond_msg");
        assert_eq!(v["headers"]["req_id"], "r1", "req_id 应透传最近回调");
        assert_eq!(v["body"]["stream"]["finish"], true, "单帧即终态");
        assert_eq!(v["body"]["stream"]["content"], "迁移通知");
        let push_stream_id = v["body"]["stream"]["id"].as_str().unwrap().to_string();

        // 不污染在途 turn:随后 Start 生成的 stream.id 与推送帧无关。
        activate_turn(&shared, "u_alice").await;
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Start),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        let turn_stream_id = v["body"]["stream"]["id"].as_str().unwrap();
        assert_ne!(
            turn_stream_id, push_stream_id,
            "push_text 不得占用/污染 turn 的 stream.id"
        );
    }

    /// push_text 前置条件:该 chat 没有任何回调登记(无 req_id 可
    /// 透传)时返回 Err,不发帧、不 panic。2026-09-05 review:该失败
    /// 同时落节流 warn 级 app_log(此前近乎静默)—— 测试重定向 HOME。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn push_text_without_callback_errors() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = PushTextHomeGuard::new();
        let (_srv, _shared, transport, _irx, _sh_tx) = start_bot().await;
        let err = transport.push_text("u_nobody", "hi").await.unwrap_err();
        assert!(err.contains("无活跃回调"), "err: {err}");
        assert!(
            err.contains("需要近期用户消息触达"),
            "err 必须说明企微主动推送的前提: {err}"
        );
        assert!(
            home.app_log_content()
                .contains("wecom_push_text_no_callback"),
            "失败必须落节流 app_log"
        );
    }

    /// ToolStatus(2026-09-05 review,截断提示要送达 IM 用户):经
    /// push_text 直发一条单帧文本,不被代次守卫拦掉(不登记代次也发)。
    #[tokio::test]
    async fn tool_status_sends_single_text_frame() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, _shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;

        // 不登记代次(模拟「截断提示与 Start 同批、上下文尚未登记」):
        // ToolStatus 不得被代次守卫拦下。
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(
                    TEST_GEN,
                    OutboundUpdate::ToolStatus("输入过长已截断".into()),
                ),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .expect("ToolStatus 必须出站为文本帧")
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["cmd"], "aibot_respond_msg");
        assert_eq!(v["body"]["stream"]["finish"], true, "单帧即终态");
        assert_eq!(v["body"]["stream"]["content"], "输入过长已截断");
    }

    /// Interrupted(2026-09-05 review,任务 2/21 对齐):半截正文附
    /// 「(已中断)」标记推 finish 帧;空载荷推 finish=true 空内容帧
    /// 关闭 stream(不产生用户可见噪音)。代次不符时被守卫拦下。
    #[tokio::test]
    async fn interrupted_finishes_stream_with_marker() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;
        activate_turn(&shared, "u_alice").await;

        // 有半截正文:finish=true + 内容 + 中断标记。
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Interrupted("半截回答".into())),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["cmd"], "aibot_respond_msg");
        assert_eq!(v["body"]["stream"]["finish"], true);
        let content = v["body"]["stream"]["content"].as_str().unwrap();
        assert!(content.contains("半截回答"), "正文保留: {content}");
        assert!(content.contains("(已中断)"), "中断标记: {content}");
        // 收尾后 stream 状态清空。
        assert!(
            shared
                .chats
                .lock()
                .await
                .get("u_alice")
                .unwrap()
                .ctx
                .stream_id
                .is_none(),
            "Interrupted 收尾必须清 stream_id"
        );

        // 空载荷:finish=true 空内容帧(关闭 stream,无噪音文案)。
        activate_turn(&shared, "u_alice").await;
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(TEST_GEN, OutboundUpdate::Interrupted(String::new())),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["body"]["stream"]["finish"], true);
        assert_eq!(
            v["body"]["stream"]["content"], "",
            "空 Interrupted 只关闭 stream,不带文案"
        );

        // 代次不符(signal-prev 残余):守卫拦下,零出站帧。
        let stale = super::super::outbound::next_generation();
        activate_turn(&shared, "u_alice").await;
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(stale, OutboundUpdate::Interrupted("旧残余".into())),
            )
            .await
            .unwrap();
        let leaked = timeout(Duration::from_millis(300), srv.frames.recv()).await;
        assert!(
            leaked.is_err(),
            "代次不符的 Interrupted 不得出站: {leaked:?}"
        );
    }

    /// review Fix 2(2026-08-22):授权请求降级文案按 transport locale
    /// 出 zh/en —— 这里锁 en 路径(zh 路径由既有 GrantRequest 流程覆盖,
    /// 标题/尾行与 feishu.rs grant_title 的英文文案对齐)。
    #[tokio::test]
    async fn grant_request_fallback_text_follows_locale() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, _shared, transport, mut irx, _sh_tx) =
            start_bot_with_locale(Locale::En).await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;

        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(
                    TEST_GEN,
                    OutboundUpdate::GrantRequest {
                        title: "tw".into(),
                        detail: "tab=tab9 agent=kimi-code pid=42".into(),
                        fingerprint: r#"{"t":"tw"}"#.into(),
                    },
                ),
            )
            .await
            .unwrap();
        let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&frame).unwrap();
        let content = v["body"]["stream"]["content"].as_str().unwrap();
        assert!(
            content.contains("terminal_write authorization")
                && content.contains("Please handle the authorization in the kaya app"),
            "en 文案: {content}"
        );
        assert!(!content.contains("授权请求"), "en 路径不得混入中文标题");
    }

    #[tokio::test]
    async fn reconnects_with_backoff_after_server_drop() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, _shared, _transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;

        let conns_before = srv.conn_count.load(Ordering::SeqCst);
        srv.control.send(FakeCmd::DropConn).unwrap();
        // 重连前退避首档 1s;期间可能混入心跳帧,循环过滤直到第二条订阅帧。
        // 注意用 tokio::time::Instant(timeout_at 的参数类型)。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let frame = timeout_at(deadline, srv.frames.recv())
                .await
                .expect("重连超时:期限内未见第二条订阅帧")
                .expect("frames channel 关闭");
            if frame.contains("aibot_subscribe") {
                break;
            }
        }
        assert_eq!(
            srv.conn_count.load(Ordering::SeqCst),
            conns_before + 1,
            "应恰好新建一条连接"
        );
    }

    #[test]
    fn strip_at_prefix_variants() {
        assert_eq!(strip_at_prefix("@kaya 你好"), "你好");
        assert_eq!(strip_at_prefix("@KayaBot"), "", "整条只有 @名字 时剥成空串");
        assert_eq!(strip_at_prefix("no mention"), "no mention");
        assert_eq!(strip_at_prefix("  @kaya   前导空白"), "前导空白");
    }

    #[test]
    fn parse_callback_group_and_non_text() {
        // 群聊:chatid 是会话标识,@ 前缀同样剥掉。
        let (im, req_id) = parse_callback(CALLBACK_GROUP_TEXT).unwrap();
        assert_eq!(im.chat_id, "wr_group1");
        assert_eq!(im.msg_id, "MSG2");
        assert_eq!(im.text, "帮我看看构建日志");
        assert_eq!(req_id, "r2");
        // 发送者身份独立于会话标识(spec §3.3 准入 allowlist 用)。
        assert_eq!(im.sender, "u_bob");

        // 非 text 消息:v1 忽略。
        let image = r#"{"cmd":"aibot_msg_callback","headers":{"req_id":"r3"},
            "body":{"msgid":"M3","chattype":"single","from":{"userid":"u1"},
            "msgtype":"image","image":{"url":"x"}}}"#;
        assert!(parse_callback(image).is_none());

        // 非 callback 帧(如 pong)忽略。
        assert!(parse_callback(r#"{"cmd":"pong","errcode":0}"#).is_none());
    }

    /// final review F1 回归(wecom wire 级集成):同一 chat 先
    /// Start(g1)+ Delta(g1),再 Start(g2)接管,随后旧 turn 残余的
    /// Delta(g1)/ Error(g1)必须被守卫拦下 —— 平台侧( fake server
    /// 逐帧断言)恰好收到 4 帧:Start(g1) / Delta(g1) / Start(g2) /
    /// Finish(g2),不含任何 g1 残留,g2 的流不受影响;req_id 全程透传。
    #[tokio::test]
    async fn stale_generation_updates_never_reach_platform() {
        let _proxy = ProxyRuntimeTestGuard::new();
        let (mut srv, shared, transport, mut irx, _sh_tx) = start_bot().await;
        push_callback_and_wait_inbound(&srv, &mut irx).await;

        let g1 = super::super::outbound::next_generation();
        let g2 = super::super::outbound::next_generation();
        assert!(g2 > g1);

        // turn1 接管并发一个增量。
        shared.set_generation("u_alice", g1).await;
        transport
            .send_update("u_alice", &TaggedUpdate::new(g1, OutboundUpdate::Start))
            .await
            .unwrap();
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(g1, OutboundUpdate::Delta("旧".into())),
            )
            .await
            .unwrap();

        // turn2 接管(signal-prev 之后新 Start 登记新代次)。
        transport
            .send_update("u_alice", &TaggedUpdate::new(g2, OutboundUpdate::Start))
            .await
            .unwrap();

        // turn1 writer 残余(Delta + Error):守卫必须零帧放行。
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(g1, OutboundUpdate::Delta("残留".into())),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(g1, OutboundUpdate::Error("旧错误".into())),
            )
            .await
            .unwrap();

        // gen2 正常收尾不受影响。
        transport
            .send_update(
                "u_alice",
                &TaggedUpdate::new(g2, OutboundUpdate::Finish("新答案".into())),
            )
            .await
            .unwrap();

        // 平台侧恰好 4 帧,逐帧校验内容与 req_id 透传。
        let mut frames = Vec::new();
        for i in 0..4 {
            let frame = timeout(RECV_TIMEOUT, srv.frames.recv())
                .await
                .unwrap_or_else(|_| panic!("等第{i}帧超时"))
                .unwrap();
            let v: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(v["cmd"], "aibot_respond_msg", "第{i}帧 cmd");
            assert_eq!(v["headers"]["req_id"], "r1", "第{i}帧 req_id 未透传");
            frames.push(v);
        }
        assert_eq!(frames[0]["body"]["stream"]["content"], "", "f1 = Start(g1)");
        assert_eq!(frames[0]["body"]["stream"]["finish"], false);
        assert_eq!(
            frames[1]["body"]["stream"]["content"], "旧",
            "f2 = Delta(g1)"
        );
        assert_eq!(
            frames[2]["body"]["stream"]["content"], "",
            "f3 = Start(g2) 重置正文"
        );
        assert_eq!(
            frames[3]["body"]["stream"]["content"], "新答案",
            "f4 = Finish(g2)"
        );
        assert_eq!(frames[3]["body"]["stream"]["finish"], true);
        // 残留不得出现在任何一帧里(第 5 帧也不该存在 —— 循环只收 4 帧,
        // 若守卫失效会多出带"残留"/"旧错误"的帧导致上方逐帧断言先失败;
        // 这里再做一次短窗确认没有多余帧)。
        let extra = timeout(Duration::from_millis(300), srv.frames.recv()).await;
        assert!(extra.is_err(), "守卫失效:出现多余出站帧 {extra:?}");
    }

    // ── Task 11:WSS 升级统一走应用级代理 ─────────────────────────────

    async fn wait_for(mut cond: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "等待 {what} 超时");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 连接经录制代理到达 WSS 目标(路径/query/headers 原样),代理代次
    /// 变化后既有 supervisor 只建一条新连接(新代理),不重复重连。
    #[tokio::test]
    async fn ws_connection_uses_proxy_and_reconnects_once_on_generation_change() {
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
            WsTargetBehavior::WecomSubscribeAck,
        )
        .await;
        let target_port = target.addr.port();
        let cfg = WecomConfig {
            bot_id: TEST_BOT_ID.into(),
            secret: TEST_SECRET.into(),
            ws_url: Some(format!("wss://target.test:{target_port}/ws?bot=1")),
        };
        let (tx, _rx) = mpsc::unbounded_channel::<InboundMessage>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let bot = run_wecom_bot(cfg, tx, sd_rx);
        let driver = async {
            wait_for(
                || target.active.load(Ordering::SeqCst) == 1,
                "首条 WSS 连接",
            )
            .await;
            install(resolved(ProxyProtocol::Http, proxy_b.addr.port()));
            wait_for(|| target.hits.load(Ordering::SeqCst) == 2, "代理变更后重连").await;
            wait_for(|| target.active.load(Ordering::SeqCst) == 1, "旧连接关闭").await;
            // 只应重连一次:再等一段时间不得出现第三条连接。
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                target.hits.load(Ordering::SeqCst),
                2,
                "代理代次变化只允许触发一次重连"
            );
            sd_tx.send(true).unwrap();
        };
        let (res, ()) = tokio::join!(bot, driver);
        assert!(res.is_ok(), "shutdown 后 supervisor 应优雅退出:{res:?}");

        let mut first = target.request();
        let mut second = target.request();
        if !first.starts_with("GET ") {
            std::mem::swap(&mut first, &mut second);
        }
        for request in [&first, &second] {
            assert!(
                request.starts_with("GET /ws?bot=1"),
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

        let a_head = proxy_a.request();
        assert!(
            a_head.starts_with(&format!("CONNECT target.test:{target_port} HTTP/1.1")),
            "首连未经过代理 A:{a_head}"
        );
        let b_head = proxy_b.request();
        assert!(
            b_head.starts_with(&format!("CONNECT target.test:{target_port} HTTP/1.1")),
            "重连未经过代理 B:{b_head}"
        );
        assert_eq!(proxy_a.hits.load(Ordering::SeqCst), 1);
        assert_eq!(proxy_b.hits.load(Ordering::SeqCst), 1);
    }

    /// 代理不可用:连接 Err 带固定用户文案(不含配置路径/目标),
    /// 绝不直连目标;supervisor 持续重试不 panic,shutdown 后收敛。
    #[tokio::test]
    async fn ws_connection_fails_closed_when_proxy_unavailable() {
        use crate::net::proxy_test_support::{
            spawn_ws_target, ProxyRuntimeTestGuard, WsTargetBehavior,
        };

        let _guard = ProxyRuntimeTestGuard::new();
        let _trust = crate::net::proxy_ws::trust_test_certificate();
        crate::net::proxy::install_unavailable(
            "/Users/secret/Library/Application Support/kaya/config.toml denied".into(),
        );
        let target = spawn_ws_target(
            Some(crate::net::proxy_test_support::test_certificate()),
            WsTargetBehavior::WecomSubscribeAck,
        )
        .await;
        let cfg = WecomConfig {
            bot_id: TEST_BOT_ID.into(),
            secret: TEST_SECRET.into(),
            ws_url: Some(format!("wss://target.test:{}/ws?bot=1", target.addr.port())),
        };

        let (tx, _rx) = mpsc::unbounded_channel::<InboundMessage>();
        let (_sd_tx, mut sd_rx) = watch::channel(false);
        let error = run_connection(&cfg, &new_shared(), &tx, &mut sd_rx, None)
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

        // supervisor 不因连接失败 panic:短窗内持续重试,shutdown 后 Ok。
        let (tx, _rx) = mpsc::unbounded_channel::<InboundMessage>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let bot = run_wecom_bot(cfg, tx, sd_rx);
        let driver = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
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
