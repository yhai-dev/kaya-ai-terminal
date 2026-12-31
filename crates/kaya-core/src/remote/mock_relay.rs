//! 测试用 in-process mock relay(Phase 1 任务 1-A;后续任务与 e2e 复用)。
//!
//! tokio-tungstenite server 绑 127.0.0.1:0,行为对照服务端规格
//! (`docs/superpowers/specs/2026-09-15-yunhou-relay-server-spec.md`):
//!
//! - hello → 默认应答 hello_ok;可脚本化为 Reject(回 closed 帧)/
//!   Ignore(不应答,模拟握手超时);
//! - 记录全部入站帧(hello / renew / app)与连接事件,经事件流供测试断言;
//! - 可主动驱动:发 closed、直接断开(不发 Close,模拟传输级故障)、
//!   发 ticket_expiring、发 app 帧(模拟 client → device,补 from_client_id);
//! - 2026-10-15(跨机协同 Task 6):另可驱动「device → device 已盖章
//!   定向帧」(`send_app_from_device`,relay delta spec 改动 1/2 的
//!   mock 镜像)与 presence 帧(`send_presence`,改动 3 的投递模拟;
//!   多连接的真实扇出与入会快照待服务端落地后由联调覆盖);
//! - 2026-10-16(Task 13,Task 6 review 移交):定向帧投递按真实 relay
//!   补齐两处盖章 —— ① `send_app_from_device` 的投递帧填
//!   `target_device_id` = 收件人(本连接 hello 的 device_id,改动 2
//!   「relay 给定向帧盖章 target=收件人」);② 连接自己发出的
//!   「定向本机」app 帧走自环路由回投,`from_device_id` 用连接认证身份
//!   **覆写**(客户端自填一律不采信,改动 1;`from_client_id` 清零)——
//!   mock 是单活跃连接,自环是进程内唯一能演习「盖章是覆写而非透传」
//!   的形态;跨连接(A→B)的盖章验证在 `tests/relay_live.rs`。
//! - 单活跃连接,串行 accept(replaced / 重连测试的第一连先被踢再接受新连)。
//!
//! 时序纪律(三反模式 §1):事件等待一律用 5s 宽裕超时的「最终到达」断言,
//! 不做绝对墙钟上界断言;`expect_no_event` 是负向断言(窗口由测试注入,
//! 慢 runner 只会更宽松,不会假红)。
//!
//! 经 `test-helpers` feature 暴露给 src-tauri / e2e(与 channels 的
//! test-helpers 先例一致);生产构建不含此模块。

use std::time::Duration;

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;

use super::protocol::{
    AppFrame, ClosedFrame, ClosedReason, Envelope, HelloFrame, HelloOkFrame, PresenceFrame,
    PresenceMeta, RenewFrame, TicketExpiringFrame, UndeliverableFrame, PROTOCOL_VERSION,
};

/// 事件等待的宽裕超时(「最终到达」断言;慢 runner 只会更慢到达,
/// 不会因此假红 —— 真挂死才会 5s 超时 panic)。
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
/// mock 侧等 hello 的超时(对齐规格 §7 的 10s;防测试挂死)。
const HELLO_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// 下一条连接的 hello 应答动作。
#[derive(Clone, Debug)]
pub enum HelloAction {
    /// 正常应答 hello_ok(默认)。
    Accept,
    /// 以 closed 帧拒绝后关闭(模拟 auth / entitlement / protocol 拒绝)。
    Reject(ClosedReason),
    /// 不应答(模拟握手超时;连接保持打开但一言不发)。
    Ignore,
    /// 应答 hello_ok 但带指定协议版本(模拟版本不兼容的对端)。
    AcceptWithVersion(u32),
}

/// mock relay 观测到的事件(测试断言的数据源)。
#[derive(Clone, Debug)]
pub enum MockEvent {
    /// 新连接 accepted(serial 从 1 递增)。
    Connected(u64),
    Hello(u64, HelloFrame),
    Renew(u64, RenewFrame),
    App(u64, AppFrame),
    Disconnected(u64),
}

