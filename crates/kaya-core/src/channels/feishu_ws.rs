//! 飞书 WS 长连接收事件(2026-08-22 自研,替代 open-lark `ws_client`)。
//!
//! 背景(排障全过程见 design doc §6):open-lark 的强类型事件反序列化把
//! `sender_id.user_id` 声明为必填 `String`,而飞书在应用未开通「获取用户
//! user ID」权限时下发 `null` → 每条 `im.message.receive_v1` 都在 SDK
//! 内部 `Failed to handle event: invalid type: null` 被丢,根本到不了
//! 业务 handler。我们自己的 `parse_feishu_event` 根本不需要 user_id。
//! SDK 的 dispatcher 没有通用/原始事件注册口(只有 typed register_*),
//! 上游 0.14.0 未修,vendor 7.5MB 过重 → 协议本身很轻(protobuf Frame、
//! ping/pong、ACK),自研收口。出站(回复卡片/文本)仍走 open-lark
//! REST(`FeishuTransport`),不受影响。
//!
//! 协议(逐行对照 open-lark 0.13.2 `ws_client/client.rs` 与
//! `frame_handler.rs` 抄录):
//!
//! 1. 端点协商:`POST https://open.feishu.cn/callback/ws/endpoint`,
//!    body `{"AppID":..,"AppSecret":..}`,header `locale: zh`;
//!    响应 `data.URL` 是 WSS 地址,`data.ClientConfig.PingInterval`
//!    是心跳间隔(秒)。
//! 2. WSS 连接;URL query 里的 `service_id` 取出,ping 帧要用。
//! 3. 每 PingInterval 秒发控制帧 ping(method=0,headers[type=ping]);
//!    任何入站帧都刷新存活时间,超过 HEARTBEAT_TIMEOUT 无帧判死,
//!    返回 Err 交给外层退避重连(feishu.rs run_feishu_bot_with_client)。
//! 4. 二进制帧 → `Frame::decode`(protobuf):method=0 控制帧(pong,
//!    payload 是 ClientConfig JSON,仅作存活证据);method=1 数据帧。
//! 5. 数据帧:payload 收齐(分包按 message_id 重组)后**按内容解析** ——
//!    先试 `parse_card_action`(card.action.trigger 卡片回调,Task 12),
//!    再试 `parse_feishu_event`(im.message.receive_v1 消息事件),都
//!    None 则忽略;不按帧头 type 早退(真机卡片帧 type 未实测,两个
//!    解析函数都校验 header.event_type,按内容最稳)。**无论解析结果
//!    如何都回 ACK**(复用入站帧,payload = `{"code":200,...}`)——
//!    SDK 在 handler 失败时回 500 导致平台反复重投,我们的 dedup 本就
//!    防重,ACK 恒 200 止住重投风暴。
//! 6. 平台 WS 级 Ping 显式回 Pong(同 SDK);Close 帧 → Err 重连;
//!    shutdown 信号 → 发 Close 帧后 Ok 退出。
//!
//! 与 SDK 路径的差异点:全程 Send(SDK 的 EventDispatcherHandler 非 Send
//! 曾迫使 run_connection 开独立 OS 线程,已删除);事件解析走与 cargo
//! test 全覆盖的同一个纯函数,无第二解析路径。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use lark_websocket_protobuf::pbbp2::{Frame, Header};
use prost::Message as _;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::feishu::{parse_card_action, parse_feishu_event, FeishuConfig, FeishuInbound};
use super::WsInbound;

/// 接收侧活性观测(2026-09-05 review):此前渠道「假显运行中」时
/// 没有任何「最后一帧是什么时候」的观测点 —— 连接级错误走
/// last_error 槽,但「连接活着却收不到事件」(平台侧订阅问题)完全
/// 无迹可寻。每次成功解码二进制帧 / 每次路由出入站事件都刷新共享
/// 的 unix 秒时间戳。
///
/// 用法(src-tauri 接线):channel_start 时 `let tracker =
/// LivenessTracker::new()`,clone 一份经
/// [`super::feishu::run_feishu_bot_with_client_live`] 传入 bot 循环,
/// 另一份存进 RuntimeHandle;channel_status 里 `tracker.snapshot()`
/// 输出两个时间戳。tracker 跨重连存活(连接死了句柄不死)。
#[derive(Clone, Debug, Default)]
pub struct LivenessTracker {
    inner: Arc<LivenessInner>,
}

#[derive(Debug, Default)]
struct LivenessInner {
    /// 最近一次成功解码二进制帧的 unix 秒(0 = 尚无)。
    last_frame_at: AtomicI64,
    /// 最近一次路由出入站事件(消息 / 卡片回调 / 不支持类型)的
    /// unix 秒(0 = 尚无)。
    last_inbound_at: AtomicI64,
}

