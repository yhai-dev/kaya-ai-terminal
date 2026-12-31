//! relay 真机 live 联调测试(2026-09-15):kaya 客户端 ↔ 云端 relay
//! 服务端(显式配置目标环境)的端到端协议契约。
//!
//! 默认全部跳过 —— 置 `KAYA_LIVE_RELAY_TESTS=1` 且提供
//! `KAYA_RELAY_LIVE_USERS_BASE` 与 `KAYA_RELAY_LIVE_ACCESS_TOKEN` 才执行
//! (与 `KAYA_LIVE_AGENT_TESTS` / `TEST_MODE=live` 同惯例):
//!
//! ```sh
//! KAYA_LIVE_RELAY_TESTS=1 \
//! KAYA_RELAY_LIVE_USERS_BASE="https://<your-relay-host>" \
//! KAYA_RELAY_LIVE_ACCESS_TOKEN="<JWT access_token>" \
//! cargo test -p kaya-core --test relay_live -- --nocapture
//! ```
//!
//! 覆盖动机:单元 / 集成测试全部打 in-process mock_relay,真实服务端的
//! nginx 路由 / Origin 校验 / ticket 签发与验签 / presence LWT / 帧路由
//! 这些「部署形态」行为没有任何锁定 —— 服务端实现漂移(aud 错、字段名
//! 漂移、限流误伤)会到用户手里才暴露。
//!
//! 双侧分工:
//! - device 侧用**真实** `RelayTransport`(hello / 重连 / 分级出站全走真
//!   代码),只注入静态 ticket;
//! - browser 侧用裸 WS 客户端按规格 §6 逐字段断言(serde_json::Value 层
//!   断言,不复用 kaya 协议类型 —— 否则两侧同错时测不出来)。
//!
//! 2026-10-16(跨机协同 Task 13):新增 `peer_directed_hello_is_stamped_by_server`
//! —— 两台真实 RelayTransport(不同 device_id)同房,A 定向发
//! PeerFrame::Hello 且恶意自填 from_device_id,B 侧断言服务端盖章覆写 +
//! target=收件人(relay delta spec 改动 1/2 的联调验证)。**依赖 staging
//! 已部署 delta 改动;未部署时该用例红(定向帧到不了 device / 身份不被
//! 覆写),这是联调信号而非客户端回归。**
//!
//! 时序纪律(三反模式 §1):所有等待走 tokio::time::timeout  generous 上界,
//! 无任何绝对墙钟调用次数断言。

use futures_util::{SinkExt, StreamExt};
use kaya_core::llm::events::LlmEvent;
use kaya_core::remote::protocol::{
    AppFrame, DownPayload, EventPayload, SessionsListPayload, UpPayload,
};
use kaya_core::remote::relay_client::{RelayTransport, RelayTransportConfig, TokenProvider};
use kaya_core::remote::transport::{RemoteTransport, TransportStatus};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const LIVE_FLAG: &str = "KAYA_LIVE_RELAY_TESTS";
const TOKEN_ENV: &str = "KAYA_RELAY_LIVE_ACCESS_TOKEN";
const USERS_BASE_ENV: &str = "KAYA_RELAY_LIVE_USERS_BASE";
/// 单步等待上界(staging 跨网 + 冷启动余量;不是性能断言)。
const STEP: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveCfg {
    users_base: String,
    access_token: String,
}

fn parse_live_cfg(
    live_flag: bool,
    token: Option<String>,
    users_base: Option<String>,
) -> Result<Option<LiveCfg>, String> {
    if !live_flag {
        return Ok(None);
    }
    let access_token = token
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{LIVE_FLAG}=1 时必须提供非空的 {TOKEN_ENV}"))?;
    let users_base = users_base
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{LIVE_FLAG}=1 时必须提供非空的 {USERS_BASE_ENV}"))?;
    Ok(Some(LiveCfg {
        users_base,
        access_token,
    }))
}

