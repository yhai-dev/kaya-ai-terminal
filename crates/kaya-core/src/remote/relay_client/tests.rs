//! RelayTransport 集成测试(in-process mock relay)与出站队列 / 退避单测。
//!
//! 时序纪律(三反模式):等待一律走 mock 的 5s「最终到达」断言;唯一的
//! 墙钟断言是退避**下界**(慢 runner 只会让实测间隔更大,不会假红)。

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::watch;

use super::super::mock_relay::{HelloAction, MockEvent, MockRelay};
use super::super::protocol::{
    AckPayload, AppFrame, ClosedReason, DownPayload, EventPayload, MAX_FRAME_BYTES,
};
use super::super::transport::{RemoteError, RemoteTransport, TransportStatus};
use super::*;
use crate::llm::events::LlmEvent;
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;

// ─── 测试工具 ─────────────────────────────────────────────────────────────

/// 短时钟配置(测试不等待真实的 1s~90s 参数)。
fn test_config(url: &str, provider: TokenProvider) -> RelayTransportConfig {
    let mut cfg = RelayTransportConfig::new(
        url.to_string(),
        "dev-test".into(),
        "Test Mac".into(),
        "0.0.0-test".into(),
        provider,
    );
    cfg.reconnect_min = Duration::from_millis(20);
    cfg.reconnect_max = Duration::from_millis(100);
    cfg.hello_timeout = Duration::from_secs(5);
    cfg.connect_timeout = Duration::from_secs(5);
    cfg
}

/// 依次发 tickets 的 TokenProvider(用完后自动续编号),返回调用计数器。
fn counting_provider(tickets: &[&str]) -> (TokenProvider, Arc<AtomicUsize>) {
    let tickets: Vec<String> = tickets.iter().map(|s| s.to_string()).collect();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let provider: TokenProvider = Arc::new(move |_force_refresh| {
        let tickets = tickets.clone();
        let c = c.clone();
        Box::pin(async move {
            let n = c.fetch_add(1, Ordering::SeqCst);
            Ok(tickets
                .get(n)
                .cloned()
                .unwrap_or_else(|| format!("ticket-{}", n + 1)))
        })
    });
    (provider, calls)
}

/// 等 transport 状态满足谓词(5s 宽裕超时,挂死才 panic)。
async fn wait_status(
    t: &RelayTransport,
    pred: impl Fn(&TransportStatus) -> bool,
) -> TransportStatus {
    let mut rx = t.status();
    tokio::time::timeout(Duration::from_secs(5), async move {
        loop {
            {
                let cur = rx.borrow_and_update();
                if pred(&cur) {
                    return cur.clone();
                }
            }
            if rx.changed().await.is_err() {
                panic!("status 通道已关闭");
            }
        }
    })
    .await
    .expect("等待 transport 状态超时(5s)")
}

fn is_online(s: &TransportStatus) -> bool {
    matches!(s, TransportStatus::Online)
}

fn app_frame(payload: DownPayload) -> AppFrame {
    AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: None,
        payload: serde_json::to_value(payload).unwrap(),
    }
}

fn delta_frame(delta: &str) -> AppFrame {
    app_frame(DownPayload::Event(EventPayload {
        conversation_id: "conv-1".into(),
        generation: 1,
        event: LlmEvent::TextDelta {
            conversation_id: "conv-1".into(),
            message_id: "m1".into(),
            delta: delta.into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        },
    }))
}

fn grant_frame() -> AppFrame {
    app_frame(DownPayload::Event(EventPayload {
        conversation_id: "conv-1".into(),
        generation: 1,
        event: LlmEvent::TuiControlGrantRequested {
            conversation_id: "conv-1".into(),
            tab_id: "t1".into(),
            agent_id: "kimi-code".into(),
            pid: 8152,
            ts: 0,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        },
    }))
}

fn ack_frame(cmd_id: &str) -> AppFrame {
    app_frame(DownPayload::Ack(AckPayload {
        cmd_id: cmd_id.into(),
    }))
}

async fn wait_hello(relay: &MockRelay) -> (u64, super::super::protocol::HelloFrame) {
    match relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await
    {
        MockEvent::Hello(id, h) => (id, h),
        other => panic!("wait_event 谓词只放行 Hello,却返回 {other:?}"),
    }
}

// ─── 1.hello → hello_ok 全流 + app 帧双向透传 + 优雅 shutdown ────────────

#[tokio::test]
async fn hello_handshake_online_and_app_passthrough() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    // 握手:hello 首帧内容(role=device + 注入的 device 身份 + ticket)。
    let (id, hello) = wait_hello(&relay).await;
    assert_eq!(id, 1);
    assert_eq!(hello.ticket, "ticket-1");
    assert_eq!(hello.role, super::super::protocol::Role::Device);
    assert_eq!(hello.device_id.as_deref(), Some("dev-test"));
    assert_eq!(hello.device_name.as_deref(), Some("Test Mac"));
    assert_eq!(hello.app_version.as_deref(), Some("0.0.0-test"));
    assert_eq!(hello.v, PROTOCOL_VERSION);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // hello_ok 后 Online,last_error 清空。
    wait_status(&t, is_online).await;
    assert!(t.last_error().is_none(), "连接成功必须清 last_error");

    // 下行(kaya → SPA):send 的帧原样到达 relay。
    t.send(ack_frame("cmd-1")).await.unwrap();
    match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
        MockEvent::App(app_id, f) => {
            assert_eq!(app_id, 1);
            assert_eq!(f.payload["kind"], "ack");
            assert_eq!(f.payload["cmd_id"], "cmd-1");
            assert!(f.target_device_id.is_none(), "device→relay 不带路由字段");
        }
        other => panic!("{other:?}"),
    }

    // 上行(SPA → kaya):relay 透传(补 from_client_id)→ subscribe 收到。
    let mut sub = t.subscribe();
    relay.send_app(serde_json::json!({"kind": "cmd", "cmd_id": "c1", "cmd": "ping"}));
    let f = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("上行帧超时")
        .expect("broadcast 关闭");
    assert_eq!(f.from_client_id.as_deref(), Some("mock-client"));
    assert_eq!(f.payload["kind"], "cmd");

    // liveness:帧与入站事件时间戳均已打点。
    let live = t.liveness().snapshot();
    assert!(live.last_frame_at > 0, "last_frame_at 必须打点");
    assert!(live.last_inbound_at > 0, "last_inbound_at 必须打点");

    // 优雅 shutdown:task 收敛,状态 Offline,send 立即失败。
    shutdown_tx.send(true).unwrap();
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor 收敛超时")
        .expect("supervisor panic");
    let final_status = t.status().borrow().clone();
    assert!(
        matches!(final_status, TransportStatus::Offline { .. }),
        "shutdown 后应为 Offline,实际 {final_status:?}"
    );
    let err = t.send(ack_frame("late")).await.unwrap_err();
    assert!(matches!(err, RemoteError::Closed(_)), "got {err:?}");
}

// ─── 1b. presence 透出(2026-10-15,跨机协同 Task 6)────────────────────────

/// Envelope::Presence 不再被丢弃:relay 发来的 presence 帧经
/// subscribe_presence 广播(delta spec 改动 3 的客户端对应;peer 发现
/// 链路的数据源)。
#[tokio::test]
async fn presence_frames_are_surfaced_to_subscribers() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    let mut sub = t.subscribe_presence();
    relay.send_presence("dev-peer", true, "公司 PC");
    let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("presence 帧超时")
        .expect("presence 通道关闭");
    assert_eq!(p.device_id, "dev-peer");
    assert!(p.online);
    assert_eq!(
        p.meta.as_ref().map(|m| m.device_name.as_str()),
        Some("公司 PC")
    );
    // 离线帧(LWT 语义:不带 meta)同样透出。
    relay.send_presence("dev-peer", false, "公司 PC");
    let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("离线 presence 超时")
        .expect("presence 通道关闭");
    assert_eq!(p.device_id, "dev-peer");
    assert!(!p.online);
    assert!(p.meta.is_none());
}

// ─── 1b2.undeliverable 回执 → 按该设备离线透出 presence(2026-10-19)────────

#[tokio::test]
async fn undeliverable_is_surfaced_as_presence_offline() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    // relay 定向投递失败(目标设备不在线 / 不存在)→ 只回发送方;客户端
    // 按离线透出到 presence 通道(peer 发现链路据此置灰 / 摘卡,下一次
    // 派发被在线闸快速拒绝而不是无声消失)。
    let mut sub = t.subscribe_presence();
    relay.send_undeliverable("dev-peer");
    let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("undeliverable → presence 超时")
        .expect("presence 通道关闭");
    assert_eq!(p.device_id, "dev-peer");
    assert!(!p.online, "undeliverable 必须按离线透出");
    assert!(p.meta.is_none());
}

// ─── 1c.首连帧在首个订阅建立前到达也不得丢失 ─────────────────────────────

#[tokio::test]
async fn frames_arriving_before_first_subscribe_are_not_lost() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    // 复现首连竞态:客户端已收到帧,但接线层尚未建立 App / presence 订阅。
    relay.send_presence("dev-peer", true, "公司 PC");
    relay.send_app(serde_json::json!({"kind": "cmd", "cmd_id": "early", "cmd": "ping"}));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if t.liveness().snapshot().last_inbound_at > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("等待首连 App 帧到达超时(5s)");

    let mut app_sub = t.subscribe();
    let mut presence_sub = t.subscribe_presence();
    // 用 recv() + 超时而不是 try_recv():note_inbound() 在 broadcast send
    // 之前打点,轮询看到 last_inbound_at 后立刻 try_recv 有一个极小
    // 的「已打点、尚未 send」窗口(等待超时只是失败上限,不构成
    // 墙钟阈值断言)。
    let f = tokio::time::timeout(Duration::from_secs(5), app_sub.recv())
        .await
        .expect("首个订阅必须读到 subscribe 之前到达的 App 帧")
        .expect("app 通道关闭");
    assert_eq!(f.payload["cmd_id"], "early");
    let p = tokio::time::timeout(Duration::from_secs(5), presence_sub.recv())
        .await
        .expect("首个订阅必须读到 subscribe 之前到达的 presence 帧")
        .expect("presence 通道关闭");
    assert_eq!(p.device_id, "dev-peer");
    assert!(p.online);
}

// ─── 2.ticket_expiring → 后台取新票 → renew ───────────────────────────────