/// 测试 → mock 的驱动命令(连接级命令只对当前活跃连接生效;无活跃
/// 连接时到达的命令被丢弃 —— 测试应先等 Connected / Hello 事件再驱动)。
#[derive(Debug)]
enum MockCmd {
    SetHelloAction(HelloAction),
    SendClosed(ClosedReason),
    /// 直接断开(不发 Close 帧,模拟传输级故障)。
    DropConnection,
    SendTicketExpiring {
        retry_after_ms: u64,
    },
    /// 模拟 client → device 的 app 帧(from_client_id = "mock-client")。
    SendApp(Value),
    /// 模拟 client → device 且带 target_device_id 路由字段的 app 帧
    /// (relay 侧异常 / 误投的模拟;正常 relay 不会这样投递)。
    SendAppRouted {
        payload: Value,
        target_device_id: String,
    },
    /// 模拟 device → device 的定向 peer 帧(2026-10-15,跨机协同 Task 6):
    /// 按 relay delta spec 改动 1 的服务端盖章语义 —— `from_device_id`
    /// 由 relay(这里是 mock)按认证身份覆写,客户端自填一律不采信;
    /// 2026-10-16(Task 13):投递帧同时按改动 2 盖 `target_device_id` =
    /// 收件人(本连接 hello 的 device_id;hello 前驱动则缺省 None)。
    SendAppFromDevice {
        payload: Value,
        from_device_id: String,
    },
    /// 模拟 relay 自产的 presence 帧(delta spec 改动 3:presence 扩投
    /// device + 入会快照)。online=false 即 LWT 离线通知(不带 meta)。
    SendPresence {
        device_id: String,
        online: bool,
        device_name: String,
        app_version: String,
    },
    /// 模拟定向投递失败回执(relay delta 改动 2:目标设备不在线 /
    /// 不存在 → 只回发送方)。2026-10-19:客户端把它按「该设备离线」
    /// 透出到 presence 通道,避免派发在 stale-online 窗口里无声消失。
    SendUndeliverable {
        target_device_id: String,
    },
}

/// in-process mock relay 句柄。
pub struct MockRelay {
    url: String,
    cmd_tx: mpsc::UnboundedSender<MockCmd>,
    /// 事件接收端(tokio Mutex:等待事件要跨 await 持有,std Mutex 会
    /// 触发 await_holding_lock;事件读取在测试里是串行的,无非公平问题)。
    evt_rx: Mutex<mpsc::UnboundedReceiver<MockEvent>>,
    task: JoinHandle<()>,
}