fn live_cfg() -> Option<LiveCfg> {
    parse_live_cfg(
        std::env::var_os(LIVE_FLAG).is_some(),
        std::env::var(TOKEN_ENV).ok(),
        std::env::var(USERS_BASE_ENV).ok(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn parse_live_cfg_enforces_required_env_vars() {
    assert_eq!(parse_live_cfg(false, None, None), Ok(None));
    assert_eq!(
        parse_live_cfg(
            false,
            Some("tok".into()),
            Some("https://example.test".into())
        ),
        Ok(None)
    );
    assert!(
        parse_live_cfg(true, None, Some("https://example.test".into()))
            .unwrap_err()
            .contains(TOKEN_ENV)
    );
    assert!(parse_live_cfg(
        true,
        Some("   ".into()),
        Some("https://example.test".into())
    )
    .unwrap_err()
    .contains(TOKEN_ENV));
    assert!(parse_live_cfg(true, Some("tok".into()), None)
        .unwrap_err()
        .contains(USERS_BASE_ENV));
    assert!(parse_live_cfg(true, Some("tok".into()), Some("  ".into()))
        .unwrap_err()
        .contains(USERS_BASE_ENV));
    assert_eq!(
        parse_live_cfg(
            true,
            Some("  tok-1  ".into()),
            Some("  https://relay.example.test  ".into())
        ),
        Ok(Some(LiveCfg {
            users_base: "https://relay.example.test".into(),
            access_token: "tok-1".into(),
        }))
    );
}

// ─── HTTP:POST /relay/ticket ────────────────────────────────────────────────

/// 取票结果:(ticket, ws_url)。
async fn fetch_ticket(cfg: &LiveCfg, bearer: &str) -> Result<(String, String), String> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(|e| format!("reqwest build: {e}"))?;
    let url = format!("{}/relay/ticket", cfg.users_base.trim_end_matches('/'));
    let resp = http
        .post(&url)
        .bearer_auth(bearer)
        .send()
        .await
        .map_err(|e| format!("POST {url} 请求失败: {e}"))?;
    let status = resp.status().as_u16();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("ticket 响应非 JSON(HTTP {status}): {e}"))?;
    if status != 200 {
        return Err(format!(
            "HTTP {status}: {}",
            serde_json::to_string(&body).unwrap_or_default()
        ));
    }
    // yunhou envelope 惯例:code/data/message;规格 §3.1 data 含 ticket + ws_url。
    let code = body["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(format!("envelope code={code}: {body}"));
    }
    let ticket = body["data"]["ticket"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("data.ticket 缺失: {body}"))?
        .to_string();
    let ws_url = body["data"]["ws_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("data.ws_url 缺失: {body}"))?
        .to_string();
    Ok((ticket, ws_url))
}

// ─── 裸 WS 客户端(browser 角色 / 负向用例的 device 角色)─────────────────────

struct RawWs {
    sink: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        WsMessage,
    >,
    stream: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
}

impl RawWs {
    async fn connect(ws_url: &str) -> Self {
        install_crypto_provider();
        let (ws, resp) = tokio::time::timeout(STEP, tokio_tungstenite::connect_async(ws_url))
            .await
            .expect("WS connect 超时")
            .unwrap_or_else(|e| panic!("WS connect {ws_url} 失败: {e}"));
        assert_eq!(
            resp.status().as_u16(),
            101,
            "WS upgrade 应 101,got {}",
            resp.status()
        );
        let (sink, stream) = ws.split();
        Self { sink, stream }
    }

    async fn send_json(&mut self, v: &Value) {
        self.sink
            .send(WsMessage::Text(v.to_string().into()))
            .await
            .expect("WS 发送失败");
    }

    /// 读下一帧并解析为 JSON;Ping 显式回 Pong(split 后 tungstenite 自动
    /// 排的 pong 没有写侧驱动不会发出,relay 90s 读看门狗依赖它);
    /// Pong / Binary 跳过。WS Close 帧返回 None。
    async fn recv_json(&mut self) -> Option<Value> {
        loop {
            let msg = tokio::time::timeout(STEP, self.stream.next())
                .await
                .expect("WS 读超时")?;
            match msg {
                Ok(WsMessage::Text(t)) => {
                    let v: Value = serde_json::from_str(&t).expect("relay 帧非 JSON");
                    return Some(v);
                }
                Ok(WsMessage::Ping(d)) => {
                    self.sink
                        .send(WsMessage::Pong(d))
                        .await
                        .expect("回 Pong 失败");
                }
                Ok(WsMessage::Pong(_)) | Ok(WsMessage::Binary(_)) => continue,
                Ok(WsMessage::Close(_)) => return None,
                Ok(other) => panic!("意外 WS 帧: {other:?}"),
                Err(e) => panic!("WS 读错误: {e}"),
            }
        }
    }

    /// 读下一帧并要求它就是 closed(recv_type 把 closed 当异常,等 closed
    /// 的负向用例走这里)。返回该帧。
    async fn recv_closed(&mut self) -> Value {
        let v = self.recv_json().await.expect("WS 已关闭,未收到 closed 帧");
        assert_eq!(v["type"], "closed", "期望 closed 帧,got: {v}");
        v
    }

    /// 读到指定 type 的信封为止(返回该帧);途中收到 closed 直接 panic
    /// (带 reason,便于定位)。
    async fn recv_type(&mut self, want: &str) -> Value {
        loop {
            let v = self.recv_json().await.expect("WS 已关闭,未等到目标帧");
            let ty = v["type"].as_str().unwrap_or("");
            if ty == "closed" {
                panic!("等 {want} 途中收到 closed: {v}");
            }
            if ty == want {
                return v;
            }
        }
    }
}

fn hello_device(ticket: &str, device_id: &str) -> Value {
    json!({
        "v": 1, "type": "hello", "ticket": ticket, "role": "device",
        "device_id": device_id, "device_name": "kaya-live-test",
        "app_version": "0.0.0-live",
    })
}

fn hello_client(ticket: &str, client_id: &str) -> Value {
    json!({
        "v": 1, "type": "hello", "ticket": ticket, "role": "client",
        "client_id": client_id, "client_name": "relay-live-test",
    })
}

fn uniq(prefix: &str) -> String {
    format!(
        "{}-{:08x}",
        prefix,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
            ^ std::process::id().wrapping_mul(2654435761)
    )
}

/// 裸 WS 客户端(tokio-tungstenite + rustls)要求进程级 CryptoProvider:
/// 依赖图里 ring 与 aws-lc-rs 同时存在时 rustls 拒绝自动选择(真 app 由
/// src-tauri lib.rs 安装,测试二进制要自己装;重复 install 返回 Err,忽略)。
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

// ─── 用例 ───────────────────────────────────────────────────────────────────

/// §3.1:有效 access_token → 200 + ticket + ws_url;无效 token → 401。
#[tokio::test]
async fn ticket_issue_ok_and_unauthorized() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token)
        .await
        .expect("有效 token 取票应成功(403 = 该账号无付费权限,先解决 entitlement)");
    assert!(
        !ticket.is_empty() && ws_url.starts_with("wss://"),
        "ws_url: {ws_url}"
    );

    let err = fetch_ticket(&cfg, "definitely-not-a-jwt")
        .await
        .expect_err("垃圾 token 应 401");
    assert!(err.starts_with("HTTP 401"), "got: {err}");
}