#[tokio::test]
async fn ticket_expiring_triggers_renew_with_fresh_ticket() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, calls) = counting_provider(&["ticket-1", "ticket-2"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    relay.send_ticket_expiring(10);
    match relay
        .wait_event(|e| matches!(e, MockEvent::Renew(..)))
        .await
    {
        MockEvent::Renew(id, r) => {
            assert_eq!(id, 1, "renew 走在同一条连接上(不断连)");
            assert_eq!(r.ticket, "ticket-2", "renew 必须携带新取的 ticket");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "取票恰好两次(hello + renew)"
    );
}

// ─── 3.renew 后被 closed(entitlement)→ AuthFailed 终态,不再重连 ──────────

#[tokio::test]
async fn renew_rejected_entitlement_is_terminal_auth_failed() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, calls) = counting_provider(&["ticket-1", "ticket-2"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;
    relay.send_ticket_expiring(10);
    relay
        .wait_event(|e| matches!(e, MockEvent::Renew(..)))
        .await;

    relay.send_closed(ClosedReason::Entitlement);
    let status = wait_status(&t, |s| matches!(s, TransportStatus::AuthFailed { .. })).await;
    match status {
        TransportStatus::AuthFailed { reason } => {
            assert!(reason.contains("entitlement"), "got {reason}")
        }
        other => panic!("{other:?}"),
    }
    // 消费被踢连接的 Disconnected,然后断言:不再有任何连接尝试。
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    relay.expect_no_event(Duration::from_millis(500)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2, "终态后不得再取票");
    // supervisor 已收敛(终态即退出),send 立即失败。
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("终态收敛超时")
        .expect("supervisor panic");
    let err = t.send(ack_frame("late")).await.unwrap_err();
    assert!(matches!(err, RemoteError::Closed(_)), "got {err:?}");
}

// ─── 4.传输级断开 → 指数退避重连(下界断言,慢 runner 安全)─────────────────

#[tokio::test]
async fn transport_drop_reconnects_after_backoff() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config(relay.url(), provider);
    // 固定 300ms 退避:±20% jitter 下界 240ms,断言 150ms 留有充分余量。
    cfg.reconnect_min = Duration::from_millis(300);
    cfg.reconnect_max = Duration::from_millis(300);
    let (t, _handle) = RelayTransport::start(cfg, shutdown_rx);

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    relay.drop_connection();
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    let t0 = Instant::now();
    // 中途应经过 Offline。
    wait_status(&t, |s| matches!(s, TransportStatus::Offline { .. })).await;
    let (id2, hello2) = wait_hello(&relay).await;
    assert_eq!(id2, 2, "断开后应在新连接上重新握手");
    assert_eq!(
        hello2.ticket, "ticket-2",
        "重连重新取票(counting_provider 自动续号)"
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(150),
        "退避生效:重连不得早于退避下界(实测 {:?})",
        t0.elapsed()
    );
    wait_status(&t, is_online).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// ─── 5.closed(replaced)→ 不可自动重连冲突终态 ──────────────────────────────

#[tokio::test]
async fn closed_replaced_is_terminal_conflict_no_reconnect() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    relay.send_closed(ClosedReason::Replaced);
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    let status = wait_status(&t, |s| matches!(s, TransportStatus::AuthFailed { .. })).await;
    match status {
        TransportStatus::AuthFailed { reason } => {
            assert!(reason.contains("replaced"), "got {reason}")
        }
        other => panic!("{other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("终态收敛超时")
        .expect("supervisor panic");
    relay.expect_no_event(Duration::from_millis(400)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "replaced 冲突终态后不得重连"
    );
    assert!(t.last_error().is_some());
}

// ─── 6.握手即 closed(auth)→ AuthFailed 终态,不再重连 ──────────────────────

#[tokio::test]
async fn handshake_closed_auth_is_terminal_no_reconnect() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::Reject(ClosedReason::Auth));
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    wait_hello(&relay).await;
    let status = wait_status(&t, |s| matches!(s, TransportStatus::AuthFailed { .. })).await;
    match status {
        TransportStatus::AuthFailed { reason } => assert!(reason.contains("auth"), "got {reason}"),
        other => panic!("{other:?}"),
    }
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    relay.expect_no_event(Duration::from_millis(500)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "auth 终态后不得再取票");
    assert!(t.last_error().is_some(), "终态原因必须留在 last_error");
}

// ─── 7.读看门狗:对端静默 → 判死重连 ───────────────────────────────────────

#[tokio::test]
async fn read_watchdog_reconnects_silent_peer() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config(relay.url(), provider);
    cfg.read_timeout = Duration::from_millis(200);
    cfg.watchdog_tick = Duration::from_millis(50);
    let (t, _handle) = RelayTransport::start(cfg, shutdown_rx);

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;
    // mock 一言不发(不发 ping、不发任何帧)→ 客户端 200ms 判死重连。
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    let (id2, _) = wait_hello(&relay).await;
    assert_eq!(id2, 2, "读超时后应自动重连");
    wait_status(&t, is_online).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// ─── 8.断线期间出站缓冲:溢出丢最旧 text_delta,grant / ack 不丢,重连按序冲刷 ──

#[tokio::test]
async fn offline_buffer_overflow_drops_oldest_droppable_keeps_grants() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config(relay.url(), provider);
    cfg.outbound_capacity = 4;
    // 长退避:保证入队全部发生在断线窗口内(窗口 ≥1.6s,入队为微秒级)。
    cfg.reconnect_min = Duration::from_secs(2);
    cfg.reconnect_max = Duration::from_secs(2);
    let (t, _handle) = RelayTransport::start(cfg, shutdown_rx);

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;
    relay.drop_connection();
    // 等客户端确实进入 Offline(避免「帧写进将死的 sink」竞态)。
    wait_status(&t, |s| matches!(s, TransportStatus::Offline { .. })).await;

    // 容量 4:d1 d2 d3 g1 塞满 → a1 挤掉 d1 → d4 挤掉 d2。
    t.send(delta_frame("1")).await.unwrap();
    t.send(delta_frame("2")).await.unwrap();
    t.send(delta_frame("3")).await.unwrap();
    t.send(grant_frame()).await.unwrap();
    t.send(ack_frame("a1")).await.unwrap(); // 满 → 丢最旧可丢帧 d1
    t.send(delta_frame("4")).await.unwrap(); // 满 → 丢最旧可丢帧 d2
    assert_eq!(t.dropped_outbound(), 2);

    // 重连后按优先级与同流因果序冲刷:P0(a1) → 同流更早 P2(d3, 优先级继承) → P1(g1) → 同流更晚 P2(d4)。
    let (id2, _) = wait_hello(&relay).await;
    assert_eq!(id2, 2);
    let mut flushed = Vec::new();
    for _ in 0..4 {
        match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => flushed.push(f.payload),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(flushed[0]["kind"], "ack");
    assert_eq!(flushed[0]["cmd_id"], "a1");
    assert_eq!(flushed[1]["kind"], "event");
    assert_eq!(
        flushed[1]["event"]["delta"], "3",
        "d1/d2 已被分级丢弃,同流更早的 d3 必须先于 g1 出队"
    );
    assert_eq!(flushed[2]["event"]["kind"], "tui_control_grant_requested");
    assert_eq!(flushed[3]["kind"], "event");
    assert_eq!(flushed[3]["event"]["delta"], "4");
    // 缓冲里的 4 帧冲完,不得有第 5 帧。
    relay.expect_no_event(Duration::from_millis(300)).await;
}

// ─── 9.hello 超时 → 按传输级错误重连 ───────────────────────────────────────

#[tokio::test]
async fn hello_timeout_reconnects() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::Ignore);
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config(relay.url(), provider);
    cfg.hello_timeout = Duration::from_millis(200);
    let (t, _handle) = RelayTransport::start(cfg, shutdown_rx);

    wait_hello(&relay).await;
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    // hello 超时 → 按传输级错误重连:第二次 hello 到达即证明
    // (保持 Ignore 不切 Accept —— 切换时机与客户端重连存在竞态;
    // 第二次 hello 本身已锁死「超时后重连」行为)。
    let (id2, _) = wait_hello(&relay).await;
    assert_eq!(id2, 2, "hello 超时后应自动重连");
    assert!(calls.load(Ordering::SeqCst) >= 2);
    // Online 不出现(对端持续不应答)。
    assert!(!is_online(&t.status().borrow()));
}

// ─── 10.取票失败 → 退避重试直至成功 ────────────────────────────────────────

#[tokio::test]
async fn token_failure_retries_until_success() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let provider: TokenProvider = Arc::new(move |_force_refresh| {
        let c = c.clone();
        Box::pin(async move {
            let n = c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(TokenError::Transient("未登录".into()))
            } else {
                Ok("ticket-1".to_string())
            }
        })
    });
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    // 首次取票失败 → Offline(带原因)→ 退避后重试成功。
    wait_status(&t, |s| matches!(s, TransportStatus::Offline { .. })).await;
    let (_, hello) = wait_hello(&relay).await;
    assert_eq!(hello.ticket, "ticket-1");
    wait_status(&t, is_online).await;
    assert!(calls.load(Ordering::SeqCst) >= 2);
}

// ─── 11.取票 entitlement(403)→ AuthFailed 终态,不连 relay ────────────────

#[tokio::test]
async fn ticket_entitlement_is_terminal_no_connect_attempt() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let provider: TokenProvider = Arc::new(move |_force_refresh| {
        let c = c.clone();
        Box::pin(async move {
            c.fetch_add(1, Ordering::SeqCst);
            Err(TokenError::Entitlement("远程访问需要有效订阅(403)".into()))
        })
    });
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    let status = wait_status(&t, |s| matches!(s, TransportStatus::AuthFailed { .. })).await;
    match status {
        TransportStatus::AuthFailed { reason } => {
            assert!(reason.contains("entitlement"), "got {reason}")
        }
        other => panic!("{other:?}"),
    }
    // 终态即收敛:不再取票、不发起任何 WS 连接。
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("终态收敛超时")
        .expect("supervisor panic");
    relay.expect_no_event(Duration::from_millis(300)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "403 后不得再取票");
}

// ─── 12.协议版本不兼容 → 终态(不进入 30s 热重连)──────────────────────────

#[tokio::test]
async fn unknown_protocol_version_is_terminal() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::AcceptWithVersion(PROTOCOL_VERSION + 1));
    let (provider, calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    wait_hello(&relay).await;
    let status = wait_status(&t, |s| matches!(s, TransportStatus::AuthFailed { .. })).await;
    match status {
        TransportStatus::AuthFailed { reason } => {
            assert!(reason.contains("协议版本不兼容"), "got {reason}")
        }
        other => panic!("{other:?}"),
    }
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    relay.expect_no_event(Duration::from_millis(300)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "版本不兼容终态后不得再取票"
    );
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("终态收敛超时")
        .expect("supervisor panic");
}

// ─── 13.握手挂起期间 disable → 立即收敛(不睡满 hello_timeout)────────────

#[tokio::test]
async fn shutdown_during_hung_handshake_converges_immediately() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::Ignore);
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config(relay.url(), provider);
    // hello_timeout 远大于收敛等待:若没有 shutdown 分支,本测试会以
    // 「等 handle 收敛」超时形态失败(派生上界,非裸墙钟断言)。
    cfg.hello_timeout = Duration::from_secs(60);
    let (_t, handle) = RelayTransport::start(cfg, shutdown_rx);

    wait_hello(&relay).await; // 握手已发出,对端一言不发
    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("shutdown 在挂起的握手期间必须即时收敛(5s ≪ 60s hello_timeout)")
        .expect("supervisor panic");
}

// ─── 14.定向其他 device 的入站帧被丢弃(纵深防御),正常帧不受影响 ─────────

#[tokio::test]
async fn misrouted_inbound_frame_is_dropped() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    let mut sub = t.subscribe();
    // 定向其他设备:必须被丢(不进 subscribe 流)。
    relay.send_app_routed(
        serde_json::json!({"kind": "cmd", "cmd_id": "bad", "cmd": "ping"}),
        "dev-other",
    );
    // 定向本机 / 不带路由字段:正常投递。
    relay.send_app(serde_json::json!({"kind": "cmd", "cmd_id": "ok", "cmd": "ping"}));
    let f = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("正常上行帧超时")
        .expect("broadcast 关闭");
    assert_eq!(
        f.payload["cmd_id"], "ok",
        "误投帧必须被丢弃,第一条到达的是正常帧"
    );
    // 连接保持健康(丢帧不断连)。
    assert!(is_online(&t.status().borrow()));
}

// ─── 15.帧上限不变量:超 MAX_FRAME_BYTES 的帧拒绝入队,连接不受影响 ──────

/// 2026-09-15 review I1:超限帧一旦出站,relay 以 closed reason=protocol
/// 关连,重连后出站缓冲冲刷同一帧形成 livelock —— 因此 send 入队前
/// 序列化校验,超限即以 FrameTooLarge 拒绝;连接与后续合法帧不受影响。
#[tokio::test]
async fn send_rejects_frame_over_max_bytes_and_connection_survives() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    // ~300 KiB 的 text_delta 帧(超 256 KiB 上限)。
    let oversized = delta_frame(&"x".repeat(300 * 1024));
    let err = t.send(oversized).await.unwrap_err();
    match err {
        RemoteError::FrameTooLarge { actual, max } => {
            assert_eq!(max, MAX_FRAME_BYTES);
            assert!(actual > MAX_FRAME_BYTES);
        }
        other => panic!("超限帧必须是 FrameTooLarge: {other:?}"),
    }

    // 连接健康、后续合法帧正常送达(livelock 不存在的直接证明)。
    assert!(is_online(&t.status().borrow()));
    t.send(ack_frame("after")).await.unwrap();
    match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
        MockEvent::App(_, f) => assert_eq!(f.payload["cmd_id"], "after"),
        other => panic!("{other:?}"),
    }
}