/// 活性快照(channel_status 出参用;unix 秒,0 = 尚无)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WsLiveness {
    pub last_frame_at: i64,
    pub last_inbound_at: i64,
}

impl LivenessTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前活性快照(原子读,无锁)。
    pub fn snapshot(&self) -> WsLiveness {
        WsLiveness {
            last_frame_at: self.inner.last_frame_at.load(Ordering::Relaxed),
            last_inbound_at: self.inner.last_inbound_at.load(Ordering::Relaxed),
        }
    }

    /// 打点到站帧时间戳(2026-09-15 起 pub(crate):remote/relay_client
    /// 复用同一 tracker,不拷贝第二份)。
    pub(crate) fn note_frame(&self) {
        self.inner
            .last_frame_at
            .store(unix_now(), Ordering::Relaxed);
    }

    /// 打点到站业务事件时间戳(pub(crate) 理由同 [`Self::note_frame`])。
    pub(crate) fn note_inbound(&self) {
        self.inner
            .last_inbound_at
            .store(unix_now(), Ordering::Relaxed);
    }
}

/// unix 秒(活性观测不需要单调时钟;睡眠唤醒后墙钟跳变无妨)。
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 端点协商地址(open-lark `END_POINT_URL` 同款,硬编码官方域名)。
const ENDPOINT_URL: &str = "https://open.feishu.cn/callback/ws/endpoint";

/// 无帧存活上限(同 SDK 的 HEARTBEAT_TIMEOUT):超过即判连接死亡。
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(120);

/// WS 连接建立超时(同 wecom.rs `CONNECT_TIMEOUT` 的理由):
/// 连接器内部虽有 10s 超时,外层再包一层保证「任何实现」下对端半开
/// (不回握手指)时都不会无限挂起,shutdown 期间外层 select 等不到
/// 连接返回就无法收敛。超时按连接失败处理,走外层退避重连。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 分包重组缓存上限:防异常 sum/seq 撑大内存,超限整表清空(残包丢弃,
/// 平台会因无 ACK 重投——但我们恒 ACK,残包实际就是丢了;事件体量
/// 极小,分包几乎不出现,可接受)。
const COMBINE_CACHE_CAP: usize = 64;

/// 端点协商响应的 data 字段(字段名大写是飞书侧的 wire 格式)。
#[derive(Debug, Deserialize)]
struct EndpointData {
    #[serde(rename = "URL")]
    url: Option<String>,
    #[serde(rename = "ClientConfig")]
    client_config: Option<ClientConfig>,
}

/// 只需要 PingInterval;Reconnect* 由外层自己的退避循环负责,不采用。
#[derive(Debug, Deserialize, Clone, Copy)]
struct ClientConfig {
    #[serde(rename = "PingInterval")]
    ping_interval: i64,
}

/// 端点协商:凭据换 WSS 地址与心跳间隔。secret 只进请求 body,
/// 错误文案不含凭据。
///
/// `cfg.ws_endpoint_url` 是测试覆盖点(生产恒 None → 官方
/// [`ENDPOINT_URL`]);REST 出口仍走代理感知构造器。
async fn negotiate_endpoint(cfg: &FeishuConfig) -> Result<(String, u64), String> {
    // 应用级代理(2026-10-30):端点协商是普通 REST,走代理感知构造器;
    // 未启用代理时显式 Direct,运行态不可用 → Err(fail closed)。
    let http = crate::net::proxy_reqwest::build_reqwest12_for(
        crate::net::proxy::ProxyScope::Channels,
        reqwest::Client::builder().timeout(Duration::from_secs(15)),
    )
    .map_err(|_| crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    let endpoint = cfg.ws_endpoint_url.as_deref().unwrap_or(ENDPOINT_URL);
    negotiate_endpoint_at(&http, endpoint, &cfg.app_id, &cfg.app_secret).await
}

/// 端点协商的实际请求(测试注入点):client 与 endpoint URL 都由调用方
/// 提供 —— 生产入口 [`negotiate_endpoint`] 固定用 `ENDPOINT_URL`,测试
/// 可传本地录制 target 验证请求确实经过代理转发。
pub(crate) async fn negotiate_endpoint_at(
    http: &reqwest::Client,
    endpoint_url: &str,
    app_id: &str,
    app_secret: &str,
) -> Result<(String, u64), String> {
    let resp: Value = http
        .post(endpoint_url)
        .header("locale", "zh")
        .json(&json!({"AppID": app_id, "AppSecret": app_secret}))
        .send()
        .await
        .map_err(|e| format!("feishu ws 端点协商请求失败: {e}"))?
        .json()
        .await
        .map_err(|e| format!("feishu ws 端点协商响应解析失败: {e}"))?;
    let code = resp.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        return Err(format!(
            "feishu ws 端点协商失败: code={code} msg={}",
            resp.get("msg").and_then(Value::as_str).unwrap_or_default()
        ));
    }
    let data: EndpointData = serde_json::from_value(resp.get("data").cloned().unwrap_or_default())
        .map_err(|e| format!("feishu ws 端点协商 data 解析失败: {e}"))?;
    let url = data
        .url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| "feishu ws 端点协商未返回 URL".to_string())?;
    let ping_secs = data
        .client_config
        .map(|c| c.ping_interval)
        .filter(|p| *p > 0)
        .unwrap_or(90) as u64;
    Ok((url, ping_secs))
}