/// §6.2 hello_ok 形状:room_devices 全量表 + server_time;device 自己的
/// 注册信息应出现在房间表里。
#[tokio::test]
async fn hello_ok_shape_matches_spec() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let device_id = uniq("liveDev");
    let mut ws = RawWs::connect(&ws_url).await;
    ws.send_json(&hello_device(&ticket, &device_id)).await;
    let ok = ws.recv_type("hello_ok").await;
    assert_eq!(ok["v"], 1, "hello_ok.v: {ok}");
    assert!(
        ok["server_time"].as_i64().unwrap_or(0) > 1_700_000_000,
        "server_time 应为 unix 秒: {ok}"
    );
    let devices = ok["room_devices"]
        .as_array()
        .expect("room_devices 应为数组");
    let me = devices
        .iter()
        .find(|d| d["device_id"] == device_id)
        .unwrap_or_else(|| panic!("room_devices 应含自己: {ok}"));
    assert_eq!(me["device_name"], "kaya-live-test", "{me}");
    assert_eq!(me["app_version"], "0.0.0-live", "{me}");
    assert!(me["connected_at"].as_i64().unwrap_or(0) > 0, "{me}");
}

/// §7:hello 携带无效 ticket → closed reason=auth → WS 关闭。
#[tokio::test]
async fn hello_bad_ticket_closed_auth() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    // ws_url 从合法取票拿(不连第二条 WS 也可以,但顺手验证了 ws_url 可用)。
    let (_ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let mut ws = RawWs::connect(&ws_url).await;
    ws.send_json(&hello_device("forged-ticket", &uniq("liveDev")))
        .await;
    let closed = ws.recv_closed().await;
    assert_eq!(closed["reason"], "auth", "{closed}");
}

/// §6:不认识的协议版本 → closed reason=protocol。
#[tokio::test]
async fn hello_unknown_version_closed_protocol() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let mut ws = RawWs::connect(&ws_url).await;
    let mut hello = hello_device(&ticket, &uniq("liveDev"));
    hello["v"] = json!(999);
    ws.send_json(&hello).await;
    let closed = ws.recv_closed().await;
    assert_eq!(closed["reason"], "protocol", "{closed}");
}