// ─── 16.mock 盖章是覆写而非透传(relay delta spec 改动 1;Task 13)────────

/// 简报 Step 1(mock_relay_stamps_from_device_id):device 发出的定向帧
/// 自填 `from_device_id: "fake"` → mock(镜像真实 relay)用连接认证身份
/// (hello 的 device_id)**覆写**后自环回投,from_client_id 清零,
/// target_device_id 盖回收件人(= 本机)。防「客户端自填身份」回退;
/// 跨连接(A→B)的同款验证在 tests/relay_live.rs(opt-in)。
#[tokio::test]
async fn mock_relay_stamps_from_device_id() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    let mut sub = t.subscribe();
    // 定向本机(dev-test = test_config 的 device_id)且恶意自填身份。
    t.send(AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: Some("dev-test".into()),
        from_device_id: Some("fake".into()),
        from_client_id: Some("fake-cli".into()),
        payload: serde_json::json!({"kind": "peer", "v": 1, "frame": {"kind": "bye"}}),
    })
    .await
    .unwrap();
    let f = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("自环回投超时")
        .expect("broadcast 关闭");
    assert_eq!(
        f.from_device_id.as_deref(),
        Some("dev-test"),
        "from_device_id 必须被覆写为连接认证身份,客户端自填不采信"
    );
    assert!(f.from_client_id.is_none(), "device 帧 from_client_id 清零");
    assert_eq!(f.target_device_id.as_deref(), Some("dev-test"));
}

// ─── 17.mock 定向投递盖 target=收件人(改动 2;Task 6 review 移交)─────────

/// send_app_from_device 的投递帧带 target_device_id = 收件人(本连接
/// device_id)—— relay_client 纵深防御「target 存在且 ≠ 本机 → 丢帧」
/// (上方 misrouted_inbound_frame_is_dropped 演习的反向:target == 本机
/// 必须放行)。
#[tokio::test]
async fn directed_frame_from_device_carries_recipient_target_and_passes_defense() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    let mut sub = t.subscribe();
    relay.send_app_from_device(
        serde_json::json!({"kind": "peer", "v": 1, "frame": {"kind": "hello", "device_name": "B 机", "agents": []}}),
        "dev-b",
    );
    let f = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("盖章定向帧必须通过纵深防御(target == 本机)")
        .expect("broadcast 关闭");
    assert_eq!(f.from_device_id.as_deref(), Some("dev-b"));
    assert!(
        f.from_client_id.is_none(),
        "device→device 帧不带 client 身份"
    );
    assert_eq!(
        f.target_device_id.as_deref(),
        Some("dev-test"),
        "定向投递必须盖 target=收件人(改动 2)"
    );
    assert!(is_online(&t.status().borrow()), "盖章帧不得误伤连接");
}

// ─── 单测:出站队列 / 退避节奏(无网络)─────────────────────────────────────

#[test]
fn next_backoff_doubles_and_caps() {
    let max = Duration::from_secs(30);
    let mut b = Duration::from_secs(1);
    let mut seq = vec![b];
    for _ in 0..8 {
        b = next_backoff(b, max);
        seq.push(b);
    }
    let secs: Vec<u64> = seq.iter().map(|d| d.as_secs()).collect();
    assert_eq!(secs, vec![1, 2, 4, 8, 16, 30, 30, 30, 30]);
}

#[test]
fn outbound_queue_full_of_non_droppable_rejects_non_droppable() {
    let q = OutboundQueue::new(2);
    q.push(ack_frame("a1")).unwrap();
    q.push(ack_frame("a2")).unwrap();
    // 队列全是不可丢帧:不可丢帧显式失败(授权帧绝不静默丢)。
    let err = q.push(ack_frame("a3")).unwrap_err();
    assert_eq!(err, RemoteError::BufferFull);
    // 可丢帧丢自己(静默 Ok)。
    q.push(delta_frame("x")).unwrap();
    assert_eq!(q.dropped_total(), 1);
    assert_eq!(q.len(), 2);
}

#[test]
fn outbound_queue_close_fails_push_and_unblocks_pop() {
    let q = OutboundQueue::new(4);
    q.push(ack_frame("a1")).unwrap();
    q.close();
    let err = q.push(ack_frame("a2")).unwrap_err();
    assert!(matches!(err, RemoteError::Closed(_)));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // 已缓存的一帧仍可取出,随后 None 收敛。
        assert!(q.pop().await.is_some());
        assert!(q.pop().await.is_none());
    });
}

#[tokio::test]
async fn ack_resolves_err_when_queue_closed_or_full() {
    // 队列已关闭。
    let q = OutboundQueue::new(1);
    q.close();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    assert!(matches!(
        q.push_with_ack(ack_frame("a1"), Some(tx)),
        Err(RemoteError::Closed(_))
    ));
    assert!(
        matches!(rx.try_recv(), Ok(Err(_))),
        "关闭队列的回执必须显式 Err"
    );

    // 满 + 不可丢帧。
    let q = OutboundQueue::new(1);
    q.push(ack_frame("a2")).unwrap();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    assert!(matches!(
        q.push_with_ack(ack_frame("a3"), Some(tx)),
        Err(RemoteError::BufferFull)
    ));
    assert!(
        matches!(rx.try_recv(), Ok(Err(_))),
        "BufferFull 的回执必须显式 Err"
    );
}

// ─── 「已上网」回执的时序(2026-10-20)─────────────────────────────────────
//
// 「审计 = 帧确实发出去了」这句话的事实依据就是本组用例:回执 resolve 于
// **WS 写完成之后**,不是入队时。若哪天有人把 resolve 提前到入队,
// `sent:true` 会静默退化成「已入队即送达」—— 而帧可能根本没出过本机
// (出站缓冲满 / 传输拒收 / 写失败),且不会有任何测试失败。
//
// 前两例用假 sink(可挂起 / 可注入失败)精确观测时序;第三例走真 mock
// relay 的真 WS,证明「回执 Ok」时帧确实到了对端。

/// 假 sink:记录写事件、可用闸挂起「WS 写」、可注入写失败。
///
/// 挂起闸挂在 `poll_flush`:`SinkExt::send` 的顺序是 poll_ready →
/// start_send → poll_flush,所以闸打开前「写未完成」—— 正是观察
/// 「回执不得提前 resolve」的窗口。
struct RecordingSink {
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    /// 写失败注入(start_send 阶段失败)。
    fail: bool,
    /// 写闸:Some 时 poll_flush 挂起直到闸开。
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl futures_util::Sink<tokio_tungstenite::tungstenite::Message> for RecordingSink {
    type Error = std::io::Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(
        self: Pin<&mut Self>,
        _item: tokio_tungstenite::tungstenite::Message,
    ) -> Result<(), Self::Error> {
        if self.fail {
            return Err(std::io::Error::other("injected write failure"));
        }
        self.events.lock().unwrap().push("write");
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        let events = this.events.clone();
        if let Some(gate) = this.gate.as_mut() {
            return match Pin::new(gate).poll(cx) {
                Poll::Ready(_) => {
                    events.lock().unwrap().push("flushed");
                    Poll::Ready(Ok(()))
                }
                Poll::Pending => Poll::Pending,
            };
        }
        events.lock().unwrap().push("flushed");
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn ack_resolves_only_after_ws_write_completes() {
    let q = OutboundQueue::new(4);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    q.push_with_ack(ack_frame("cmd-1"), Some(tx)).unwrap();
    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "入队时不得 resolve 回执(会把「已入队」误报成「已送达」)"
    );

    let f = q.pop().await.unwrap();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut sink = RecordingSink {
        events: events.clone(),
        fail: false,
        gate: Some(gate_rx),
    };
    let write =
        tokio::spawn(
            async move { write_frame_with_ack(&mut sink, f, Duration::from_secs(10)).await },
        );
    for _ in 0..500 {
        if events.lock().unwrap().contains(&"write") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "WS 写未完成时回执不得 resolve"
    );

    let _ = gate_tx.send(());
    write.await.unwrap().unwrap();
    assert_eq!(*events.lock().unwrap(), vec!["write", "flushed"]);
    assert!(
        matches!(rx.try_recv(), Ok(Ok(()))),
        "写完成后回执必须 Ok(帧确实上了 wire)"
    );
}

#[tokio::test]
async fn ack_resolves_err_when_ws_write_fails() {
    let q = OutboundQueue::new(4);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    q.push_with_ack(ack_frame("cmd-1"), Some(tx)).unwrap();
    let f = q.pop().await.unwrap();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut sink = RecordingSink {
        events,
        fail: true,
        gate: None,
    };
    let err = write_frame_with_ack(&mut sink, f, Duration::from_secs(10))
        .await
        .unwrap_err();
    assert!(err.contains("relay app 帧发送失败"), "错误文案: {err}");
    assert!(matches!(rx.try_recv(), Ok(Err(_))), "写失败回执必须 Err");
}

/// 真 WS 端到端:回执 Ok 时,帧确实已经到了 relay(2026-10-20)。
///
/// 补前两例覆盖不到的一环:假 sink 只证「时序」,这一例证「帧真的
/// 过了网络」—— 回执 Ok 与「帧到达对端」是同一件事的两面。
#[tokio::test]
async fn send_acked_resolves_ok_only_after_frame_reaches_the_relay() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    let mut ack = t.send_acked(ack_frame("cmd-1")).await.unwrap();
    // 帧确实到了 relay(mock 收到该帧)。
    match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
        MockEvent::App(app_id, f) => {
            assert_eq!(app_id, 1);
            assert_eq!(f.payload["cmd_id"], "cmd-1");
        }
        other => panic!("{other:?}"),
    }
    // 回执 Ok(WS 写已完成)。
    assert!(
        matches!(ack.try_recv(), Ok(Ok(()))),
        "帧到达 relay 后回执必须 Ok"
    );
}

// ─── Task 11:WSS 升级统一走应用级代理 ─────────────────────────────────────

async fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "等待 {what} 超时");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 连接经录制代理到达 WSS 目标(路径/query/headers 原样);代理代次
/// 变化 → `ConnEnd::ProxyChanged` → supervisor 只重连一次(新代理),
/// 且代理变更不写入 last_error。
#[tokio::test]
async fn relay_uses_proxy_and_reconnects_once_on_generation_change() {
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
        WsTargetBehavior::RelayHelloOk,
    )
    .await;
    let target_port = target.addr.port();
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let url = format!("wss://target.test:{target_port}/relay?room=1");
    let (t, handle) = RelayTransport::start(test_config(&url, provider), shutdown_rx);

    wait_status(&t, is_online).await;
    wait_until(
        || target.active.load(Ordering::SeqCst) == 1,
        "首条 WSS 连接",
    )
    .await;
    install(resolved(ProxyProtocol::Http, proxy_b.addr.port()));
    wait_until(|| target.hits.load(Ordering::SeqCst) == 2, "代理变更后重连").await;
    wait_status(&t, is_online).await;
    wait_until(
        || proxy_b.hits.load(Ordering::SeqCst) >= 1,
        "代理 B CONNECT",
    )
    .await;
    // 只应重连一次:再等一段时间不得出现第三条连接。
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        target.hits.load(Ordering::SeqCst),
        2,
        "代理代次变化只允许触发一次重连"
    );
    assert!(
        t.last_error().is_none(),
        "代理变更不是连接错误,不得写入 last_error"
    );

    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor 收敛超时")
        .expect("supervisor panic");

    let mut first = target.request();
    let mut second = target.request();
    if !first.starts_with("GET ") {
        std::mem::swap(&mut first, &mut second);
    }
    for request in [&first, &second] {
        assert!(
            request.starts_with("GET /relay?room=1"),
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
    drop(target);
}

/// 代理不可用:连接 fail closed(绝不直连目标),supervisor 持续重试
/// 不 panic,shutdown 后收敛。
#[tokio::test]
async fn relay_connection_fails_closed_when_proxy_unavailable() {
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
        WsTargetBehavior::RelayHelloOk,
    )
    .await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let url = format!("wss://target.test:{}/relay?room=1", target.addr.port());
    let (t, handle) = RelayTransport::start(test_config(&url, provider), shutdown_rx);

    let status = wait_status(&t, |s| {
        matches!(s, TransportStatus::Offline { reason } if reason.contains(crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE))
    })
    .await;
    let TransportStatus::Offline { reason } = status else {
        unreachable!()
    };
    assert!(
        !reason.contains("/Users/secret") && !reason.contains("target.test"),
        "错误不得泄漏配置路径/目标:{reason}"
    );
    let last_error = t.last_error().unwrap_or_default();
    assert!(
        last_error.contains(crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE),
        "fail-closed 文案缺失:{last_error}"
    );
    assert_eq!(
        target.hits.load(Ordering::SeqCst),
        0,
        "代理不可用时绝不能直连目标"
    );

    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor 收敛超时")
        .expect("supervisor panic");
    drop(target);
}