/// 从 URL query 里取一个值(service_id 是数字,不做解码)。
fn query_value<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    let prefix = format!("{key}=");
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(prefix.as_str()))
}

// ─── WS 建连:统一走应用级代理连接器(2026-10-30)──────────────
//
// 2026-08-26 B5 起这里曾支持 HTTPS_PROXY 环境代理(HTTP CONNECT 隧道,
// 2026-08-31 抽成 ws_proxy.rs 与企微共用);2026-09-09 按「用户未在 app
// 内显式配置代理时任何出口一律直连」的统一策略移除(模块整体删除)。
// 2026-10-30 应用级代理:端点协商与 WSS 升级都改走 app 内显式配置的
// 代理(`net::proxy_ws::connect_proxy_ws`),不再从环境变量隐式拾取。

/// 从帧 headers 取值。
fn header_value<'a>(headers: &'a [Header], key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.key == key)
        .map(|h| h.value.as_str())
}

/// 构造 ping 控制帧(SDK build_ping_frame 同款)。
fn ping_frame(service_id: i32) -> Frame {
    Frame {
        seq_id: 0,
        log_id: 0,
        service: service_id,
        method: 0, // Control
        headers: vec![Header {
            key: "type".to_string(),
            value: "ping".to_string(),
        }],
        payload_encoding: None,
        payload_type: None,
        payload: None,
        log_id_new: None,
    }
}

/// 代理配置代次变化期间连接需要主动退出、交给外层退避重连的固定原因
/// (Task 11:不新增第二套连接管理,复用 `reconnect_loop`)。
pub(crate) const PROXY_CHANGED_REASON: &str = "feishu ws 代理配置已变更,重连";