/// §6.2:client 指定的 device 不在线 → undeliverable(只回发送方)。
#[tokio::test]
async fn undeliverable_for_offline_device() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let mut ws = RawWs::connect(&ws_url).await;
    ws.send_json(&hello_client(&ticket, &uniq("liveCli"))).await;
    ws.recv_type("hello_ok").await;
    ws.send_json(&json!({
        "v": 1, "type": "app", "target_device_id": "no-such-device",
        "payload": {"kind": "cmd", "cmd_id": "c-x", "cmd": "ping"},
    }))
    .await;
    let u = ws.recv_type("undeliverable").await;
    assert_eq!(u["target_device_id"], "no-such-device", "{u}");
}

/// §7:renew 成功 → 连接保持可用(renew 后再跑通一次 app 路由)。
#[tokio::test]
async fn renew_keeps_connection() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let device_id = uniq("liveDev");
    let mut dev = RawWs::connect(&ws_url).await;
    dev.send_json(&hello_device(&ticket, &device_id)).await;
    dev.recv_type("hello_ok").await;

    // 取第二张票做 renew(同用户,票按 user 签发)。
    let (ticket2, _) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    dev.send_json(&json!({"v": 1, "type": "renew", "ticket": ticket2}))
        .await;

    // renew 后连接应仍可用:browser 发 ping cmd,device 应收到。
    let (cticket, _) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let mut cli = RawWs::connect(&ws_url).await;
    cli.send_json(&hello_client(&cticket, &uniq("liveCli")))
        .await;
    cli.recv_type("hello_ok").await;
    cli.send_json(&json!({
        "v": 1, "type": "app", "target_device_id": device_id,
        "payload": {"kind": "cmd", "cmd_id": "c-renew", "cmd": "ping"},
    }))
    .await;
    let app = dev.recv_type("app").await;
    assert_eq!(app["payload"]["cmd"], "ping", "{app}");
    assert!(
        app["from_client_id"]
            .as_str()
            .unwrap_or("")
            .starts_with("liveCli-"),
        "from_client_id 应由 relay 补全: {app}"
    );
}

// ─── 跨机 peer(relay delta spec 改动 1/2,2026-10-15)────────────────────
//
// 前置:staging 必须已部署 relay delta(发送方身份盖章 + device→device
// 定向路由);未部署时本用例红(定向帧只广播给 client,B 收不到 /
// from_device_id 不被覆写)—— 这是联调信号,不是客户端 bug。

/// 启动一台真实 RelayTransport(device 角色),等 Online。返回
/// (transport, inbound 订阅, shutdown 手柄)。
async fn start_live_device(
    ws_url: &str,
    ticket: &str,
    device_id: &str,
) -> (
    RelayTransport,
    tokio::sync::broadcast::Receiver<AppFrame>,
    watch::Sender<bool>,
) {
    install_crypto_provider();
    let provider: TokenProvider = {
        let t = ticket.to_string();
        Arc::new(move |_force_refresh| {
            let t = t.clone();
            Box::pin(async move { Ok(t) })
        })
    };
    let conf = RelayTransportConfig::new(
        ws_url.to_string(),
        device_id.to_string(),
        "kaya-live-peer".into(),
        "0.0.0-live".into(),
        provider,
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport, _handle) = RelayTransport::start(conf, shutdown_rx);
    let inbound = transport.subscribe();
    tokio::time::timeout(STEP, async {
        let mut st = transport.status();
        loop {
            if matches!(*st.borrow(), TransportStatus::Online) {
                return;
            }
            st.changed().await.expect("status 流收敛");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "RelayTransport({device_id}) 未上线;last_error={:?}",
            transport.last_error()
        )
    });
    (transport, inbound, shutdown_tx)
}