fn peer_v2_app_frame(target: &str, frame_json: serde_json::Value) -> AppFrame {
    AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: Some(target.into()),
        from_device_id: None,
        from_client_id: None,
        payload: serde_json::json!({
            "kind": "peer",
            "v": 2,
            "stream_id": "s1",
            "stream_seq": "1",
            "frame": frame_json
        }),
    }
}

#[tokio::test]
async fn token_bucket_allows_burst_20_and_enforces_80_fps() {
    tokio::time::pause();
    let mut bucket = TokenBucket::new(80, 20);
    for idx in 0..20 {
        let now = tokio::time::Instant::now();
        assert!(
            bucket.wait_duration(now).is_none(),
            "突发桶前 20 帧不得阻塞: idx={idx}"
        );
        bucket.consume(now);
    }
    let now = tokio::time::Instant::now();
    let wait = bucket
        .wait_duration(now)
        .expect("耗尽突发 20 帧后第 21 帧必须受 80fps 限流");
    assert_eq!(wait, Duration::from_nanos(12_500_000));

    tokio::time::advance(wait).await;
    let after = tokio::time::Instant::now();
    assert!(bucket.wait_duration(after).is_none());
    bucket.consume(after);
    assert!(bucket.wait_duration(after).is_some());
}

#[tokio::test]
async fn outbound_queue_prioritizes_tiers_and_coalesces_p2_in_place() {
    let q = OutboundQueue::new(16);

    // 1) RunState(busy/idle) 与 StatusUpdate 必须分通道合并：StatusUpdate 不得吞掉 Busy/Idle。
    let (tx_busy_1, mut rx_busy_1) = tokio::sync::oneshot::channel();
    let (tx_status_1, mut rx_status_1) = tokio::sync::oneshot::channel();
    let (tx_idle_2, mut rx_idle_2) = tokio::sync::oneshot::channel();
    let (tx_status_2, mut rx_status_2) = tokio::sync::oneshot::channel();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "busy",
                "access_mode": "observe",
                "excerpt": "busy-old"
            }),
        ),
        Some(tx_busy_1),
    )
    .unwrap();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "status_update",
                "access_mode": "observe",
                "excerpt": "status-old"
            }),
        ),
        Some(tx_status_1),
    )
    .unwrap();
    assert_eq!(q.coalesced_total(), 0);
    assert_eq!(q.len(), 2, "RunState 与 StatusUpdate 分通道不得互相覆盖");
    assert!(matches!(rx_busy_1.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_status_1.try_recv(), Err(TryRecvError::Empty)));

    // 2) 新 Idle 仅合并 RunState（busy-old -> Err），新 StatusUpdate 仅合并 StatusUpdate（status-old -> Err）。
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "idle",
                "access_mode": "observe",
                "excerpt": "idle-new"
            }),
        ),
        Some(tx_idle_2),
    )
    .unwrap();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "status_update",
                "access_mode": "observe",
                "excerpt": "status-new"
            }),
        ),
        Some(tx_status_2),
    )
    .unwrap();

    assert_eq!(q.coalesced_total(), 2);
    assert_eq!(q.len(), 2);
    assert!(
        matches!(rx_busy_1.try_recv(), Ok(Err(_))),
        "被 RunState 合并淘汰的旧 Busy 回执必须收口 Err"
    );
    assert!(
        matches!(rx_status_1.try_recv(), Ok(Err(_))),
        "被 StatusUpdate 合并淘汰的旧 StatusUpdate 回执必须收口 Err"
    );
    assert!(matches!(rx_idle_2.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_status_2.try_recv(), Err(TryRecvError::Empty)));

    // 3) 再塞入不同 pane 的 P1 边沿、P0 读请求、不同设备的 P0 Bye（应插队 P0 队头且各自保留），
    //    校验出队按 P0(Bye) > P0(Read) > P1 > P2 弹出，且 stream_seq 按出队序严格递增 1..=5。
    q.push(peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "agent_event",
            "pane_id": "pane-2",
            "agent_id": "codex",
            "generation": "1:2",
            "event_kind": "waiting",
            "access_mode": "control"
        }),
    ))
    .unwrap();
    q.push(peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "read_request",
            "request_id": "req-1",
            "pane_id": "pane-1",
            "agent_id": "codex",
            "generation": "1:1",
            "op": "screen",
            "strict_scrub": false
        }),
    ))
    .unwrap();
    q.push(peer_v2_app_frame(
        "dev-bye",
        serde_json::json!({
            "type": "bye",
            "reason": "shutdown"
        }),
    ))
    .unwrap();

    let mut popped = Vec::new();
    let mut seqs = Vec::new();
    while !q.is_empty() {
        let item = q.pop().await.unwrap();
        let env: serde_json::Value = serde_json::from_str(&item.text).unwrap();
        seqs.push(env["payload"]["stream_seq"].as_str().unwrap().to_string());
        let inner = &env["payload"]["frame"];
        let label = inner["type"].as_str().unwrap().to_string();
        if label == "agent_event" {
            let ek = inner["event_kind"].as_str().unwrap();
            let ex = inner["excerpt"].as_str().unwrap_or("");
            popped.push(format!("agent_event:{ek}:{ex}"));
        } else {
            popped.push(label);
        }
    }
    assert_eq!(
        popped,
        vec![
            "bye",
            "read_request",
            "agent_event:waiting:",
            "agent_event:idle:idle-new",
            "agent_event:status_update:status-new",
        ]
    );
    assert_eq!(
        seqs,
        vec!["1", "2", "3", "4", "5"],
        "stream_seq 必须在出队写 wire 前按实际出队顺序单调分配"
    );
}

#[tokio::test]
async fn write_frame_with_ack_times_out_when_sink_hangs() {
    let q = OutboundQueue::new(4);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    q.push_with_ack(ack_frame("cmd-timeout"), Some(tx)).unwrap();
    let f = q.pop().await.unwrap();
    let (_gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let mut sink = RecordingSink {
        events: Arc::new(std::sync::Mutex::new(Vec::new())),
        fail: false,
        gate: Some(gate_rx),
    };
    let err = write_frame_with_ack(&mut sink, f, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(err.contains("超时"), "期望写超时报错: {err}");
    assert!(matches!(rx.try_recv(), Ok(Err(_))));
}

#[tokio::test]
async fn supervisor_shutdown_drains_queued_acks_with_err() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let provider: TokenProvider = Arc::new(move |_| {
        let c = c.clone();
        Box::pin(async move {
            c.fetch_add(1, Ordering::SeqCst);
            Err(TokenError::Transient("offline".into()))
        })
    });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config("ws://127.0.0.1:9", provider);
    cfg.reconnect_min = Duration::from_secs(10);
    let (t, handle) = RelayTransport::start(cfg, shutdown_rx);

    wait_status(&t, |s| matches!(s, TransportStatus::Offline { .. })).await;
    let ack = t
        .send_acked(ack_frame("queued-while-offline"))
        .await
        .unwrap();
    shutdown_tx.send(true).unwrap();

    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor shutdown 超时")
        .expect("supervisor panic");

    let res = tokio::time::timeout(Duration::from_secs(1), ack)
        .await
        .expect("挂起 ack 必须随 supervisor 退出立即排空");
    assert!(
        matches!(res, Ok(Err(_))),
        "supervisor 退出排空队列必须返回 Ok(Err): {res:?}"
    );
}

#[tokio::test]
async fn ticket_expiring_forces_refresh_and_cancels_on_disconnect() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let initial_flags = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let dropped_slow = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));

    struct DropFlag(Arc<AtomicUsize>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let flags_c = initial_flags.clone();
    let drop_c = dropped_slow.clone();
    let entered_c = entered_tx.clone();
    let provider: TokenProvider = Arc::new(move |force_refresh| {
        let flags_c = flags_c.clone();
        let drop_c = drop_c.clone();
        let entered_c = entered_c.clone();
        Box::pin(async move {
            flags_c.lock().unwrap().push(force_refresh);
            if force_refresh {
                let _sentinel = DropFlag(drop_c);
                if let Some(tx) = entered_c.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok("forced-ticket".into())
            } else {
                Ok("init-ticket".into())
            }
        })
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut cfg = test_config(relay.url(), provider);
    cfg.reconnect_min = Duration::from_millis(50);
    let (t, _handle) = RelayTransport::start(cfg, shutdown_rx);
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    // 触发 TicketExpiring -> 后台任务应传 force_refresh=true。
    relay.send_ticket_expiring(0);
    let _ = tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("TicketExpiring 必须触发 provider(true)");
    assert_eq!(initial_flags.lock().unwrap().as_slice(), &[false, true]);

    // 断连时连接作用域 Guard 应立即 abort 挂起的续票任务。
    relay.drop_connection();
    wait_until(
        || dropped_slow.load(Ordering::SeqCst) == 1,
        "断连取消挂起续票 task",
    )
    .await;
    shutdown_tx.send(true).unwrap();
}

#[tokio::test]
async fn undeliverable_throttled_per_device_preserves_other_presence() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-1"]);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, _handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    let mut rx = t.subscribe_presence();

    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    // 连续注入 30 个同设备 Undeliverable（> PRESENCE_BROADCAST_CAPACITY=16），
    // 若无节流会直接挤掉随后到达的 dev-live 上线事件。
    for _ in 0..30 {
        relay.send_undeliverable("dev-dead");
    }
    relay.send_presence("dev-live", true, "Live Mac");

    let mut seen_dead = 0usize;
    let mut seen_live = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !seen_live {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Ok(p)) => {
                if p.device_id == "dev-dead" && !p.online {
                    seen_dead += 1;
                } else if p.device_id == "dev-live" && p.online {
                    seen_live = true;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                panic!("presence 通道被 Undeliverable 冲爆丢失帧: lagged={n}");
            }
            other => panic!("等待 presence 异常: {other:?}"),
        }
    }
    assert!(seen_live, "dev-live 在线事件不得被 Undeliverable 挤丢");
    assert_eq!(seen_dead, 1, "同设备连续 Undeliverable 必须冷却去重为 1 条");
}