/// 单条 WS 连接的生命周期:协商 → 连接 → 收帧/心跳/shutdown 循环。
/// 返回 Err 由外层(feishu.rs)退避重连;shutdown 触发返回 Ok。
///
/// B4(2026-08-26):`on_connected` 在 WSS 握手成功后触发一次 —— 外层
/// 用它清掉连接级错误共享槽(status.last_error 恢复 None)。协商与
/// connect 失败都直接 return Err,天然不会误清。
///
/// 2026-09-05 review:`liveness` 接收侧活性观测(见 [`LivenessTracker`]
/// 头注释);None = 不观测(测试/CLI)。
///
/// 2026-10-30(Task 11):WSS 升级统一走 `net::proxy_ws::connect_proxy_ws`
/// (直连 / HTTP(S) CONNECT / SOCKS5 由应用代理运行态决定);连接期间
/// 订阅代理代次,变化即返回 [`PROXY_CHANGED_REASON`],由既有
/// `reconnect_loop` 完成唯一一次重连。
pub async fn run_ws_connection(
    cfg: &FeishuConfig,
    inbound_tx: &mpsc::UnboundedSender<WsInbound>,
    shutdown: &mut watch::Receiver<bool>,
    on_connected: Option<&(dyn Fn() + Send + Sync)>,
    liveness: Option<&LivenessTracker>,
) -> Result<(), String> {
    // 端点协商是普通 REST(自身走代理感知构造器);协商期间代理变化
    // 由随后的立即代次检查覆盖 —— 避免用新代理建连后又立刻收到
    // 「变化」通知,白建一条连接。
    let (url, ping_secs) = negotiate_endpoint(cfg).await?;
    let service_id: i32 = query_value(&url, "service_id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| "feishu ws URL 缺少 service_id".to_string())?;

    // 先订阅再建连:订阅前的代次变化由 `subscribe_proxy_changes_since`
    // 的 immediate 标志覆盖,建连期间的变化由 watch 唤醒覆盖。目标命中
    // 隐式直连时路由不经过代理,无需订阅(避免无关的代理设置把它打断)。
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

    let conn = tokio::time::timeout(
        CONNECT_TIMEOUT,
        crate::net::proxy_ws::connect_proxy_ws_for(crate::net::proxy::ProxyScope::Channels, &url),
    )
    .await
    .map_err(|_| format!("feishu ws 连接超时({}s)", CONNECT_TIMEOUT.as_secs()))?
    .map_err(|e| format!("feishu ws 连接失败: {e}"))?;
    eprintln!("[channel] feishu ws connected");
    if let Some(cb) = on_connected {
        cb();
    }
    let (mut sink, mut stream) = conn.split();

    let mut ping_tick = tokio::time::interval(Duration::from_secs(ping_secs));
    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    let mut last_seen = Instant::now();
    // 分包重组缓存:message_id → 按 seq 排列的分片槽位。
    let mut parts: HashMap<String, Vec<Option<Vec<u8>>>> = HashMap::new();

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                let _ = sink.send(WsMessage::Close(None)).await;
                return Ok(());
            }
            changed = crate::net::proxy_ws::wait_proxy_change(&mut proxy_changes) => {
                // 代理代次变化 → 只退出本条连接,由外层 reconnect_loop
                // 的退避重连拉一条新连接(唯一一次,不会自建第二套循环)。
                if !changed {
                    return Err("feishu ws 代理配置监听已关闭".to_string());
                }
                let _ = sink.send(WsMessage::Close(None)).await;
                return Err(PROXY_CHANGED_REASON.to_string());
            }
            _ = ping_tick.tick() => {
                if let Err(e) = sink
                    .send(WsMessage::Binary(
                        ping_frame(service_id).encode_to_vec().into(),
                    ))
                    .await
                {
                    return Err(format!("feishu ws 发送 ping 失败: {e}"));
                }
            }
            _ = watchdog.tick() => {
                if last_seen.elapsed() > HEARTBEAT_TIMEOUT {
                    return Err("feishu ws 心跳超时,判定连接死亡".to_string());
                }
            }
            item = stream.next() => {
                let msg = match item {
                    None => return Err("feishu ws 连接已关闭".to_string()),
                    Some(Err(e)) => return Err(format!("feishu ws 读帧失败: {e}")),
                    Some(Ok(m)) => m,
                };
                last_seen = Instant::now();
                match msg {
                    WsMessage::Ping(d) => {
                        if let Err(e) = sink.send(WsMessage::Pong(d)).await {
                            return Err(format!("feishu ws 回 Pong 失败: {e}"));
                        }
                    }
                    WsMessage::Binary(d) => {
                        let frame = match Frame::decode(&*d) {
                            Ok(f) => f,
                            Err(e) => {
                                // 2026-09-05 review:毒帧断开重连此前零
                                // 日志 —— 毒帧重连风暴完全无迹可循。
                                // 节流落 app_log(60s 同文本一行)。
                                super::log_channel_warn(
                                    "feishu_frame_decode_failed",
                                    "feishu_frame_decode_failed",
                                    json!({
                                        "channel": "feishu",
                                        "error": format!("feishu ws 帧解码失败,断开重连: {e}"),
                                    }),
                                )
                                .await;
                                return Err(format!("feishu ws 帧解码失败: {e}"));
                            }
                        };
                        // 活性观测:成功解码的二进制帧(控制帧 pong 也算)。
                        if let Some(l) = liveness {
                            l.note_frame();
                        }
                        if frame.method == 1 {
                            handle_data_frame(frame, inbound_tx, &mut sink, &mut parts, liveness).await?;
                        }
                        // method=0 控制帧(pong)只是存活证据,last_seen 已刷新。
                    }
                    WsMessage::Close(_) => {
                        return Err("feishu ws 收到 Close 帧".to_string());
                    }
                    _ => {}
                }
            }
        }
    }
}