impl MockRelay {
    /// 启动(默认 hello_action = Accept)。
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock relay bind 失败");
        let addr = listener.local_addr().expect("mock relay local_addr 失败");
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (evt_tx, evt_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(listener, cmd_rx, evt_tx));
        Self {
            url: format!("ws://{addr}/relay/ws"),
            cmd_tx,
            evt_rx: Mutex::new(evt_rx),
            task,
        }
    }

    /// WS 地址(ws://127.0.0.1:<port>/relay/ws)。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// 取下一个事件(5s 不到 panic —— 真挂死才触发)。
    pub async fn next_event(&self) -> MockEvent {
        let mut rx = self.evt_rx.lock().await;
        tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
            .await
            .expect("mock relay 事件超时(5s)")
            .expect("mock relay 事件通道已关闭")
    }

    /// 跳过非匹配事件,等到第一个匹配事件(5s 总窗口)。
    pub async fn wait_event(&self, mut pred: impl FnMut(&MockEvent) -> bool) -> MockEvent {
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let ev = self.next_event().await;
                if pred(&ev) {
                    return ev;
                }
            }
        })
        .await
        .expect("mock relay 等待匹配事件超时(5s)")
    }

    /// 负向断言:窗口内不得有任何事件(用于「不重连」类断言)。
    /// 调用前应先消费掉预期内的事件(如被踢连接的 Disconnected)。
    pub async fn expect_no_event(&self, window: Duration) {
        let mut rx = self.evt_rx.lock().await;
        match tokio::time::timeout(window, rx.recv()).await {
            Err(_) => {}
            Ok(Some(ev)) => panic!("预期窗口内无事件,却收到: {ev:?}"),
            Ok(None) => panic!("mock relay 事件通道已关闭"),
        }
    }

    /// 对当前活跃连接发 closed 帧并关闭。
    pub fn send_closed(&self, reason: ClosedReason) {
        self.cmd(MockCmd::SendClosed(reason));
    }

    /// 直接断开当前连接(不发 Close 帧,模拟传输级故障)。
    pub fn drop_connection(&self) {
        self.cmd(MockCmd::DropConnection);
    }

    /// 对当前活跃连接发 ticket_expiring。
    pub fn send_ticket_expiring(&self, retry_after_ms: u64) {
        self.cmd(MockCmd::SendTicketExpiring { retry_after_ms });
    }

    /// 模拟 client → device 的 app 帧(补 from_client_id)。
    pub fn send_app(&self, payload: Value) {
        self.cmd(MockCmd::SendApp(payload));
    }

    /// 模拟带 target_device_id 路由字段的 app 帧(纵深防御测试用)。
    pub fn send_app_routed(&self, payload: Value, target_device_id: &str) {
        self.cmd(MockCmd::SendAppRouted {
            payload,
            target_device_id: target_device_id.to_string(),
        });
    }

    /// 模拟 device → device 的已盖章定向帧(2026-10-15,Task 6):
    /// `from_device_id` 由 mock 按 relay delta spec 改动 1 的服务端
    /// 盖章语义填入。
    pub fn send_app_from_device(&self, payload: Value, from_device_id: &str) {
        self.cmd(MockCmd::SendAppFromDevice {
            payload,
            from_device_id: from_device_id.to_string(),
        });
    }

    /// 模拟 relay 自产的 presence 帧(delta spec 改动 3:扩投 device)。
    /// online=false 为 LWT 离线通知(meta 缺省)。
    pub fn send_presence(&self, device_id: &str, online: bool, device_name: &str) {
        self.cmd(MockCmd::SendPresence {
            device_id: device_id.to_string(),
            online,
            device_name: device_name.to_string(),
            app_version: "mock".to_string(),
        });
    }

    /// 模拟定向投递失败回执(目标设备不在线 / 不存在,只回发送方)。
    pub fn send_undeliverable(&self, target_device_id: &str) {
        self.cmd(MockCmd::SendUndeliverable {
            target_device_id: target_device_id.to_string(),
        });
    }

    /// 设置**下一条**连接的 hello 应答动作(对当前活跃连接无影响)。
    pub fn set_hello_action(&self, action: HelloAction) {
        self.cmd(MockCmd::SetHelloAction(action));
    }

    fn cmd(&self, cmd: MockCmd) {
        self.cmd_tx.send(cmd).expect("mock relay 已停止");
    }
}

impl Drop for MockRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// accept 循环:单活跃连接,串行服务。
async fn run(
    listener: TcpListener,
    mut cmd_rx: mpsc::UnboundedReceiver<MockCmd>,
    evt_tx: mpsc::UnboundedSender<MockEvent>,
) {
    let mut hello_action = HelloAction::Accept;
    let mut serial = 0u64;
    loop {
        tokio::select! {
            accept = listener.accept() => {
                let Ok((stream, _)) = accept else { continue };
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                    continue;
                };
                serial += 1;
                let _ = evt_tx.send(MockEvent::Connected(serial));
                serve(ws, serial, &mut hello_action, &evt_tx, &mut cmd_rx).await;
                let _ = evt_tx.send(MockEvent::Disconnected(serial));
            }
            cmd = cmd_rx.recv() => match cmd {
                Some(MockCmd::SetHelloAction(a)) => hello_action = a,
                Some(_) => {} // 无活跃连接时的连接级命令:丢弃
                None => return, // 句柄全 drop:退出
            },
        }
    }
}

type MockSink<S> = SplitSink<WebSocketStream<S>, WsMessage>;