#[tokio::test]
async fn p1_evicts_older_same_pane_p2_and_bye_evicts_older_device_events_resolving_acks_err() {
    let q = OutboundQueue::new(16);

    // 1) 同 (dev-a, pane-1) 的两条 P2（Busy + StatusUpdate）在 Exited 到来时须全部被因果驱逐；
    //    无关 pane-2 保留。
    let (tx_p1_busy, mut rx_p1_busy) = tokio::sync::oneshot::channel();
    let (tx_p1_status, mut rx_p1_status) = tokio::sync::oneshot::channel();
    let (tx_p2_busy, mut rx_p2_busy) = tokio::sync::oneshot::channel();
    let (tx_p1_exited, mut rx_p1_exited) = tokio::sync::oneshot::channel();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "busy",
                "access_mode": "observe"
            }),
        ),
        Some(tx_p1_busy),
    )
    .unwrap();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "status_update",
                "access_mode": "observe"
            }),
        ),
        Some(tx_p1_status),
    )
    .unwrap();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-2",
                "agent_id": "codex",
                "generation": "1:2",
                "event_kind": "busy",
                "access_mode": "observe"
            }),
        ),
        Some(tx_p2_busy),
    )
    .unwrap();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "exited",
                "access_mode": "observe"
            }),
        ),
        Some(tx_p1_exited),
    )
    .unwrap();

    assert!(matches!(rx_p1_busy.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p1_status.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p2_busy.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_p1_exited.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(q.len(), 2);

    // 2) 再入队 dev-a Hello 与 dev-b Busy，随后给 dev-a 发 Bye：
    //    dev-a 尚未出队的 Hello / Exited(pane-1) / Busy(pane-2) 必须被因果清理且 ack 收口 Err，
    //    无关设备 dev-b 完整保留。
    let (tx_hello_a, mut rx_hello_a) = tokio::sync::oneshot::channel();
    let (tx_dev_b, mut rx_dev_b) = tokio::sync::oneshot::channel();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "hello",
                "device_name": "Self",
                "protocol_v": 2
            }),
        ),
        Some(tx_hello_a),
    )
    .unwrap();
    q.push_with_ack(
        peer_v2_app_frame(
            "dev-b",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-9",
                "agent_id": "codex",
                "generation": "9:1",
                "event_kind": "busy",
                "access_mode": "observe"
            }),
        ),
        Some(tx_dev_b),
    )
    .unwrap();
    q.push(peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "bye",
            "reason": "shutdown"
        }),
    ))
    .unwrap();

    assert!(matches!(rx_hello_a.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p1_exited.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p2_busy.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_dev_b.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(q.len(), 2);

    let first = q.pop().await.unwrap();
    let first_env: serde_json::Value = serde_json::from_str(&first.text).unwrap();
    assert_eq!(first_env["target_device_id"], "dev-a");
    assert_eq!(first_env["payload"]["frame"]["type"], "bye");
    assert_eq!(first_env["payload"]["stream_seq"], "1");

    let second = q.pop().await.unwrap();
    let second_env: serde_json::Value = serde_json::from_str(&second.text).unwrap();
    assert_eq!(second_env["target_device_id"], "dev-b");
    assert_eq!(second_env["payload"]["frame"]["type"], "agent_event");
    assert_eq!(second_env["payload"]["stream_seq"], "2");
}

#[tokio::test]
async fn spa_all_non_delta_events_preserve_p1_fifo_order() {
    let q = OutboundQueue::new(16);
    q.push(delta_frame("chunk-1")).unwrap();
    q.push(app_frame(DownPayload::Event(EventPayload {
        conversation_id: "conv-1".into(),
        generation: 1,
        event: LlmEvent::ToolCallStarted {
            conversation_id: "conv-1".into(),
            message_id: "m1".into(),
            tool_call_id: "tc-1".into(),
            name: "probe_env".into(),
            args: serde_json::json!({}),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 1,
        },
    })))
    .unwrap();
    q.push(grant_frame()).unwrap();
    q.push(app_frame(DownPayload::Event(EventPayload {
        conversation_id: "conv-1".into(),
        generation: 1,
        event: LlmEvent::AssistantFinished {
            conversation_id: "conv-1".into(),
            message_id: "m1".into(),
            finish_reason: "stop".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 2,
        },
    })))
    .unwrap();
    q.push(app_frame(DownPayload::Event(EventPayload {
        conversation_id: "conv-1".into(),
        generation: 1,
        event: LlmEvent::ChatFinished {
            conversation_id: "conv-1".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 3,
        },
    })))
    .unwrap();

    let mut kinds = Vec::new();
    while !q.is_empty() {
        let item = q.pop().await.unwrap();
        let env: serde_json::Value = serde_json::from_str(&item.text).unwrap();
        kinds.push(
            env["payload"]["event"]["kind"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    // 任意带 spa_stream 的 P1 帧（tool_call_started / grant / assistant_finished / chat_finished）
    // 都必须严格遵守同流因果序，等更早入队的同流 text_delta 出队后才允许放行。
    assert_eq!(
        kinds,
        vec![
            "text_delta",
            "tool_call_started",
            "tui_control_grant_requested",
            "assistant_finished",
            "chat_finished",
        ]
    );
}

#[tokio::test]
async fn spa_causal_barrier_is_per_stream_and_uses_priority_inheritance() {
    let delta_for = |conv: &str, gen: u64, text: &str| {
        app_frame(DownPayload::Event(EventPayload {
            conversation_id: conv.into(),
            generation: gen,
            event: LlmEvent::TextDelta {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                delta: text.into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 1,
            },
        }))
    };
    let tool_for = |conv: &str, gen: u64, name: &str| {
        app_frame(DownPayload::Event(EventPayload {
            conversation_id: conv.into(),
            generation: gen,
            event: LlmEvent::ToolCallStarted {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                tool_call_id: "tc-1".into(),
                name: name.into(),
                args: serde_json::json!({}),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 2,
            },
        }))
    };

    // 场景 1：跨流不互相阻塞 + 优先级继承。
    // - conv-bg 有大量更早入队的 P2 delta（无 P1 阻塞）
    // - conv-a 先入队 P2 delta-a1，再入队 P1 tool-a，再入队 P2 delta-a2
    // - conv-b 仅入队 P1 tool-b（无更早 P2 阻塞）
    // 期望出队顺序：
    //   1) conv-b 的 tool-b（跨流 P1 不被 conv-a 阻塞）
    //   2) conv-a 的 delta-a1（优先级继承：抢在 conv-bg 的 P2 之前出队以解除 tool-a 阻塞）
    //   3) conv-a 的 tool-a（解除阻塞后立即作为 P1 出队）
    //   4) conv-bg 的 bg-1 / bg-2（普通 P2 FIFO）
    //   5) conv-a 的 delta-a2（晚于 tool-a 的 P2 保持在后面）
    let q = OutboundQueue::new(16);
    q.push(delta_for("conv-bg", 1, "bg-1")).unwrap();
    q.push(delta_for("conv-bg", 1, "bg-2")).unwrap();
    q.push(delta_for("conv-a", 1, "a-1")).unwrap();
    q.push(tool_for("conv-a", 1, "tool-a")).unwrap();
    q.push(delta_for("conv-a", 1, "a-2")).unwrap();
    q.push(tool_for("conv-b", 1, "tool-b")).unwrap();

    let mut order = Vec::new();
    while !q.is_empty() {
        let item = q.pop().await.unwrap();
        let env: serde_json::Value = serde_json::from_str(&item.text).unwrap();
        let conv = env["payload"]["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let ev = &env["payload"]["event"];
        let tag = if let Some(d) = ev.get("delta").and_then(|v| v.as_str()) {
            format!("{conv}:delta:{d}")
        } else {
            format!("{conv}:tool:{}", ev["name"].as_str().unwrap())
        };
        order.push(tag);
    }

    assert_eq!(
        order,
        vec![
            "conv-b:tool:tool-b",
            "conv-a:delta:a-1",
            "conv-a:tool:tool-a",
            "conv-bg:delta:bg-1",
            "conv-bg:delta:bg-2",
            "conv-a:delta:a-2",
        ]
    );
}

#[tokio::test]
async fn end_to_end_relay_peer_sender_outbound_queue_to_peer_event_streams_and_projection() {
    use super::super::peer_agent_access::AgentProjection;
    use super::super::peer_event_stream::PeerEventStreams;
    use super::super::peer_protocol::{
        decode_peer_envelope, PeerAccessMode, PeerAgentEventKind, PeerAgentEventV2,
        PeerDecodeOutcome, PeerFrameV2, PeerHelloV2, PeerStateProjection, PEER_PROTOCOL_VERSION,
    };
    use super::super::peer_sender::{PeerSender, RelayPeerSender};
    use crate::agents::observation::{BackgroundCompleteness, PendingState};
    use crate::agents::state_projection::{
        EvidenceHealth, ProjectedActivity, ProjectedTurn, ProjectionSource,
    };
    use crate::agents::state_registry::AgentRunState;

    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;

    // 门控 TokenProvider：在握手发帧前先压入复杂混合流量，覆盖跨 pane 合并 / P1 超车与驱逐 /
    // Hello 插队 / Busy->Exited 防复活 / StatusUpdate 保留 Idle 全路径。
    let (gate_tx, gate_rx) = watch::channel(false);
    let provider: TokenProvider = Arc::new(move |_force| {
        let mut rx = gate_rx.clone();
        Box::pin(async move {
            let _ = rx.wait_for(|v| *v).await;
            Ok("ticket-e2e".to_string())
        })
    });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport, handle) =
        RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);
    let transport = Arc::new(transport);
    let sender = RelayPeerSender::new(transport);

    let make_event = |pane_id: &str,
                      generation: &str,
                      event_kind: PeerAgentEventKind,
                      excerpt: Option<&str>,
                      waiting_token: Option<&str>,
                      state_projection: Option<PeerStateProjection>| {
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: pane_id.into(),
            agent_id: "codex".into(),
            generation: generation.into(),
            event_kind,
            access_mode: PeerAccessMode::Control,
            instance_number: None,
            excerpt: excerpt.map(str::to_owned),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            options: vec![],
            waiting_token: waiting_token.map(str::to_owned),
            status: None,
            native_observation: None,
            state_projection,
        })
    };

    let state_proj = PeerStateProjection {
        activity: ProjectedActivity::IdleCandidate,
        turn: ProjectedTurn::Unknown,
        pending_permission_count: 0,
        pending_input_count: 0,
        pending_permission_state: PendingState::Unknown,
        pending_input_state: PendingState::Unknown,
        pending_conflict: false,
        background_count: 0,
        background_completeness: BackgroundCompleteness::Unknown,
        background_health: EvidenceHealth::Fresh,
        compatibility_state: None,
        compatibility_epoch: None,
        capability_evidence: None,
        channel_screen: EvidenceHealth::Fresh,
        channel_native_hook: EvidenceHealth::Unknown,
        activity_source: Some(ProjectionSource::Screen),
        activity_confidence: None,
        activity_health: EvidenceHealth::Fresh,
        activity_conflict: false,
        activity_observed_at_ms: Some(1_700_000_000_000),
    };

    // 场景 1~5 入队：
    let mut ack_p1_busy = sender
        .send_to_acked(
            "dev-receiver",
            make_event(
                "pane-1",
                "1:1",
                PeerAgentEventKind::Busy,
                Some("p1-busy"),
                None,
                None,
            ),
        )
        .unwrap();
    let mut ack_p2_busy = sender
        .send_to_acked(
            "dev-receiver",
            make_event(
                "pane-2",
                "2:1",
                PeerAgentEventKind::Busy,
                Some("p2-busy"),
                None,
                None,
            ),
        )
        .unwrap();
    let ack_p1_idle = sender
        .send_to_acked(
            "dev-receiver",
            make_event(
                "pane-1",
                "1:1",
                PeerAgentEventKind::Idle,
                Some("p1-idle"),
                None,
                None,
            ),
        )
        .unwrap();
    let ack_p1_status = sender
        .send_to_acked(
            "dev-receiver",
            make_event(
                "pane-1",
                "1:1",
                PeerAgentEventKind::StatusUpdate,
                None,
                None,
                Some(state_proj.clone()),
            ),
        )
        .unwrap();
    let ack_p2_waiting = sender
        .send_urgent_acked(
            "dev-receiver",
            make_event(
                "pane-2",
                "2:1",
                PeerAgentEventKind::Waiting,
                Some("need approval"),
                Some("wt-2"),
                None,
            ),
        )
        .unwrap();
    let mut ack_p3_busy = sender
        .send_to_acked(
            "dev-receiver",
            make_event(
                "pane-3",
                "3:1",
                PeerAgentEventKind::Busy,
                Some("p3-busy"),
                None,
                None,
            ),
        )
        .unwrap();
    let ack_p3_exited = sender
        .send_urgent_acked(
            "dev-receiver",
            make_event(
                "pane-3",
                "3:1",
                PeerAgentEventKind::Exited,
                None,
                None,
                None,
            ),
        )
        .unwrap();
    // P0 Hello 最晚入队，必须优先于 P1/P2 出队且获得最小 stream_seq=1。
    let ack_hello = sender
        .send_urgent_acked(
            "dev-receiver",
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Test Mac".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        )
        .unwrap();

    // 被覆盖/因果驱逐的旧帧 ack 立即收口 Err。
    assert!(matches!(ack_p1_busy.try_recv(), Ok(Err(_))));
    assert!(matches!(ack_p2_busy.try_recv(), Ok(Err(_))));
    assert!(matches!(ack_p3_busy.try_recv(), Ok(Err(_))));

    // 放行建连，将幸存 5 帧真实写过 WebSocket 到 MockRelay。
    gate_tx.send(true).unwrap();
    wait_hello(&relay).await;

    let mut received_frames = Vec::new();
    for _ in 0..5 {
        match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => {
                assert_eq!(f.target_device_id.as_deref(), Some("dev-receiver"));
                match decode_peer_envelope(&f.payload) {
                    PeerDecodeOutcome::Valid(env) => received_frames.push(env),
                    other => panic!("期望有效 v2 信封: {other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
    }
    relay.expect_no_event(Duration::from_millis(80)).await;

    assert!(matches!(ack_hello.await, Ok(Ok(()))));
    assert!(matches!(ack_p2_waiting.await, Ok(Ok(()))));
    assert!(matches!(ack_p3_exited.await, Ok(Ok(()))));
    assert!(matches!(ack_p1_idle.await, Ok(Ok(()))));
    assert!(matches!(ack_p1_status.await, Ok(Ok(()))));

    // 按接收端真流序校验：无一帧因 stream_seq 倒挂被丢弃。
    let mut streams = PeerEventStreams::default();
    let mut projection = AgentProjection::default();
    // 预置一个 pane-3 活跃条，验证 wire 上的 Exited 能摘掉且不会有过期 Busy 重生。
    assert!(projection.apply(
        "dev-test",
        "Test Mac",
        &PeerAgentEventV2 {
            pane_id: "pane-3".into(),
            agent_id: "codex".into(),
            generation: "3:1".into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Control,
            instance_number: None,
            excerpt: None,
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        100,
    ));

    let wire_summary: Vec<(u64, &'static str)> = received_frames
        .iter()
        .map(|env| (env.stream_seq, env.frame.frame_type_name()))
        .collect();
    assert_eq!(
        wire_summary,
        vec![
            (1, "hello"),
            (2, "agent_event"),
            (3, "agent_event"),
            (4, "agent_event"),
            (5, "agent_event"),
        ]
    );

    for env in &received_frames {
        assert!(
            streams
                .accept_authenticated("dev-test", env, true)
                .is_some(),
            "按出队序到达的帧不得被 stream_seq 闸拦截: {env:?}"
        );
        if let PeerFrameV2::AgentEvent(ev) = &env.frame {
            assert!(projection.apply("dev-test", "Test Mac", ev, 200));
        }
    }

    let p1 = projection
        .get("dev-test", "pane-1")
        .expect("pane-1 必须保留");
    assert_eq!(p1.state, AgentRunState::Idle, "StatusUpdate 不得回退 Idle");
    assert_eq!(p1.excerpt, "p1-idle");
    assert_eq!(p1.state_projection.as_ref(), Some(&state_proj));

    let p2 = projection
        .get("dev-test", "pane-2")
        .expect("pane-2 必须保留");
    assert_eq!(p2.state, AgentRunState::Waiting);
    assert_eq!(p2.waiting_token.as_deref(), Some("wt-2"));

    assert!(
        projection.get("dev-test", "pane-3").is_none(),
        "pane-3 退出后不得被同 pane 旧 Busy 复活"
    );

    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor 收敛超时")
        .expect("supervisor panic");
}

struct RecordingTextSink {
    sent_texts: Arc<std::sync::Mutex<Vec<String>>>,
}

impl futures_util::Sink<tokio_tungstenite::tungstenite::Message> for RecordingTextSink {
    type Error = std::io::Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(
        self: Pin<&mut Self>,
        item: tokio_tungstenite::tungstenite::Message,
    ) -> Result<(), Self::Error> {
        if let tokio_tungstenite::tungstenite::Message::Text(text) = item {
            self.sent_texts.lock().unwrap().push(text.to_string());
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

fn spa_event_frame(conv_id: &str, generation: u64, event: LlmEvent) -> AppFrame {
    app_frame(DownPayload::Event(EventPayload {
        conversation_id: conv_id.into(),
        generation,
        event,
    }))
}

#[tokio::test]
async fn spa_terminal_waits_for_earlier_deltas_without_stalling_other_streams() {
    let q = OutboundQueue::new(64);
    for i in 0..5 {
        q.push(spa_event_frame(
            "conv-1",
            1,
            LlmEvent::TextDelta {
                conversation_id: "conv-1".into(),
                message_id: "m1".into(),
                delta: format!("d1-{i}"),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: i,
            },
        ))
        .unwrap();
    }
    q.push(spa_event_frame(
        "conv-1",
        1,
        LlmEvent::AssistantFinished {
            conversation_id: "conv-1".into(),
            message_id: "m1".into(),
            finish_reason: "tool_calls".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 10,
        },
    ))
    .unwrap();
    q.push(spa_event_frame(
        "conv-1",
        1,
        LlmEvent::TextDelta {
            conversation_id: "conv-1".into(),
            message_id: "m2".into(),
            delta: "d2-0".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 11,
        },
    ))
    .unwrap();
    q.push(spa_event_frame(
        "conv-1",
        1,
        LlmEvent::ChatFinished {
            conversation_id: "conv-1".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 12,
        },
    ))
    .unwrap();
    // 另一会话的 P1 grant 不得被 conv-1 的 delta 积压饿死。
    q.push(spa_event_frame(
        "conv-2",
        1,
        LlmEvent::TuiControlGrantRequested {
            conversation_id: "conv-2".into(),
            tab_id: "t1".into(),
            agent_id: "codex".into(),
            pid: 1,
            ts: 13,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        },
    ))
    .unwrap();

    let sent_texts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut sink = RecordingTextSink {
        sent_texts: sent_texts.clone(),
    };
    while !q.is_empty() {
        let f = q.pop().await.unwrap();
        assert!(
            write_frame_with_ack_checked(&mut sink, f, Duration::from_secs(1))
                .await
                .unwrap()
        );
    }

    let summary: Vec<(String, String, String)> = sent_texts
        .lock()
        .unwrap()
        .iter()
        .map(|raw| {
            let env: serde_json::Value = serde_json::from_str(raw).unwrap();
            let conv = env["payload"]["conversation_id"]
                .as_str()
                .unwrap()
                .to_string();
            let kind = env["payload"]["event"]["kind"]
                .as_str()
                .unwrap()
                .to_string();
            let delta = env["payload"]["event"]["delta"]
                .as_str()
                .unwrap_or("")
                .to_string();
            (conv, kind, delta)
        })
        .collect();

    assert_eq!(
        summary,
        vec![
            (
                "conv-2".into(),
                "tui_control_grant_requested".into(),
                "".into()
            ),
            ("conv-1".into(), "text_delta".into(), "d1-0".into()),
            ("conv-1".into(), "text_delta".into(), "d1-1".into()),
            ("conv-1".into(), "text_delta".into(), "d1-2".into()),
            ("conv-1".into(), "text_delta".into(), "d1-3".into()),
            ("conv-1".into(), "text_delta".into(), "d1-4".into()),
            ("conv-1".into(), "assistant_finished".into(), "".into()),
            ("conv-1".into(), "text_delta".into(), "d2-0".into()),
            ("conv-1".into(), "chat_finished".into(), "".into()),
        ]
    );
}

#[tokio::test]
async fn end_to_end_spa_backlog_delivers_all_deltas_strictly_before_terminal() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (gate_tx, gate_rx) = watch::channel(false);
    let provider: TokenProvider = Arc::new(move |_force| {
        let mut rx = gate_rx.clone();
        Box::pin(async move {
            let _ = rx.wait_for(|v| *v).await;
            Ok("ticket-spa-order".to_string())
        })
    });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    let delta_count = 30usize;
    for i in 0..delta_count {
        t.send(spa_event_frame(
            "conv-e2e",
            7,
            LlmEvent::TextDelta {
                conversation_id: "conv-e2e".into(),
                message_id: "msg-1".into(),
                delta: format!("chunk-{i}"),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: i as i64,
            },
        ))
        .await
        .unwrap();
    }
    t.send(spa_event_frame(
        "conv-e2e",
        7,
        LlmEvent::ReasoningDelta {
            conversation_id: "conv-e2e".into(),
            message_id: "msg-1".into(),
            delta: "reason-tail".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 100,
        },
    ))
    .await
    .unwrap();
    t.send(spa_event_frame(
        "conv-e2e",
        7,
        LlmEvent::AssistantFinished {
            conversation_id: "conv-e2e".into(),
            message_id: "msg-1".into(),
            finish_reason: "stop".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 101,
        },
    ))
    .await
    .unwrap();
    t.send(spa_event_frame(
        "conv-e2e",
        7,
        LlmEvent::ChatFinished {
            conversation_id: "conv-e2e".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 102,
        },
    ))
    .await
    .unwrap();

    gate_tx.send(true).unwrap();
    wait_hello(&relay).await;
    wait_status(&t, is_online).await;

    let total = delta_count + 3;
    let mut received = Vec::with_capacity(total);
    for _ in 0..total {
        match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => received.push(f.payload),
            other => panic!("{other:?}"),
        }
    }

    for (i, payload) in received[..delta_count].iter().enumerate() {
        assert_eq!(payload["event"]["kind"], "text_delta");
        assert_eq!(payload["event"]["delta"], format!("chunk-{i}"));
    }
    assert_eq!(received[delta_count]["event"]["kind"], "reasoning_delta");
    assert_eq!(
        received[delta_count + 1]["event"]["kind"],
        "assistant_finished"
    );
    assert_eq!(received[delta_count + 2]["event"]["kind"], "chat_finished");

    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor 收敛超时")
        .expect("supervisor panic");
}

#[tokio::test]
async fn pre_send_guard_drops_revoked_frames_before_socket_write_and_resolves_ack_err() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    let q = OutboundQueue::new(8);
    let allow = Arc::new(AtomicBool::new(true));
    let guard_calls = Arc::new(AtomicUsize::new(0));
    let allow_c = allow.clone();
    let calls_c = guard_calls.clone();
    let guard: PreSendGuard = Arc::new(move || {
        calls_c.fetch_add(1, AtomicOrdering::AcqRel);
        allow_c.load(AtomicOrdering::Acquire)
    });

    let (tx_drop, mut rx_drop) = tokio::sync::oneshot::channel();
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "waiting",
                "access_mode": "control",
                "excerpt": "SECRET_EXCERPT"
            }),
        ),
        OutboundFrameMeta {
            peer_target_device_id: Some("dev-a".into()),
            peer_pane_id: Some("pane-1".into()),
            sensitive_peer_content: true,
            ..Default::default()
        },
        Some(guard.clone()),
        Some(tx_drop),
    )
    .unwrap();
    assert_eq!(
        guard_calls.load(AtomicOrdering::Acquire),
        1,
        "入队校验仅应调用一次 guard"
    );

    // 在 pop() 之后、真正写出 sink 之前翻转 guard 为 false：必须零写出且 ack 收口 Err；
    // 且 pop() 不应重复调用 guard，仅入队 + write_frame_with_ack_checked 共 2 次。
    let popped = q.pop().await.unwrap();
    assert_eq!(
        guard_calls.load(AtomicOrdering::Acquire),
        1,
        "pop() 不得重复调用 guard"
    );
    allow.store(false, AtomicOrdering::Release);

    let sent_texts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut sink = RecordingTextSink {
        sent_texts: sent_texts.clone(),
    };
    let wrote = write_frame_with_ack_checked(&mut sink, popped, Duration::from_secs(1))
        .await
        .expect("guard 拒发不应把健康连接判为写错误");
    assert!(!wrote);
    assert_eq!(
        guard_calls.load(AtomicOrdering::Acquire),
        2,
        "每帧生命周期只允许入队 1 次 + 写出前 1 次 guard 调用"
    );
    assert!(
        sent_texts.lock().unwrap().is_empty(),
        "被拒帧绝不能写上 socket"
    );
    assert!(matches!(rx_drop.try_recv(), Ok(Err(_))));

    // 入队时 guard 已为 false 时立即拒收并收口 Err。
    let (tx_imm, mut rx_imm) = tokio::sync::oneshot::channel();
    let err = q
        .push_checked_with_ack(
            ack_frame("never"),
            OutboundFrameMeta::default(),
            Some(guard),
            Some(tx_imm),
        )
        .unwrap_err();
    assert!(matches!(err, RemoteError::Closed(_)));
    assert!(matches!(rx_imm.try_recv(), Ok(Err(_))));
    assert_eq!(guard_calls.load(AtomicOrdering::Acquire), 3);
}

#[tokio::test]
async fn purge_peer_queued_removes_sensitive_frames_across_tiers_preserving_control_frames() {
    let q = OutboundQueue::new(16);

    let (tx_p1_wait, mut rx_p1_wait) = tokio::sync::oneshot::channel();
    let (tx_p1_busy, mut rx_p1_busy) = tokio::sync::oneshot::channel();
    let (tx_p1_read, mut rx_p1_read) = tokio::sync::oneshot::channel();
    let (tx_p1_exited, mut rx_p1_exited) = tokio::sync::oneshot::channel();
    let (tx_p1_grant, mut rx_p1_grant) = tokio::sync::oneshot::channel();
    let (tx_bye, mut rx_bye) = tokio::sync::oneshot::channel();
    let (tx_p2_wait, mut rx_p2_wait) = tokio::sync::oneshot::channel();
    let (tx_dev_b, mut rx_dev_b) = tokio::sync::oneshot::channel();

    // 受保护控制帧：Exited / GrantSync（先入队 Exited 以免 P1Edge 因果驱逐同 pane 的 P2 遥测，
    // 从而确保 P0/P1/P2 三层同时驻留队列；即便误传 sensitive_peer_content=true 也绝不可清除）
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "exited",
                "access_mode": "off"
            }),
        ),
        OutboundFrameMeta {
            peer_target_device_id: Some("dev-a".into()),
            peer_pane_id: Some("pane-1".into()),
            sensitive_peer_content: true,
            ..Default::default()
        },
        None,
        Some(tx_p1_exited),
    )
    .unwrap();
    // P1 敏感事件（dev-a, pane-1）
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "waiting",
                "access_mode": "control",
                "excerpt": "secret-1"
            }),
        ),
        OutboundFrameMeta::default(),
        None,
        Some(tx_p1_wait),
    )
    .unwrap();
    // P2 敏感遥测（dev-a, pane-1）
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "busy",
                "access_mode": "control"
            }),
        ),
        OutboundFrameMeta::default(),
        None,
        Some(tx_p1_busy),
    )
    .unwrap();
    // P0 成功 ReadReply（标记 pane-1）
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "read_reply",
                "request_id": "req-1",
                "result": { "status": "ok", "text": "SECRET_SCREEN", "truncated": false }
            }),
        ),
        OutboundFrameMeta {
            peer_target_device_id: Some("dev-a".into()),
            peer_pane_id: Some("pane-1".into()),
            sensitive_peer_content: true,
            ..Default::default()
        },
        None,
        Some(tx_p1_read),
    )
    .unwrap();
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "grant_sync",
                "grant_id": "g1",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "action": { "action": "resolved", "status": "expired" }
            }),
        ),
        OutboundFrameMeta {
            peer_target_device_id: Some("dev-a".into()),
            peer_pane_id: Some("pane-1".into()),
            sensitive_peer_content: true,
            ..Default::default()
        },
        None,
        Some(tx_p1_grant),
    )
    .unwrap();
    // dev-a pane-2 与 dev-b pane-1 均不得被误清。
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-2",
                "agent_id": "codex",
                "generation": "1:2",
                "event_kind": "waiting",
                "access_mode": "control"
            }),
        ),
        OutboundFrameMeta::default(),
        None,
        Some(tx_p2_wait),
    )
    .unwrap();
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-b",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "waiting",
                "access_mode": "control"
            }),
        ),
        OutboundFrameMeta::default(),
        None,
        Some(tx_dev_b),
    )
    .unwrap();

    // 1) 按 (dev-a, Some("pane-1")) 清理：仅清 P0 ReadReply + P1 Waiting + P2 Busy。
    let purged_pane1 = q.purge_peer_queued("dev-a", Some("pane-1"));
    assert_eq!(purged_pane1, 3);
    assert!(matches!(rx_p1_wait.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p1_busy.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p1_read.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p1_exited.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_p1_grant.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_p2_wait.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_dev_b.try_recv(), Err(TryRecvError::Empty)));

    // 2) 按设备全量清理 ("dev-a", None)：清 pane-2，保留 Exited / GrantSync / dev-b。
    let purged_dev_a = q.purge_peer_queued("dev-a", None);
    assert_eq!(purged_dev_a, 1);
    assert!(matches!(rx_p2_wait.try_recv(), Ok(Err(_))));
    assert!(matches!(rx_p1_exited.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_p1_grant.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_dev_b.try_recv(), Err(TryRecvError::Empty)));

    // 3) 追加 Bye（即便误传 sensitive_peer_content=true）后再次设备全量清理，Bye 与 GrantSync 仍幸存。
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "bye",
                "reason": "disabled"
            }),
        ),
        OutboundFrameMeta {
            peer_target_device_id: Some("dev-a".into()),
            peer_pane_id: None,
            sensitive_peer_content: true,
            ..Default::default()
        },
        None,
        Some(tx_bye),
    )
    .unwrap();
    // Bye 入队本身会因果驱逐同设备 Exited；再次 purge 不得误杀 Bye / GrantSync / dev-b。
    assert!(matches!(rx_p1_exited.try_recv(), Ok(Err(_))));
    assert_eq!(q.purge_peer_queued("dev-a", None), 0);
    assert!(matches!(rx_bye.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_p1_grant.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_dev_b.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn write_frame_with_ack_checked_rechecks_guard_after_poll_ready_before_start_send() {
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::task::Waker;

    struct PollReadyGatedSink {
        ready: Arc<AtomicBool>,
        entered_poll_ready: Arc<tokio::sync::Notify>,
        waker: Arc<std::sync::Mutex<Option<Waker>>>,
        start_send_calls: Arc<AtomicUsize>,
    }

    impl futures_util::Sink<WsMessage> for PollReadyGatedSink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.ready.load(AtomicOrdering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                self.entered_poll_ready.notify_one();
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, _item: WsMessage) -> Result<(), Self::Error> {
            self.start_send_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    let ready = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(tokio::sync::Notify::new());
    let waker = Arc::new(std::sync::Mutex::new(None::<Waker>));
    let start_send_calls = Arc::new(AtomicUsize::new(0));

    let allow = Arc::new(AtomicBool::new(true));
    let guard_calls = Arc::new(AtomicUsize::new(0));
    let allow_c = allow.clone();
    let guard_calls_c = guard_calls.clone();
    let guard: PreSendGuard = Arc::new(move || {
        guard_calls_c.fetch_add(1, AtomicOrdering::SeqCst);
        allow_c.load(AtomicOrdering::Acquire)
    });

    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    let frame = QueuedFrame {
        text: "{\"type\":\"app\",\"payload\":\"secret\"}".into(),
        ack: Some(ack_tx),
        guard: Some(guard),
    };

    let mut sink = PollReadyGatedSink {
        ready: ready.clone(),
        entered_poll_ready: entered.clone(),
        waker: waker.clone(),
        start_send_calls: start_send_calls.clone(),
    };

    let writer_task = tokio::spawn(async move {
        write_frame_with_ack_checked(&mut sink, frame, Duration::from_secs(2)).await
    });

    // 等待进入 poll_ready 挂起状态（Step 1 已通过，guard_calls == 1）。
    entered.notified().await;
    assert_eq!(guard_calls.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(start_send_calls.load(AtomicOrdering::SeqCst), 0);

    // 在 poll_ready 等待期间撤权（翻转 guard = false），随后唤醒 poll_ready。
    allow.store(false, AtomicOrdering::Release);
    ready.store(true, AtomicOrdering::Release);
    if let Some(w) = waker.lock().unwrap().take() {
        w.wake();
    }

    let wrote = writer_task
        .await
        .expect("writer task panic")
        .expect("poll_ready 后守卫拒绝不应把健康连接判错");
    assert!(!wrote);
    assert_eq!(
        guard_calls.load(AtomicOrdering::SeqCst),
        2,
        "必须在 poll_ready 前与 poll_ready 完成后各检查一次 guard"
    );
    assert_eq!(
        start_send_calls.load(AtomicOrdering::SeqCst),
        0,
        "poll_ready 期间撤权绝不可调用 start_send"
    );
    assert_eq!(
        ack_rx.try_recv().unwrap(),
        Err("pre_send_guard_rejected".into())
    );
}

#[tokio::test]
async fn force_non_droppable_routes_status_update_to_p1_and_peer_droppable_reports_buffer_full() {
    // 1) 队列塞满不可丢帧：peer v2 可丢遥测（Busy/Idle/StatusUpdate）以及带 ack 的可丢帧
    //    入队必须显式返回 Err(BufferFull) 并递增 dropped_total、收口 ack Err；
    //    而无 ack 的 SPA text_delta 仍保持静默 Ok(())。
    let q = OutboundQueue::new(2);
    q.push(ack_frame("a1")).unwrap();
    q.push(ack_frame("a2")).unwrap();

    let (tx_peer, mut rx_peer) = tokio::sync::oneshot::channel();
    let busy_peer = peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "agent_event",
            "pane_id": "pane-1",
            "agent_id": "codex",
            "generation": "1:1",
            "event_kind": "busy",
            "access_mode": "control"
        }),
    );
    assert_eq!(
        q.push_checked_with_ack(
            busy_peer.clone(),
            OutboundFrameMeta::default(),
            None,
            Some(tx_peer)
        ),
        Err(RemoteError::BufferFull)
    );
    assert!(matches!(rx_peer.try_recv(), Ok(Err(_))));
    assert_eq!(q.dropped_total(), 1);

    // 即使不带 ack，peer v2 可丢遥测满队列也必须显式返回 BufferFull。
    assert_eq!(
        q.push_checked_with_ack(busy_peer, OutboundFrameMeta::default(), None, None),
        Err(RemoteError::BufferFull)
    );
    assert_eq!(q.dropped_total(), 2);

    // 带 ack 的 SPA 可丢增量满队列同样显式返回 BufferFull 并收口 ack Err。
    let (tx_spa_acked, mut rx_spa_acked) = tokio::sync::oneshot::channel();
    assert_eq!(
        q.push_checked_with_ack(
            delta_frame("acked-drop"),
            OutboundFrameMeta::default(),
            None,
            Some(tx_spa_acked)
        ),
        Err(RemoteError::BufferFull)
    );
    assert!(matches!(rx_spa_acked.try_recv(), Ok(Err(_))));
    assert_eq!(q.dropped_total(), 3);

    // 不带 ack 的 SPA delta 仍保持静默 Ok(())。
    q.push(delta_frame("unacked-drop")).unwrap();
    assert_eq!(q.dropped_total(), 4);

    // 2) force_non_droppable=true：将 StatusUpdate 提升至 P1 不可丢通道，
    //    挤掉最旧 P2 遥测、因果驱逐同 pane 旧 P2 遥测，并排在其余 P2 之前出队。
    let q2 = OutboundQueue::new(2);
    q2.push(peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "agent_event",
            "pane_id": "pane-other",
            "agent_id": "codex",
            "generation": "2:1",
            "event_kind": "busy",
            "access_mode": "control"
        }),
    ))
    .unwrap();
    q2.push(peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "agent_event",
            "pane_id": "pane-perm",
            "agent_id": "codex",
            "generation": "1:1",
            "event_kind": "status_update",
            "access_mode": "control"
        }),
    ))
    .unwrap();

    let downgrade = peer_v2_app_frame(
        "dev-a",
        serde_json::json!({
            "type": "agent_event",
            "pane_id": "pane-perm",
            "agent_id": "codex",
            "generation": "1:1",
            "event_kind": "status_update",
            "access_mode": "observe"
        }),
    );
    q2.push_checked_with_ack(
        downgrade,
        OutboundFrameMeta {
            peer_target_device_id: Some("dev-a".into()),
            peer_pane_id: Some("pane-perm".into()),
            sensitive_peer_content: true,
            force_non_droppable: true,
            spa_epoch: None,
        },
        None,
        None,
    )
    .unwrap();

    let first = q2.pop().await.unwrap();
    let first_v: serde_json::Value = serde_json::from_str(&first.text).unwrap();
    assert_eq!(first_v["payload"]["frame"]["pane_id"], "pane-perm");
    assert_eq!(first_v["payload"]["frame"]["event_kind"], "status_update");
    assert_eq!(first_v["payload"]["frame"]["access_mode"], "observe");

    let second = q2.pop().await.unwrap();
    let second_v: serde_json::Value = serde_json::from_str(&second.text).unwrap();
    assert_eq!(second_v["payload"]["frame"]["pane_id"], "pane-other");
    assert!(
        q2.is_empty(),
        "同 pane 旧 P2 Control status_update 必须已被因果驱逐"
    );
}