/// 处理数据帧:分包重组 → 按内容解析入站(消息事件 / 卡片回调)→ 恒
/// 200 ACK 止重投。
///
/// 2026-09-05 review 观测补全:
/// - 分包重组缓存超限整表清空 → warn 级 app_log(此前零日志);
/// - sender.open_id 为 null 的丢弃 → 节流 app_log(此前零留痕);
/// - 双 parse 全 miss(既非消息也非卡片回调)→ 节流 app_log,带
///   event_type(卡片回调形状漂移时这是唯一线索);
/// - 路由出入站事件 → 刷新 liveness.last_inbound_at。
async fn handle_data_frame(
    mut frame: Frame,
    inbound_tx: &mpsc::UnboundedSender<WsInbound>,
    sink: &mut futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<crate::net::proxy_ws::BoxedProxyStream>,
        WsMessage,
    >,
    parts: &mut HashMap<String, Vec<Option<Vec<u8>>>>,
    liveness: Option<&LivenessTracker>,
) -> Result<(), String> {
    let mut cache_cleared = false;
    let Some(payload) = take_full_payload(&mut frame, parts, &mut cache_cleared) else {
        return Ok(()); // 分包未收齐,等后续帧
    };
    if cache_cleared {
        // 重组缓存整表清空(见 COMBINE_CACHE_CAP 注释):残包实际丢弃,
        // 留一行 warn(此前零日志,排查「偶发丢事件」无线索)。
        super::log_channel_warn(
            "feishu_combine_cache_cleared",
            "feishu_combine_cache_cleared",
            json!({
                "channel": "feishu",
                "error": format!("分包重组缓存超 {COMBINE_CACHE_CAP} 条,整表清空(残包丢弃)"),
            }),
        )
        .await;
    }

    match dispatch_payload(&payload, inbound_tx) {
        DispatchNote::Routed => {
            if let Some(l) = liveness {
                l.note_inbound();
            }
        }
        DispatchNote::DroppedMissingSender => {
            // sender.open_id 为 null:应用未开通「获取用户 user ID」
            // 权限。准入无从判定只能丢弃,但必须留痕(此前零观测)。
            super::log_channel_warn(
                "feishu_event_missing_sender",
                "feishu_event_missing_sender",
                json!({
                    "channel": "feishu",
                    "error": "消息事件 sender.open_id 为 null,已丢弃(应用需开通「获取用户 user ID」权限)",
                }),
            )
            .await;
        }
        DispatchNote::Ignored(event_type) => {
            // 双 parse 全 miss:既非消息事件也非卡片回调。形状漂移
            // (如卡片回调换了 event_type)时这是唯一线索。
            super::log_channel_warn(
                "feishu_event_unrecognized",
                "feishu_event_unrecognized",
                json!({
                    "channel": "feishu",
                    "error": format!(
                        "无法识别的事件(既非消息事件也非卡片回调): event_type={}",
                        event_type.as_deref().unwrap_or("<none>")
                    ),
                }),
            )
            .await;
        }
    }

    // ACK:复用入站帧(保留 message_id 等头),payload 恒 200 —— SDK 在
    // handler 失败时回 500 引发平台反复重投;dedup 已防重,恒 200 止风暴。
    frame.payload = Some(
        serde_json::to_vec(&json!({"code": 200, "headers": {}, "data": []})).unwrap_or_default(),
    );
    sink.send(WsMessage::Binary(frame.encode_to_vec().into()))
        .await
        .map_err(|e| format!("feishu ws 发送 ACK 失败: {e}"))
}

/// dispatch_payload 的处理结果(2026-09-05 review):handle_data_frame
/// 据此做节流观测与活性打点;dispatch_payload 本体保持同步纯函数
/// (离线单测不需要 tokio runtime / HOME)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DispatchNote {
    /// 已入站(消息 / 卡片回调 / 不支持类型)。
    Routed,
    /// 消息事件但 sender.open_id 缺失/null:准入无从判定,丢弃。
    DroppedMissingSender,
    /// 双 parse 全 miss:载荷里的 header.event_type(若可解析)。
    Ignored(Option<String>),
}

/// payload → 入站多路(Task 12,2026-08-22):先尝试卡片回调
/// (`parse_card_action`),再尝试消息事件(`parse_feishu_event`),都
/// None 则忽略。
///
/// **不再按帧头 `type` 早退**:Task 12 前 `type != "event"` 直接 return,
/// 但卡片回调的真机帧类型未实测(T11 人工 gate 未执行,type 可能是
/// "card" 也可能是 "event")——两个解析函数都先校验
/// `header.event_type`,按内容解析最稳,误判为零。抽成纯函数以便离线
/// 单测两路分发(handle_data_frame 需要真实 WS sink 无法离线构造)。
///
/// 2026-09-05 review:返回值从 `()` 改为 [`DispatchNote`] —— 双 parse
/// 全 miss / open_id null 丢弃 / 不支持类型三种此前零留痕的路径由
/// 调用方(handle_data_frame,async)做节流 app_log 与活性打点。
fn dispatch_payload(payload: &[u8], inbound_tx: &mpsc::UnboundedSender<WsInbound>) -> DispatchNote {
    let Ok(text) = String::from_utf8(payload.to_vec()) else {
        return DispatchNote::Ignored(None); // 非 UTF-8(理论上不会出现):忽略,ACK 照回
    };
    if let Some(action) = parse_card_action(&text) {
        let _ = inbound_tx.send(WsInbound::Card(action));
        return DispatchNote::Routed;
    }
    match parse_feishu_event(&text) {
        Some(FeishuInbound::Message(im)) => {
            let _ = inbound_tx.send(WsInbound::Message(im));
            DispatchNote::Routed
        }
        Some(FeishuInbound::Unsupported(u)) => {
            // 不支持的消息类型(2026-09-05 review):入站给接线层
            // 回复提示文本(per-chat 冷却,见 mod.rs WsInbound 注释)。
            let _ = inbound_tx.send(WsInbound::Unsupported(u));
            DispatchNote::Routed
        }
        Some(FeishuInbound::MissingSender) => DispatchNote::DroppedMissingSender,
        None => {
            // 提取 event_type 供调用方留痕(平台形状漂移的唯一线索)。
            let event_type = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
                v.get("header")?
                    .get("event_type")?
                    .as_str()
                    .map(str::to_string)
            });
            DispatchNote::Ignored(event_type)
        }
    }
}