/// 两台真实 RelayTransport(不同 device_id)同房:A 定向发
/// PeerFrame::Hello(target = B,且**恶意自填** from_device_id="fake")→
/// B 收到该帧,且 from_device_id == A 的真实 id(改动 1 服务端盖章覆写,
/// 客户端自填不采信)、from_client_id 清零、target_device_id == B
/// (改动 2 定向投递)。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_directed_hello_is_stamped_by_server() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    // 同一 user 一票即可(票按 user 签发,两台 device 同房)。
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let dev_a = uniq("livePeerA");
    let dev_b = uniq("livePeerB");
    let (ta, _in_a, sd_a) = start_live_device(&ws_url, &ticket, &dev_a).await;
    let (_tb, mut in_b, sd_b) = start_live_device(&ws_url, &ticket, &dev_b).await;

    let hello = kaya_core::remote::peer_protocol::PeerEnvelopeV2::new(
        "live-stream-1",
        1,
        kaya_core::remote::peer_protocol::PeerFrameV2::Hello(
            kaya_core::remote::peer_protocol::PeerHelloV2 {
                device_name: "A 机".into(),
                protocol_v: kaya_core::remote::peer_protocol::PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
        ),
    );
    ta.send(AppFrame {
        v: 1,
        target_device_id: Some(dev_b.clone()),
        // 恶意自填:服务端必须覆写(改动 1 验收断言 1)。
        from_device_id: Some("fake".into()),
        from_client_id: None,
        payload: kaya_core::remote::peer_protocol::encode_peer_envelope(&hello)
            .expect("encode v2 hello envelope"),
    })
    .await
    .expect("hello 入队");

    let f = tokio::time::timeout(STEP, in_b.recv())
        .await
        .expect("B 未收到 A 的定向 hello(delta 改动 2 未部署?定向帧只到 client)")
        .expect("inbound broadcast 关闭");
    assert_eq!(f.payload["kind"], "peer", "{:?}", f.payload);
    assert_eq!(f.payload["v"], 2, "{:?}", f.payload);
    assert_eq!(f.payload["frame"]["type"], "hello", "{:?}", f.payload);
    assert_eq!(f.payload["frame"]["device_name"], "A 机", "{:?}", f.payload);
    assert_eq!(
        f.from_device_id.as_deref(),
        Some(dev_a.as_str()),
        "from_device_id 必须是服务端盖章的 A 真实 id(改动 1);got {:?}",
        f.from_device_id
    );
    assert!(
        f.from_client_id.is_none(),
        "device 帧 from_client_id 必须清零: {:?}",
        f.from_client_id
    );
    assert_eq!(
        f.target_device_id.as_deref(),
        Some(dev_b.as_str()),
        "定向投递必须带 target=收件人(改动 2);got {:?}",
        f.target_device_id
    );

    let _ = sd_a.send(true);
    let _ = sd_b.send(true);
}