#[tokio::test]
async fn purge_spa_queued_evicts_old_epoch_spa_frames_without_touching_new_epoch_or_peer_frames() {
    let q = OutboundQueue::new(16);

    let (tx_p0_old, mut rx_p0_old) = tokio::sync::oneshot::channel();
    let (tx_p1_old, mut rx_p1_old) = tokio::sync::oneshot::channel();
    let (tx_p2_old, mut rx_p2_old) = tokio::sync::oneshot::channel();
    let (tx_p2_new, mut rx_p2_new) = tokio::sync::oneshot::channel();
    let (tx_peer, mut rx_peer) = tokio::sync::oneshot::channel();

    // 旧代际 epoch=1 覆盖 P0 / P1 / P2 三层。
    q.push_checked_with_ack(
        ack_frame("spa-old-p0"),
        OutboundFrameMeta {
            spa_epoch: Some(1),
            ..Default::default()
        },
        None,
        Some(tx_p0_old),
    )
    .unwrap();
    q.push_checked_with_ack(
        grant_frame(),
        OutboundFrameMeta {
            spa_epoch: Some(1),
            ..Default::default()
        },
        None,
        Some(tx_p1_old),
    )
    .unwrap();
    q.push_checked_with_ack(
        delta_frame("spa-old-p2"),
        OutboundFrameMeta {
            spa_epoch: Some(1),
            ..Default::default()
        },
        None,
        Some(tx_p2_old),
    )
    .unwrap();

    // 新代际 epoch=2 的 SPA 帧。
    q.push_checked_with_ack(
        delta_frame("spa-new-p2"),
        OutboundFrameMeta {
            spa_epoch: Some(2),
            ..Default::default()
        },
        None,
        Some(tx_p2_new),
    )
    .unwrap();

    // Peer 帧（即便误传 spa_epoch 也绝不标记，永远不受 purge_spa_queued 影响）。
    q.push_checked_with_ack(
        peer_v2_app_frame(
            "dev-a",
            serde_json::json!({
                "type": "agent_event",
                "pane_id": "pane-1",
                "agent_id": "codex",
                "generation": "1:1",
                "event_kind": "waiting",
                "access_mode": "control"
            }),
        ),
        OutboundFrameMeta {
            spa_epoch: Some(1),
            ..Default::default()
        },
        None,
        Some(tx_peer),
    )
    .unwrap();

    let purged = q.purge_spa_queued(Some(1));
    assert_eq!(purged, 3);
    assert_eq!(rx_p0_old.try_recv().unwrap(), Err("spa_revoked".into()));
    assert_eq!(rx_p1_old.try_recv().unwrap(), Err("spa_revoked".into()));
    assert_eq!(rx_p2_old.try_recv().unwrap(), Err("spa_revoked".into()));
    assert!(matches!(rx_p2_new.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(rx_peer.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(q.len(), 2);

    // max_epoch=None 清理剩余全部 SPA 帧（epoch=2），仍保留 Peer 帧。
    let purged_all = q.purge_spa_queued(None);
    assert_eq!(purged_all, 1);
    assert_eq!(rx_p2_new.try_recv().unwrap(), Err("spa_revoked".into()));
    assert!(matches!(rx_peer.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(q.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn outbound_rate_limiter_reserves_control_headroom_and_enforces_signed_debt() {
    use super::super::protocol::MAX_FRAME_RATE_PER_SEC;

    // 1) 独立验证有符号令牌欠账：突发耗尽后发送控制帧，下一条 App 帧等待时间必须立刻加倍而不是丢弃扣费。
    {
        let mut debt_limiter =
            OutboundRateLimiter::new(DEFAULT_RATE_LIMIT_PER_SEC, DEFAULT_RATE_LIMIT_BURST);
        let t0 = tokio::time::Instant::now();
        for _ in 0..DEFAULT_RATE_LIMIT_BURST {
            assert!(debt_limiter.app_wait_duration(t0).is_none());
            debt_limiter.record_app(t0);
        }
        let wait_before = debt_limiter
            .app_wait_duration(t0)
            .expect("突发耗尽后 App 必须等待");
        assert!(
            debt_limiter.control_wait_duration(t0).is_none(),
            "控制帧在余量内必须立即可发"
        );
        debt_limiter.record_control(t0);
        let wait_after = debt_limiter
            .app_wait_duration(t0)
            .expect("控制帧扣减有符号欠账后 App 仍须等待");
        assert!(
            wait_after >= wait_before + wait_before,
            "控制帧欠账必须立刻顺延下一条 App 帧: before={wait_before:?}, after={wait_after:?}"
        );
    }

    // 2) 全场景虚拟时钟驱动：t=0 Hello、200 条 App 突发、t=10ms Renew、t=250ms Pong、t=500ms Renew。
    let mut limiter =
        OutboundRateLimiter::new(DEFAULT_RATE_LIMIT_PER_SEC, DEFAULT_RATE_LIMIT_BURST);
    let start = tokio::time::Instant::now();
    let mut sent_timestamps: Vec<(tokio::time::Instant, &'static str)> = Vec::new();

    // t=0 发送 Hello
    assert!(limiter.control_wait_duration(start).is_none());
    limiter.record_control(start);
    sent_timestamps.push((start, "hello"));

    let mut controls: VecDeque<(Duration, &'static str)> = VecDeque::from([
        (Duration::from_millis(10), "renew-1"),
        (Duration::from_millis(250), "pong"),
        (Duration::from_millis(500), "renew-2"),
    ]);
    let mut remaining_apps = 200usize;
    let mut renew_debt_observed = 0usize;

    while remaining_apps > 0 || !controls.is_empty() {
        let now = tokio::time::Instant::now();
        let next_ctrl_at = controls.front().map(|(offset, _)| start + *offset);
        let next_app_at = if remaining_apps > 0 {
            match limiter.app_wait_duration(now) {
                None => Some(now),
                Some(w) => Some(now + w),
            }
        } else {
            None
        };

        let run_ctrl = match (next_ctrl_at, next_app_at) {
            (Some(c), Some(a)) => c <= a,
            (Some(_), None) => true,
            (None, _) => false,
        };

        if run_ctrl {
            let (offset, label) = controls.pop_front().unwrap();
            let target = start + offset;
            if target > now {
                tokio::time::advance(target - now).await;
            }
            let ctrl_now = tokio::time::Instant::now();
            assert!(
                limiter.control_wait_duration(ctrl_now).is_none(),
                "预留控制帧余量下 {label} 不得被 App 突发阻塞"
            );
            let app_wait_before = limiter.app_wait_duration(ctrl_now);
            limiter.record_control(ctrl_now);
            let app_wait_after = limiter.app_wait_duration(ctrl_now);
            if label.starts_with("renew") {
                if let (Some(b), Some(a)) = (app_wait_before, app_wait_after) {
                    assert!(
                        a > b,
                        "{label} 必须通过有符号令牌欠账延后下一条 App 帧: before={b:?}, after={a:?}"
                    );
                    renew_debt_observed += 1;
                }
            }
            sent_timestamps.push((ctrl_now, label));
        } else {
            let target = next_app_at.unwrap();
            if target > now {
                tokio::time::advance(target - now).await;
            }
            let app_now = tokio::time::Instant::now();
            assert!(
                limiter.app_wait_duration(app_now).is_none(),
                "推进到 app_wait_duration 后应可立即发送"
            );
            limiter.record_app(app_now);
            sent_timestamps.push((app_now, "app"));
            remaining_apps -= 1;
        }
    }

    assert_eq!(sent_timestamps.len(), 204);
    assert!(
        renew_debt_observed >= 2,
        "两次 mid-burst Renew 都必须观测到欠账顺延 App: observed={renew_debt_observed}"
    );
    let total_elapsed = sent_timestamps
        .last()
        .unwrap()
        .0
        .saturating_duration_since(start);
    assert!(
        total_elapsed <= Duration::from_secs(3),
        "200 条 App + 4 控制帧应在 3s 虚拟时钟内发完: elapsed={total_elapsed:?}"
    );

    // 验证任意闭合 1s 滑动窗口 [ts_i, ts_i + 1s] 严格 < MAX_FRAME_RATE_PER_SEC (100)。
    for (i, (ts_i, _)) in sent_timestamps.iter().enumerate() {
        let window_end = *ts_i + Duration::from_secs(1);
        let count = sent_timestamps[i..]
            .iter()
            .take_while(|(ts_j, _)| *ts_j <= window_end)
            .count();
        assert!(
            count < MAX_FRAME_RATE_PER_SEC as usize,
            "闭合 1s 窗口 [ts_{i}, ts_{i}+1s] 帧数超服务端上限: count={count}, max={MAX_FRAME_RATE_PER_SEC}"
        );
    }
}

#[tokio::test]
async fn relay_burst_with_renew_never_starves_renew_or_exceeds_server_window() {
    use super::super::protocol::MAX_FRAME_RATE_PER_SEC;

    let _proxy = ProxyRuntimeTestGuard::new();
    let relay = MockRelay::start().await;
    let (provider, _calls) = counting_provider(&["ticket-burst-1", "ticket-burst-2"]);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (t, handle) = RelayTransport::start(test_config(relay.url(), provider), shutdown_rx);

    wait_hello(&relay).await;
    let mut received_ts: Vec<Instant> = vec![Instant::now()];
    wait_status(&t, is_online).await;

    // 突发入队 120 条不可合并 P0 帧，同时在突发初期立即触发 TicketExpiring(0) 续票。
    const TOTAL_APPS: usize = 120;
    for i in 0..TOTAL_APPS {
        t.send(ack_frame(&format!("burst-{i}")))
            .await
            .expect("入队突发 App 帧不得失败");
        if i == 10 {
            relay.send_ticket_expiring(0);
        }
    }

    let mut received_apps = 0usize;
    let mut renew_seen_at_app_count: Option<usize> = None;
    let mut renew_ticket: Option<String> = None;

    while received_apps < TOTAL_APPS || renew_ticket.is_none() {
        match relay.next_event().await {
            MockEvent::App(1, _frame) => {
                received_ts.push(Instant::now());
                received_apps += 1;
            }
            MockEvent::Renew(1, renew) => {
                received_ts.push(Instant::now());
                renew_seen_at_app_count = Some(received_apps);
                renew_ticket = Some(renew.ticket);
            }
            MockEvent::Disconnected(1) => {
                panic!("突发与续票期间不得断开连接");
            }
            _ => {}
        }
    }

    assert_eq!(received_apps, TOTAL_APPS, "全部 120 条 App 帧必须到达");
    assert_eq!(renew_ticket.as_deref(), Some("ticket-burst-2"));
    assert!(
        renew_seen_at_app_count.unwrap() < TOTAL_APPS,
        "Renew 不得被 120 条 App 突发饿死到末尾: seen_after_apps={renew_seen_at_app_count:?}"
    );

    // 验证全量 {Hello, Renew, App} 帧的任意闭合 1s 滑动窗口严格 < 100。
    for (i, ts_i) in received_ts.iter().enumerate() {
        let window_end = *ts_i + Duration::from_secs(1);
        let count = received_ts[i..]
            .iter()
            .take_while(|ts_j| **ts_j <= window_end)
            .count();
        assert!(
            count < MAX_FRAME_RATE_PER_SEC as usize,
            "MockRelay 观测闭合 1s 窗口 [ts_{i}, ts_{i}+1s] 帧数超上限: count={count}"
        );
    }

    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("supervisor shutdown 超时")
        .expect("supervisor panic");
}