/// 服务单条连接:等 hello → 按 hello_action 应答 → 帧记录 / 命令驱动循环。
async fn serve<S>(
    ws: WebSocketStream<S>,
    id: u64,
    hello_action: &mut HelloAction,
    evt_tx: &mpsc::UnboundedSender<MockEvent>,
    cmd_rx: &mut mpsc::UnboundedReceiver<MockCmd>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    // 本连接的认证身份(hello 的 device_id;relay delta spec 改动 1 的
    // 盖章数据源)。client 角色或 hello 前恒 None。
    let mut self_device_id: Option<String> = None;
    // ── 等 hello ──
    loop {
        tokio::select! {
            _ = tokio::time::sleep(HELLO_WAIT_TIMEOUT) => return,
            cmd = cmd_rx.recv() => {
                if !apply_cmd(cmd, &mut sink, hello_action, self_device_id.as_deref()).await {
                    return;
                }
            }
            item = stream.next() => {
                match item {
                    None | Some(Err(_)) => return,
                    Some(Ok(WsMessage::Text(t))) => {
                        if let Ok(Envelope::Hello(h)) = serde_json::from_str::<Envelope>(t.as_str()) {
                            self_device_id = h.device_id.clone();
                            let _ = evt_tx.send(MockEvent::Hello(id, h));
                            match hello_action {
                                HelloAction::Accept | HelloAction::AcceptWithVersion(_) => {
                                    let v = match hello_action {
                                        HelloAction::AcceptWithVersion(v) => *v,
                                        _ => PROTOCOL_VERSION,
                                    };
                                    let ok = Envelope::HelloOk(HelloOkFrame {
                                        v,
                                        room_devices: vec![],
                                        server_time: 0,
                                    });
                                    let text = serde_json::to_string(&ok).expect("hello_ok 序列化");
                                    if sink.send(WsMessage::Text(text.into())).await.is_err() {
                                        return;
                                    }
                                    break;
                                }
                                HelloAction::Reject(reason) => {
                                    let closed = Envelope::Closed(ClosedFrame {
                                        v: PROTOCOL_VERSION,
                                        reason: reason.clone(),
                                    });
                                    let text = serde_json::to_string(&closed).expect("closed 序列化");
                                    let _ = sink.send(WsMessage::Text(text.into())).await;
                                    let _ = sink.send(WsMessage::Close(None)).await;
                                    return;
                                }
                                HelloAction::Ignore => {} // 不应答:客户端应握手超时
                            }
                        }
                        // hello 前的其他帧:忽略
                    }
                    Some(Ok(WsMessage::Ping(d))) => {
                        let _ = sink.send(WsMessage::Pong(d)).await;
                    }
                    Some(Ok(WsMessage::Close(_))) => return,
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    // ── 主循环:入站帧记录 + 命令驱动 ──
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                if !apply_cmd(cmd, &mut sink, hello_action, self_device_id.as_deref()).await {
                    return;
                }
            }
            item = stream.next() => {
                match item {
                    None | Some(Err(_)) => return,
                    Some(Ok(WsMessage::Text(t))) => {
                        match serde_json::from_str::<Envelope>(t.as_str()) {
                            Ok(Envelope::Renew(r)) => {
                                let _ = evt_tx.send(MockEvent::Renew(id, r));
                            }
                            Ok(Envelope::App(mut f)) => {
                                let _ = evt_tx.send(MockEvent::App(id, f.clone()));
                                // relay delta spec 改动 1+2 的 mock 镜像
                                // (2026-10-16,Task 13):「定向本机」的 app 帧
                                // 自环回投,投递前按连接认证身份盖章 ——
                                // from_device_id 覆写(客户端自填不采信)、
                                // from_client_id 清零、target 保留(= 收件人)。
                                if let (Some(target), Some(self_id)) =
                                    (&f.target_device_id, &self_device_id)
                                {
                                    if target == self_id {
                                        f.from_device_id = Some(self_id.clone());
                                        f.from_client_id = None;
                                        let text = serde_json::to_string(&Envelope::App(f))
                                            .expect("app 序列化");
                                        if sink.send(WsMessage::Text(text.into())).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                            _ => {} // 重复 hello 等:忽略
                        }
                    }
                    Some(Ok(WsMessage::Ping(d))) => {
                        let _ = sink.send(WsMessage::Pong(d)).await;
                    }
                    Some(Ok(WsMessage::Close(_))) => return,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// 应用一条驱动命令;返回 false = 关闭当前连接。
/// `self_device_id` = 本连接 hello 的 device_id(盖章数据源;hello 前
/// 到达的 SendAppFromDevice 无法盖 target,保持 None)。
async fn apply_cmd<S>(
    cmd: Option<MockCmd>,
    sink: &mut MockSink<S>,
    hello_action: &mut HelloAction,
    self_device_id: Option<&str>,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match cmd {
        None => false,
        Some(MockCmd::SetHelloAction(a)) => {
            *hello_action = a;
            true
        }
        Some(MockCmd::SendClosed(reason)) => {
            let closed = Envelope::Closed(ClosedFrame {
                v: PROTOCOL_VERSION,
                reason,
            });
            let text = serde_json::to_string(&closed).expect("closed 序列化");
            let _ = sink.send(WsMessage::Text(text.into())).await;
            let _ = sink.send(WsMessage::Close(None)).await;
            false
        }
        // 直接返回:sink 随 serve drop,底层 TCP 关闭,无 Close 帧。
        Some(MockCmd::DropConnection) => false,
        Some(MockCmd::SendTicketExpiring { retry_after_ms }) => {
            let frame = Envelope::TicketExpiring(TicketExpiringFrame {
                v: PROTOCOL_VERSION,
                retry_after_ms,
            });
            let text = serde_json::to_string(&frame).expect("ticket_expiring 序列化");
            sink.send(WsMessage::Text(text.into())).await.is_ok()
        }
        Some(MockCmd::SendApp(payload)) => {
            let frame = Envelope::App(AppFrame {
                v: PROTOCOL_VERSION,
                target_device_id: None,
                from_device_id: None,
                from_client_id: Some("mock-client".into()),
                payload,
            });
            let text = serde_json::to_string(&frame).expect("app 序列化");
            sink.send(WsMessage::Text(text.into())).await.is_ok()
        }
        Some(MockCmd::SendAppRouted {
            payload,
            target_device_id,
        }) => {
            let frame = Envelope::App(AppFrame {
                v: PROTOCOL_VERSION,
                target_device_id: Some(target_device_id),
                from_device_id: None,
                from_client_id: Some("mock-client".into()),
                payload,
            });
            let text = serde_json::to_string(&frame).expect("app 序列化");
            sink.send(WsMessage::Text(text.into())).await.is_ok()
        }
        Some(MockCmd::SendAppFromDevice {
            payload,
            from_device_id,
        }) => {
            // 改动 1 盖章语义的 mock 镜像:from_device_id 由 relay 侧
            // (这里)按认证身份写入,from_client_id 清零。2026-10-16
            // (Task 13,Task 6 review 移交):定向投递帧按改动 2 盖
            // target_device_id = 收件人(本连接 device_id)—— 真实 relay
            // 给定向帧盖章 target=收件人,客户端 relay_client 的纵深防御
            // (target 存在且 ≠ 本机 → 丢帧)依赖这个字段才能放行。
            let frame = Envelope::App(AppFrame {
                v: PROTOCOL_VERSION,
                target_device_id: self_device_id.map(str::to_string),
                from_device_id: Some(from_device_id),
                from_client_id: None,
                payload,
            });
            let text = serde_json::to_string(&frame).expect("app 序列化");
            sink.send(WsMessage::Text(text.into())).await.is_ok()
        }
        Some(MockCmd::SendPresence {
            device_id,
            online,
            device_name,
            app_version,
        }) => {
            let frame = Envelope::Presence(PresenceFrame {
                v: PROTOCOL_VERSION,
                device_id,
                online,
                meta: online.then_some(PresenceMeta {
                    device_name,
                    app_version,
                }),
            });
            let text = serde_json::to_string(&frame).expect("presence 序列化");
            sink.send(WsMessage::Text(text.into())).await.is_ok()
        }
        Some(MockCmd::SendUndeliverable { target_device_id }) => {
            let frame = Envelope::Undeliverable(UndeliverableFrame {
                v: PROTOCOL_VERSION,
                target_device_id,
            });
            let text = serde_json::to_string(&frame).expect("undeliverable 序列化");
            sink.send(WsMessage::Text(text.into())).await.is_ok()
        }
    }
}