/// 双侧端到端:device 侧跑真实 RelayTransport,browser 侧裸 WS。
/// 覆盖:transport 上线 → client hello_ok 设备表 → cmd 上行(含
/// from_client_id)→ sessions_list 下行对账 → event 流(text_delta ×2 +
/// chat_finished,顺序与代次)→ device 断开后 presence offline(LWT)。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_side_device_transport_roundtrip() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: {LIVE_FLAG} 未置位");
        return;
    };
    let (ticket, ws_url) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let device_id = uniq("liveDev");
    let device_name = "kaya-live-test".to_string();

    // RelayTransport 内部的 WS 连接同样需要进程级 provider(见 helper 注释)。
    install_crypto_provider();

    // ── device:真实 RelayTransport(静态 ticket 注入)──
    let provider: TokenProvider = {
        let t = ticket.clone();
        Arc::new(move |_force_refresh| {
            let t = t.clone();
            Box::pin(async move { Ok(t) })
        })
    };
    let rconf = RelayTransportConfig::new(
        ws_url.clone(),
        device_id.clone(),
        device_name.clone(),
        "0.0.0-live".into(),
        provider,
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport, handle) = RelayTransport::start(rconf, shutdown_rx);
    let mut inbound = transport.subscribe();

    // 等 Online(watch 当前值轮询,不依赖恰好接住跃迁)。
    tokio::time::timeout(STEP, async {
        let mut st = transport.status();
        loop {
            if matches!(*st.borrow(), TransportStatus::Online) {
                return;
            }
            st.changed().await.expect("status 流收敛");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "RelayTransport 未上线;last_error={:?}",
            transport.last_error()
        )
    });

    // ── browser:裸 WS client ──
    let (cticket, _) = fetch_ticket(&cfg, &cfg.access_token).await.unwrap();
    let client_id = uniq("liveCli");
    let mut cli = RawWs::connect(&ws_url).await;
    cli.send_json(&hello_client(&cticket, &client_id)).await;
    let ok = cli.recv_type("hello_ok").await;
    let devices = ok["room_devices"].as_array().expect("room_devices 数组");
    assert!(
        devices.iter().any(|d| d["device_id"] == device_id),
        "client 视角房间应含在线 device {device_id}: {ok}"
    );

    // ── client → device:cmd sessions_list ──
    cli.send_json(&json!({
        "v": 1, "type": "app", "target_device_id": device_id,
        "payload": {"kind": "cmd", "cmd_id": "c1", "cmd": "sessions_list"},
    }))
    .await;
    let up = tokio::time::timeout(STEP, inbound.recv())
        .await
        .expect("device 未收到上行帧")
        .expect("inbound broadcast 关闭");
    assert_eq!(up.from_client_id.as_deref(), Some(client_id.as_str()));
    let UpPayload::Cmd(cmd) =
        serde_json::from_value::<UpPayload>(up.payload.clone()).expect("上行 payload 应可解析");
    assert_eq!(cmd.cmd_id, "c1");
    assert!(
        matches!(
            cmd.cmd,
            kaya_core::remote::protocol::RemoteCmd::SessionsList
        ),
        "got {:?}",
        cmd.cmd
    );

    // ── device → client:sessions_list 响应(kind 同名 + cmd_id 对账)──
    let down = DownPayload::SessionsList(SessionsListPayload {
        cmd_id: "c1".into(),
        sessions: vec![json!({"session_id": "s-live", "title": "relay-live"})],
        truncated: None,
        total_sessions: None,
    });
    transport
        .send(AppFrame {
            v: 1,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload: serde_json::to_value(down).unwrap(),
        })
        .await
        .expect("sessions_list 入队");
    let resp = cli.recv_type("app").await;
    assert_eq!(resp["from_device_id"], device_id, "{resp}");
    assert_eq!(resp["payload"]["kind"], "sessions_list", "{resp}");
    assert_eq!(resp["payload"]["cmd_id"], "c1", "{resp}");
    assert_eq!(
        resp["payload"]["sessions"][0]["session_id"], "s-live",
        "{resp}"
    );

    // ── device → client:event 流(顺序 + 代次原样透传)──
    let conv = "conv-live";
    for (i, delta) in ["你好", ", relay"].iter().enumerate() {
        let ev = DownPayload::Event(EventPayload {
            conversation_id: conv.into(),
            generation: 1,
            event: LlmEvent::TextDelta {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                delta: delta.to_string(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 1_700_000_000 + i as i64,
            },
        });
        transport
            .send(AppFrame {
                v: 1,
                target_device_id: None,
                from_device_id: None,
                from_client_id: None,
                payload: serde_json::to_value(ev).unwrap(),
            })
            .await
            .expect("event 入队");
    }
    let fin = DownPayload::Event(EventPayload {
        conversation_id: conv.into(),
        generation: 1,
        event: LlmEvent::ChatFinished {
            conversation_id: conv.into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 1_700_000_002,
        },
    });
    transport
        .send(AppFrame {
            v: 1,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload: serde_json::to_value(fin).unwrap(),
        })
        .await
        .expect("chat_finished 入队");

    let mut deltas = Vec::new();
    let mut finished = false;
    // 收满 2 条 delta + 1 条终结为止(不看墙钟次数,只看事件内容)。
    while !(deltas.len() == 2 && finished) {
        let f = cli.recv_type("app").await;
        let p = &f["payload"];
        assert_eq!(p["kind"], "event", "{f}");
        assert_eq!(p["generation"], 1, "{f}");
        match p["event"]["kind"].as_str().unwrap_or("") {
            "text_delta" => deltas.push(p["event"]["delta"].as_str().unwrap().to_string()),
            "chat_finished" => {
                finished = true;
                assert_eq!(p["event"]["finish_reason"], "stop", "{f}");
            }
            other => panic!("意外事件 kind: {other} ({f})"),
        }
    }
    assert_eq!(deltas, vec!["你好".to_string(), ", relay".to_string()]);

    // ── device 断开 → client 收 presence offline(LWT,§5.3)──
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(STEP, handle)
        .await
        .expect("supervisor 收敛超时")
        .expect("supervisor panic");
    loop {
        let f = cli
            .recv_json()
            .await
            .expect("WS 关闭,未等到 presence offline");
        let ty = f["type"].as_str().unwrap_or("");
        if ty == "closed" {
            panic!("等 presence offline 途中收到 closed: {f}");
        }
        // 无关帧(其它 device 的 presence / 残留 app)跳过,只等目标
        // device 的 offline。
        if ty == "presence" && f["device_id"] == device_id && f["online"] == false {
            break;
        }
    }
}