/// 取出完整 payload:无分包头(sum ≤ 1)直接取;有分包按 message_id 缓存,
/// 收齐后按 seq 序拼接返回;未收齐返回 None。
///
/// 2026-09-05 review:重组缓存超 [`COMBINE_CACHE_CAP`] 整表清空时置
/// `cache_cleared` = true(此前零日志)—— 本函数保持同步纯函数,
/// 留痕由调用方(handle_data_frame,async)负责。
fn take_full_payload(
    frame: &mut Frame,
    parts: &mut HashMap<String, Vec<Option<Vec<u8>>>>,
    cache_cleared: &mut bool,
) -> Option<Vec<u8>> {
    let sum: usize = header_value(&frame.headers, "sum")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let payload = frame.payload.take()?;
    if sum <= 1 {
        return Some(payload);
    }
    let seq: usize = header_value(&frame.headers, "seq")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if seq >= sum {
        return None; // 异常分片,丢弃
    }
    let msg_id = header_value(&frame.headers, "message_id")
        .unwrap_or_default()
        .to_string();
    if parts.len() >= COMBINE_CACHE_CAP {
        parts.clear(); // 见 COMBINE_CACHE_CAP 注释
        *cache_cleared = true;
    }
    let slots = parts.entry(msg_id).or_insert_with(|| vec![None; sum]);
    if slots.len() != sum {
        *slots = vec![None; sum]; // 同 id 但 sum 变了,重置
    }
    slots[seq] = Some(payload);
    if slots.iter().all(Option::is_some) {
        let mut full = Vec::new();
        for slot in slots.iter_mut() {
            full.extend_from_slice(&slot.take().unwrap());
        }
        Some(full)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with(sum: Option<usize>, seq: usize, msg_id: &str, payload: &[u8]) -> Frame {
        let mut headers = vec![Header {
            key: "type".to_string(),
            value: "event".to_string(),
        }];
        if let Some(s) = sum {
            headers.push(Header {
                key: "sum".to_string(),
                value: s.to_string(),
            });
            headers.push(Header {
                key: "seq".to_string(),
                value: seq.to_string(),
            });
            headers.push(Header {
                key: "message_id".to_string(),
                value: msg_id.to_string(),
            });
        }
        Frame {
            seq_id: 0,
            log_id: 0,
            service: 0,
            method: 1,
            headers,
            payload_encoding: None,
            payload_type: None,
            payload: Some(payload.to_vec()),
            log_id_new: None,
        }
    }

    #[test]
    fn single_packet_passthrough() {
        let mut parts = HashMap::new();
        let mut cleared = false;
        let mut f = frame_with(None, 0, "m1", b"hello");
        assert_eq!(
            take_full_payload(&mut f, &mut parts, &mut cleared),
            Some(b"hello".to_vec())
        );
        assert!(parts.is_empty(), "单包不应留缓存");
        assert!(!cleared);
    }

    #[test]
    fn multi_packet_reassembles_in_order() {
        let mut parts = HashMap::new();
        let mut cleared = false;
        // 乱序到达:seq=1 先到
        let mut f1 = frame_with(Some(3), 1, "m9", b"bb");
        assert_eq!(take_full_payload(&mut f1, &mut parts, &mut cleared), None);
        let mut f0 = frame_with(Some(3), 0, "m9", b"aa");
        assert_eq!(take_full_payload(&mut f0, &mut parts, &mut cleared), None);
        let mut f2 = frame_with(Some(3), 2, "m9", b"cc");
        assert_eq!(
            take_full_payload(&mut f2, &mut parts, &mut cleared),
            Some(b"aabbcc".to_vec()),
            "收齐后按 seq 序拼接"
        );
        assert!(!cleared);
    }

    #[test]
    fn out_of_range_seq_dropped() {
        let mut parts = HashMap::new();
        let mut cleared = false;
        let mut f = frame_with(Some(2), 5, "m1", b"x");
        assert_eq!(take_full_payload(&mut f, &mut parts, &mut cleared), None);
    }

    /// 2026-09-05 review:重组缓存超 COMBINE_CACHE_CAP 整表清空时
    /// 置 cache_cleared 标记(handle_data_frame 据此落 warn 级
    /// app_log,此前零日志)。
    #[test]
    fn combine_cache_overflow_sets_cleared_flag() {
        let mut parts = HashMap::new();
        let mut cleared = false;
        // 塞满缓存(每条一个占位槽)。
        for i in 0..COMBINE_CACHE_CAP {
            let mut f = frame_with(Some(2), 0, &format!("m{i}"), b"x");
            assert!(take_full_payload(&mut f, &mut parts, &mut cleared).is_none());
        }
        assert_eq!(parts.len(), COMBINE_CACHE_CAP);
        assert!(!cleared, "未满时不应置位");
        // 第 CAP+1 条触发整表清空 + 置位。
        let mut f = frame_with(Some(2), 0, "m-overflow", b"x");
        assert!(take_full_payload(&mut f, &mut parts, &mut cleared).is_none());
        assert!(cleared, "超限整表清空必须置 cache_cleared");
        assert_eq!(parts.len(), 1, "清空后只剩新条目");
    }

    #[test]
    fn query_value_extracts_service_id() {
        let url = "wss://msg-frontier.feishu.cn/ws/v2?fpid=493&aid=1&service_id=33554678&ticket=x";
        assert_eq!(query_value(url, "service_id"), Some("33554678"));
        assert_eq!(query_value(url, "missing"), None);
        assert_eq!(query_value("wss://x/ws", "service_id"), None);
    }

    // ── B5(2026-08-26)HTTPS_PROXY CONNECT 隧道相关单测曾移至
    // ws_proxy.rs;2026-09-09 代理统一策略移除该模块后一并删除。───────

    #[test]
    fn ping_frame_is_control_with_type_header() {
        let f = ping_frame(42);
        assert_eq!(f.method, 0);
        assert_eq!(f.service, 42);
        assert_eq!(header_value(&f.headers, "type"), Some("ping"));
    }

    // ── Task 12:dispatch_payload 两路分发(消息事件 vs 卡片回调)──────

    /// event payload 是 card.action.trigger 时走 Card 分支(无论帧头
    /// type 是 "event" 还是 "card" —— dispatch 只看 payload 内容)。
    #[test]
    fn card_action_payload_dispatches_to_card_variant() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WsInbound>();
        let payload = include_str!("testdata/feishu_card_action.json");
        let note = dispatch_payload(payload.as_bytes(), &tx);
        assert_eq!(note, DispatchNote::Routed);
        match rx.try_recv().expect("card 回调必须入站") {
            WsInbound::Card(action) => {
                assert_eq!(action.operator_open_id, "ou_test_operator");
                assert!(action.fingerprint.contains("\"d\":\"allow\""));
                assert_eq!(action.open_chat_id.as_deref(), Some("oc_test_chat"));
                // 2026-09-06:平台回调令牌(幂等去重 key,任务 3a)。
                assert_eq!(action.token.as_deref(), Some("ct_test_callback_token"));
            }
            WsInbound::Message(_) => panic!("card.action.trigger 不得走 Message 分支"),
            WsInbound::Unsupported(_) => panic!("card.action.trigger 不得走 Unsupported 分支"),
        }
        assert!(rx.try_recv().is_err(), "一条 payload 只入站一次");
    }

    /// 消息事件仍走 Message 分支;两者都不匹配的 payload 返回
    /// Ignored(带 event_type,供 handle_data_frame 留痕 ——
    /// 2026-09-05 review,此前静默)。
    #[test]
    fn message_payload_dispatches_to_message_variant() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WsInbound>();
        let payload = include_str!("testdata/feishu_text_event.json");
        let note = dispatch_payload(payload.as_bytes(), &tx);
        assert_eq!(note, DispatchNote::Routed);
        match rx.try_recv().expect("消息事件必须入站") {
            WsInbound::Message(im) => assert_eq!(im.text, "帮我看看构建日志"),
            WsInbound::Card(_) => panic!("im.message.receive_v1 不得走 Card 分支"),
            WsInbound::Unsupported(_) => panic!("文本消息不得走 Unsupported 分支"),
        }
        // 既非消息事件也非卡片回调 → Ignored,且带出 event_type 线索
        // (ACK 由 handle_data_frame 照回)。
        let note = dispatch_payload(
            br#"{"header":{"event_type":"im.message.message_read_v1"},"event":{}}"#,
            &tx,
        );
        assert_eq!(
            note,
            DispatchNote::Ignored(Some("im.message.message_read_v1".into())),
            "Ignored 必须带 event_type 供留痕"
        );
        let note = dispatch_payload(b"not json", &tx);
        assert_eq!(note, DispatchNote::Ignored(None));
        assert!(rx.try_recv().is_err());
    }

    /// 2026-09-05 review:不支持的消息类型(image)入站为
    /// WsInbound::Unsupported(带齐 chat/msg_type/sender,接线层回复
    /// 提示用);open_id 为 null 的消息返回 DroppedMissingSender
    /// (丢弃 + 留痕,此前零观测)。
    #[test]
    fn unsupported_and_missing_sender_payloads_are_distinguished() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WsInbound>();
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
        let note = dispatch_payload(image.as_bytes(), &tx);
        assert_eq!(note, DispatchNote::Routed);
        match rx.try_recv().expect("image 必须以 Unsupported 入站") {
            WsInbound::Unsupported(u) => {
                assert_eq!(u.msg_type, "image");
                assert_eq!(u.chat_id, "oc_x");
                assert_eq!(u.sender, "ou_x");
            }
            WsInbound::Message(_) => panic!("image 不得走 Message 分支"),
            WsInbound::Card(_) => panic!("image 不得走 Card 分支"),
        }

        // open_id 为 null:DroppedMissingSender,不入站。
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
        let note = dispatch_payload(null_sender.as_bytes(), &tx);
        assert_eq!(note, DispatchNote::DroppedMissingSender);
        assert!(rx.try_recv().is_err(), "MissingSender 不得入站");
    }

    /// 2026-09-05 review:LivenessTracker 的打点与快照(note_* 是
    /// crate 内私有,这里直接测公开行为)。
    #[test]
    fn liveness_tracker_records_timestamps() {
        let t = LivenessTracker::new();
        assert_eq!(t.snapshot(), WsLiveness::default(), "初始全零");
        t.note_frame();
        let s1 = t.snapshot();
        assert!(s1.last_frame_at > 0, "打点帧时间戳");
        assert_eq!(s1.last_inbound_at, 0, "入站时间戳未动");
        t.note_inbound();
        let s2 = t.snapshot();
        assert!(s2.last_inbound_at > 0);
        // clone 共享同一份内部状态(跨重连存活的语义基础)。
        let t2 = t.clone();
        assert_eq!(t2.snapshot(), s2);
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
    /// 变化后既有 `reconnect_loop` 只建一条新连接(新代理),不重复重连。
    #[tokio::test]
    async fn ws_connection_uses_proxy_and_reconnects_once_on_generation_change() {
        use crate::net::proxy::{install, ProxyProtocol};
        use crate::net::proxy_test_support::{
            resolved, spawn_http_proxy, spawn_ws_target, ProxyAuth, ProxyRuntimeTestGuard,
            WsTargetBehavior,
        };
        use std::sync::atomic::Ordering;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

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
        let endpoint = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/callback/ws/endpoint"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "URL": format!("wss://target.test:{target_port}/callback/ws?service_id=7&token=abc"),
                    "ClientConfig": { "PingInterval": 90 },
                },
            })))
            .expect(2)
            .mount(&endpoint)
            .await;

        let cfg = FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "secret".into(),
            base_url: None,
            ws_endpoint_url: Some(format!("{}/callback/ws/endpoint", endpoint.uri())),
            locale: crate::llm::locale::Locale::default(),
        };
        let client = Arc::new(
            super::super::feishu::build_lark_client(&cfg).expect("proxy-enabled lark client"),
        );
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (sd_tx, sd_rx) = watch::channel(false);
        let bot = super::super::feishu::run_feishu_bot_with_client_live(
            client, cfg, tx, sd_rx, None, None,
        );
        let driver = async {
            wait_for(
                || target.active.load(Ordering::SeqCst) == 1,
                "首条 WSS 连接",
            )
            .await;
            install(resolved(ProxyProtocol::Http, proxy_b.addr.port()));
            wait_for(|| target.hits.load(Ordering::SeqCst) == 2, "代理变更后重连").await;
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

        // 两条握手请求的路径/query/Host 原样保留(连接器不改写请求)。
        let mut first = target.request();
        let mut second = target.request();
        if !first.starts_with("GET ") {
            std::mem::swap(&mut first, &mut second);
        }
        for request in [&first, &second] {
            assert!(
                request.starts_with("GET /callback/ws?service_id=7&token=abc"),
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
            assert!(
                request.contains("\nsec-websocket-version: 13"),
                "Sec-WebSocket-Version 头缺失:{request}"
            );
        }

        // 两条连接分别经代理 A / B 的 CONNECT 隧道(未走直连)。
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
        endpoint.verify().await;
        drop(target);
    }

    /// 代理不可用时 fail closed(固定用户文案,不含配置路径/目标)且
    /// 绝不直连目标;supervisor 不 panic,shutdown 后正常收敛。
    #[tokio::test]
    async fn ws_connection_fails_closed_when_proxy_unavailable() {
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

        let cfg = FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "secret".into(),
            base_url: None,
            // 协商 HTTP 出口本身也走代理构造器:不可用时在此 fail closed。
            ws_endpoint_url: Some(format!(
                "wss://target.test:{}/callback/ws?service_id=7",
                target.addr.port()
            )),
            locale: crate::llm::locale::Locale::default(),
        };
        let (tx, _rx) = mpsc::unbounded_channel::<WsInbound>();
        let (_sd_tx, mut sd_rx) = watch::channel(false);
        let error = run_ws_connection(&cfg, &tx, &mut sd_rx, None, None)
            .await
            .unwrap_err();
        assert_eq!(error, crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE);
        assert!(!error.contains("/Users/secret"), "配置路径泄漏:{error}");
        assert!(!error.contains("target.test"), "目标泄漏:{error}");
        assert_eq!(
            target.hits.load(Ordering::SeqCst),
            0,
            "代理不可用时绝不能直连目标"
        );
        drop(target);
    }
}
