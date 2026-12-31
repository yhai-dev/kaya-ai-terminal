//! RemoteEventSink —— agent loop 的 LlmEvent 流到远程下行帧的同步桥
//! (Phase 1 任务 1-B;设计 §4.3,帧定义 protocol.rs::DownPayload::Event)。
//!
//! 职责切分(纪律与 channels/events_sink.rs 完全同款):
//! - `RemoteEventSink`(实现 `LlmEventSink`):**同步**入口。emit 里只做
//!   组帧(DownPayload::Event → AppFrame 信封)+ `UnboundedSender::send`,
//!   绝不 await、绝不阻塞 agent loop。
//! - [`spawn_frame_forwarder`] 返回的出口 task:唯一碰 transport 的地方。
//!   `RemoteTransport::send` 本身是「只进出站缓冲」的同步语义(async 签名
//!   是 trait 统一使然,RelayTransport 的实现无任何 await 点),forwarder
//!   逐帧转发即是全部异步工作 —— 没有 IM 式的节流 / 渲染 / 兜底计时器。
//!
//! 与 IM sink 的本质差异:**事件原样透传**。SPA 是富客户端,直接消费与
//! 桌面 llmEventListener 同款的原始 LlmEvent(设计 §2 数据流、§3.3
//! event 帧),本 sink 不做任何有损渲染(不节流、不映射、不丢字段)。
//!
//! 代次(generation):构造时钉死(经 [`remote_event_sink`] 由
//! [`GenerationRegistry`] 现场晋级分配,或 `new` 显式指定),本 turn 全部
//! 帧带同一代次;signal-prev / 重连后旧 sink 的残余事件仍带旧代次,SPA
//! 据此丢弃(设计 §3.3 代次防护,照 IM outbound 先例)。
//!
//! 分级丢弃:本 sink 不做丢弃判定 —— 帧进 transport 出站缓冲后由
//! RelayTransport 按 `protocol::app_frame_is_droppable` 执行(text_delta /
//! reasoning_delta 可丢最旧,授权类与 chat_finished 等一律不丢;两级判定
//! 的一致性有 protocol.rs 的测试锁死)。本模块的测试在 sink 产出帧上复核
//! 授权类事件帧确实落入不可丢通道。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::protocol::{AppFrame, DownPayload, EventPayload, PROTOCOL_VERSION};
use super::registry::GenerationRegistry;
use super::transport::{OutboundFrameMeta, PreSendGuard, RemoteError, RemoteTransport};
use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;

/// SPA 代次撤销票据：支持同步检查与异步等待，确保旧代次停用后 sink 与 forwarder 立即停止出站。
#[derive(Clone)]
pub struct SinkRevocationTicket {
    revoked: watch::Receiver<bool>,
    live_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    spa_epoch: Option<u64>,
}

impl SinkRevocationTicket {
    pub fn new(
        revoked: watch::Receiver<bool>,
        live_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        Self {
            revoked,
            live_check,
            spa_epoch: None,
        }
    }

    pub fn with_spa_epoch(mut self, epoch: u64) -> Self {
        self.spa_epoch = Some(epoch);
        self
    }

    pub fn spa_epoch(&self) -> Option<u64> {
        self.spa_epoch
    }

    pub fn to_pre_send_guard(&self) -> PreSendGuard {
        let ticket = self.clone();
        Arc::new(move || !ticket.is_revoked())
    }

    pub fn is_revoked(&self) -> bool {
        *self.revoked.borrow() || self.live_check.as_ref().is_some_and(|f| !f())
    }

    pub async fn wait_revoked(&mut self) {
        if *self.revoked.borrow() {
            return;
        }
        while self.revoked.changed().await.is_ok() {
            if *self.revoked.borrow() {
                return;
            }
        }
    }
}

enum EventOutlet {
    Channel(UnboundedSender<AppFrame>),
    Callback(Arc<dyn Fn(AppFrame) + Send + Sync>),
}

/// agent loop → 远程下行帧的同步入口。见模块头注释的职责切分。
///
/// 每 turn 一个实例(conversation_id + generation 钉死),经 FanoutSink
/// 与桌面 / IM sink 并列组合(1-D 接线);turn 结束随 FanoutSink 一起
/// drop,tx 关闭后 forwarder 自行收敛。
pub struct RemoteEventSink {
    conversation_id: String,
    generation: u64,
    outlet: EventOutlet,
    ticket: Option<SinkRevocationTicket>,
    /// tx.send 失败的一次性留痕标记(同 ChannelEventSink 的 2026-09-05
    /// review 教训:出口已死后整轮零送达零留痕不可接受,但 IM/远程推送
    /// 不应反过来打断 agent loop —— 不上抛、不 panic)。
    send_failure_logged: AtomicBool,
}

impl RemoteEventSink {
    /// 低层构造:显式指定代次与帧出口。代次通常来自
    /// [`GenerationRegistry::begin_turn`];测试用它绕过 registry 直插
    /// channel 观察产出帧。1-D 接线请用 [`remote_event_sink`]。
    pub fn new(
        conversation_id: impl Into<String>,
        generation: u64,
        tx: UnboundedSender<AppFrame>,
    ) -> Arc<Self> {
        Arc::new(Self {
            conversation_id: conversation_id.into(),
            generation,
            outlet: EventOutlet::Channel(tx),
            ticket: None,
            send_failure_logged: AtomicBool::new(false),
        })
    }

    /// 带代次撤销票据的同步入口构造：票据撤销后 [`LlmEventSink::emit`] 立即丢弃后续事件。
    pub fn new_revocable(
        conversation_id: impl Into<String>,
        generation: u64,
        tx: UnboundedSender<AppFrame>,
        ticket: SinkRevocationTicket,
    ) -> Arc<Self> {
        Arc::new(Self {
            conversation_id: conversation_id.into(),
            generation,
            outlet: EventOutlet::Channel(tx),
            ticket: Some(ticket),
            send_failure_logged: AtomicBool::new(false),
        })
    }

    /// 带共享有界队列回调出口与可选撤销票据的构造（#9）：
    /// 桌面 `build_turn_sink` 直接复用共享有界 SPA 下行队列，避免每回合派生无界通道与独立 forwarder。
    pub fn new_with_callback(
        conversation_id: impl Into<String>,
        generation: u64,
        emit_frame: Arc<dyn Fn(AppFrame) + Send + Sync>,
        ticket: Option<SinkRevocationTicket>,
    ) -> Arc<Self> {
        Arc::new(Self {
            conversation_id: conversation_id.into(),
            generation,
            outlet: EventOutlet::Callback(emit_frame),
            ticket,
            send_failure_logged: AtomicBool::new(false),
        })
    }

    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    /// 本 sink 钉死的 turn 代次(全部下行帧携带)。
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl LlmEventSink for RemoteEventSink {
    fn emit(&self, event: LlmEvent) {
        if self.ticket.as_ref().is_some_and(|t| t.is_revoked()) {
            return;
        }
        // 同步入口只做两件事:组帧、往出口塞帧。事件原样内嵌,
        // 不做任何变体分支(对比 ChannelEventSink 的逐变体有损映射)。
        let payload = DownPayload::Event(EventPayload {
            conversation_id: self.conversation_id.clone(),
            generation: self.generation,
            event,
        });
        let value = match serde_json::to_value(&payload) {
            Ok(v) => v,
            Err(e) => {
                // 结构性不可达(LlmEvent 全字段可序列化;内嵌 Value 的
                // args 序列化不可能失败)。防御:一次性留痕后丢帧,
                // 绝不在 agent loop 同步路径 panic。
                if !self.send_failure_logged.swap(true, Ordering::Relaxed) {
                    eprintln!("[remote] sink 帧序列化失败: {e}");
                }
                return;
            }
        };
        // device → relay 的 app 帧不带路由字段(规格 §6.1:relay 广播给
        // 房间内全部 client);from_* 由 relay 回补,kaya 侧恒 None。
        let frame = AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload: value,
        };
        match &self.outlet {
            EventOutlet::Channel(tx) => {
                if tx.send(frame).is_err()
                    && !self.send_failure_logged.swap(true, Ordering::Relaxed)
                {
                    note_sink_channel_closed();
                }
            }
            EventOutlet::Callback(cb) => {
                if self.ticket.as_ref().is_some_and(|t| t.is_revoked()) {
                    return;
                }
                cb(frame);
            }
        }
    }
}

/// 1-D 组装函数:transport + conversation + 代次表 → 可直接进
/// `FanoutSink` 的远程 sink(`Arc<RemoteEventSink>` 向上转型为
/// `Arc<dyn LlmEventSink>`)。
///
/// generation 由 `registry.begin_turn(conversation_id)` 现场晋级分配 —
/// 每个远程 turn 调一次本函数即完成「新 turn 新代次」;同 conv 旧 turn
/// 的 sink(若仍在 FanoutSink 残余引用中)继续带旧代次,SPA 据此丢弃。
///
/// 返回的 `JoinHandle` 是帧出口 forwarder:sink 全部 drop(tx 关闭)或
/// transport 进入 Closed 终态时自行收敛;1-D 可忽略它,也可在生命周期
/// 断言中等它(测试即如此用)。
pub fn remote_event_sink(
    transport: Arc<dyn RemoteTransport>,
    conversation_id: impl Into<String>,
    registry: &GenerationRegistry,
) -> (Arc<RemoteEventSink>, JoinHandle<()>) {
    let conversation_id = conversation_id.into();
    let generation = registry.begin_turn(&conversation_id);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = RemoteEventSink::new(conversation_id, generation, tx);
    let forwarder = spawn_frame_forwarder(transport, rx);
    (sink, forwarder)
}

/// 带 SPA 代次撤销票据的组装函数：票据撤销后同步入口零入队、出口 task 立即收敛。
pub fn remote_event_sink_revocable(
    transport: Arc<dyn RemoteTransport>,
    conversation_id: impl Into<String>,
    registry: &GenerationRegistry,
    ticket: SinkRevocationTicket,
) -> (Arc<RemoteEventSink>, JoinHandle<()>) {
    let conversation_id = conversation_id.into();
    let generation = registry.begin_turn(&conversation_id);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = RemoteEventSink::new_revocable(conversation_id, generation, tx, ticket.clone());
    let forwarder = spawn_frame_forwarder_revocable(transport, rx, Some(ticket));
    (sink, forwarder)
}

/// 帧出口:unbounded channel → `transport.send`(出站缓冲)。见模块头注释。
///
/// 失败路径定义(transport.rs::RemoteError 的两类):
/// - `BufferFull`:不可丢帧在「缓冲满且无可丢帧腾位」时的显式失败
///   (「不丢授权帧」硬保证的代价)。一次性留痕后继续 —— 断线恢复 /
///   缓冲排空后后续帧照常尝试,本帧的丢失由 SPA 快照 reconcile 兜底
///   (设计 §4.2:缓冲冲刷只是 best-effort)。
/// - `FrameTooLarge`:单帧超协议上限被拒绝入队(2026-09-15 review I1
///   的 livelock 防护)。一次性留痕后丢帧继续 —— 该帧永远发不出去,
///   重试无意义;SPA 由快照 reconcile 兜底。
/// - `Closed`:传输终态(AuthFailed / shutdown),继续送只会全部失败。
///   记一条后退出;此后 sink 侧 tx.send 失败由 sink 的一次性留痕接管。
pub fn spawn_frame_forwarder(
    transport: Arc<dyn RemoteTransport>,
    rx: UnboundedReceiver<AppFrame>,
) -> JoinHandle<()> {
    spawn_frame_forwarder_revocable(transport, rx, None)
}

/// 带可选代次撤销票据的帧出口：撤销后优先退出，绝不向已关闭 SPA 代次继续转发残留排队帧。
pub fn spawn_frame_forwarder_revocable(
    transport: Arc<dyn RemoteTransport>,
    mut rx: UnboundedReceiver<AppFrame>,
    mut ticket: Option<SinkRevocationTicket>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer_full_logged = false;
        let mut frame_too_large_logged = false;
        loop {
            let frame = match ticket {
                Some(ref mut t) => {
                    if t.is_revoked() {
                        return;
                    }
                    let item = tokio::select! {
                        biased;
                        _ = t.wait_revoked() => return,
                        item = rx.recv() => item,
                    };
                    let Some(frame) = item else {
                        return;
                    };
                    if t.is_revoked() {
                        return;
                    }
                    frame
                }
                None => match rx.recv().await {
                    Some(frame) => frame,
                    None => return,
                },
            };
            let send_res = match ticket.as_ref() {
                Some(t) => {
                    let meta = OutboundFrameMeta {
                        spa_epoch: t.spa_epoch(),
                        ..Default::default()
                    };
                    transport
                        .send_checked(frame, meta, Some(t.to_pre_send_guard()))
                        .await
                }
                None => transport.send(frame).await,
            };
            match send_res {
                Ok(()) => {}
                Err(RemoteError::BufferFull) => {
                    if !buffer_full_logged {
                        buffer_full_logged = true;
                        note_remote_log(
                            "warn",
                            serde_json::json!({
                                "event": "sink_forward_buffer_full",
                                "error": "出站缓冲满且无可丢帧,不可丢帧入队失败(连接恢复后由快照 reconcile 兜底)",
                            }),
                        )
                        .await;
                    }
                }
                Err(RemoteError::FrameTooLarge { actual, max }) => {
                    if !frame_too_large_logged {
                        frame_too_large_logged = true;
                        note_remote_log(
                            "warn",
                            serde_json::json!({
                                "event": "sink_forward_frame_too_large",
                                "error": format!("单帧超协议上限({actual} > {max} 字节),已丢弃(快照 reconcile 兜底)"),
                            }),
                        )
                        .await;
                    }
                }
                Err(RemoteError::Closed(reason)) => {
                    let suppressed = reason == "pre_send_guard_rejected"
                        || ticket.as_ref().is_some_and(|t| t.is_revoked());
                    if !suppressed {
                        note_remote_log(
                            "warn",
                            serde_json::json!({
                                "event": "sink_forward_transport_closed",
                                "error": reason,
                            }),
                        )
                        .await;
                    }
                    return;
                }
            }
        }
    })
}

/// tx.send 失败的一次性 app_log(emit 是同步路径,落盘 spawn 出去
/// fire-and-forget;无 runtime 上下文时跳过 —— 日志绝不能影响主链路)。
/// 与 channels/events_sink.rs 的同名 helper 同款,tag 用 "remote"。
fn note_sink_channel_closed() {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async {
            note_remote_log(
                "warn",
                serde_json::json!({
                    "event": "sink_channel_closed",
                    "error": "帧出口已退出,后续 LLM 事件出站被丢弃",
                }),
            )
            .await;
        });
    }
}

/// app_log 留痕的统一入口(tag "remote",与 relay_client 的连接错误
/// 落盘同 tag;失败只吞掉 —— 观测路径不能反过来打主链路)。
async fn note_remote_log(level: &str, payload: serde_json::Value) {
    let _ = crate::app_log::io::append_line("remote", level, payload).await;
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::{broadcast, watch};

    use super::super::protocol::{app_frame_is_droppable, PresenceFrame};
    use super::super::transport::TransportStatus;
    use super::*;
    use crate::history::io::HOME_ENV_LOCK;

    // ─── 测试工具 ─────────────────────────────────────────────────────────

    /// 记录型 mock transport:正常路径记录全部 send 帧;`fail_with` 设置后
    /// 一律返回该错误(模拟 BufferFull / Closed 失败路径)。
    #[derive(Default)]
    struct MockTransport {
        frames: StdMutex<Vec<AppFrame>>,
        fail_with: StdMutex<Option<RemoteError>>,
    }

    impl MockTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn failing(err: RemoteError) -> Arc<Self> {
            Arc::new(Self {
                frames: StdMutex::new(Vec::new()),
                fail_with: StdMutex::new(Some(err)),
            })
        }

        fn snapshot(&self) -> Vec<AppFrame> {
            self.frames.lock().unwrap().clone()
        }

        fn len(&self) -> usize {
            self.frames.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl RemoteTransport for MockTransport {
        async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
            if let Some(err) = self.fail_with.lock().unwrap().clone() {
                return Err(err);
            }
            self.frames.lock().unwrap().push(frame);
            Ok(())
        }

        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            // 上行流与本组测试无关:给一个立即可用的空接收端。
            broadcast::channel(1).1
        }

        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            // presence 与本组测试无关:空接收端占位(同 subscribe)。
            broadcast::channel(1).1
        }

        fn status(&self) -> watch::Receiver<TransportStatus> {
            watch::channel(TransportStatus::Online).1
        }
    }

    /// 轮询等待条件成立(5s 宽裕超时;时序三反模式:不做绝对墙钟上界
    /// 断言,真挂死才超时 panic)。
    async fn wait_until(mut pred: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !pred() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("条件等待超时(5s)");
    }

    /// await 一个 JoinHandle(5s 宽裕超时)。
    async fn join_within_5s(handle: JoinHandle<()>, what: &str) {
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap_or_else(|_| panic!("{what} 未在 5s 内收敛"))
            .expect("task panic");
    }

    // app_log 断言需要把 HOME 切到 tempdir(append_line 写 ~/.kaya/logs);
    // 与 channels/events_sink.rs::tests 的 HomeGuard 同款(本地拷贝先例),
    // 锁用跨模块共享的 HOME_ENV_LOCK 串行化 process-global set_var。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir()
                .join(format!("kaya-remote-sink-test-{}", uuid::Uuid::new_v4()));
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

    impl Drop for HomeGuard {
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

    // ─── 事件 → 帧的字段正确性 ────────────────────────────────────────────

    fn text_delta(conv: &str, delta: &str) -> LlmEvent {
        LlmEvent::TextDelta {
            conversation_id: conv.into(),
            message_id: "m1".into(),
            delta: delta.into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 42,
        }
    }

    /// TextDelta → event 帧:信封 v、无路由字段(device → relay)、payload
    /// kind / conversation_id / generation 与内嵌事件逐字段原样。
    #[test]
    fn text_delta_maps_to_event_frame_with_fields() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = RemoteEventSink::new("conv-1", 3, tx);
        sink.emit(text_delta("conv-1", "你好"));
        let frame = rx.try_recv().expect("emit 后 channel 里应有一帧");
        assert_eq!(frame.v, PROTOCOL_VERSION);
        // device → relay 不带任何路由字段(规格 §6.1)
        assert!(frame.target_device_id.is_none());
        assert!(frame.from_device_id.is_none());
        assert!(frame.from_client_id.is_none());
        let p = &frame.payload;
        assert_eq!(p["kind"], "event");
        assert_eq!(p["conversation_id"], "conv-1");
        assert_eq!(p["generation"], 3);
        assert_eq!(p["event"]["kind"], "text_delta");
        assert_eq!(p["event"]["message_id"], "m1");
        assert_eq!(p["event"]["delta"], "你好");
        assert_eq!(p["event"]["ts"], 42);
    }

    /// 全部 LlmEvent 变体:事件原样透传(不做 IM 式有损渲染)——帧上的
    /// event 子树必须与事件本体的序列化逐字节一致;外层 conversation_id /
    /// generation 由 sink 钉上。
    #[test]
    fn all_event_variants_pass_through_verbatim() {
        let conv = "conv-x";
        let events = vec![
            LlmEvent::UserMessageCommitted {
                conversation_id: conv.into(),
                message_id: "m0".into(),
                content: "帮我看下 tab".into(),
                display_content: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 1,
            },
            text_delta(conv, "片段"),
            LlmEvent::ReasoningDelta {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                delta: "思考".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 2,
            },
            LlmEvent::ToolCallStarted {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                tool_call_id: "tc1".into(),
                name: "run_shell".into(),
                args: serde_json::json!({"command": "ls -la", "timeout_ms": 30000}),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 3,
            },
            LlmEvent::ToolCallCompleted {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                tool_call_id: "tc1".into(),
                result: None,
                error: Some(crate::llm::events::ToolErrorInfo {
                    code: "run_shell_error".into(),
                    message: "exit 1".into(),
                    is_permanent: false,
                }),
                stage: "exec".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 4,
            },
            LlmEvent::AssistantFinished {
                conversation_id: conv.into(),
                message_id: "m1".into(),
                finish_reason: "stop".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 5,
            },
            LlmEvent::ChatFinished {
                conversation_id: conv.into(),
                finish_reason: "aborted".into(),
                error: Some("boom".into()),
                warnings: Some(vec!["w1".into()]),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 6,
            },
            LlmEvent::TuiControlGrantRequested {
                conversation_id: conv.into(),
                tab_id: "tab9".into(),
                agent_id: "kimi-code".into(),
                pid: 4242,
                ts: 7,
                grant_id: None,
                device_id: None,
                device_name: None,
                generation: None,
                preview: None,
            },
            LlmEvent::AgentConfigEditRequested {
                conversation_id: conv.into(),
                agent_id: "claude-code".into(),
                path: "/home/u/.claude/settings.json".into(),
                keys: vec!["env".into(), "model".into()],
                ts: 8,
            },
            LlmEvent::ScheduleChangeRequested {
                change_id: "chg-1".into(),
                conversation_id: conv.into(),
                action: "add".into(),
                schedule_id: None,
                enabled: None,
                prompt: Some("每小时跑一次测试".into()),
                schedule_kind: Some("interval".into()),
                interval_minutes: Some(60),
                daily_time: None,
                max_runs: Some(3),
            },
        ];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = RemoteEventSink::new(conv, 9, tx);
        for event in &events {
            sink.emit(event.clone());
        }
        for event in &events {
            let frame = rx.try_recv().expect("每个事件都应有一帧");
            assert_eq!(frame.payload["kind"], "event");
            assert_eq!(frame.payload["conversation_id"], conv);
            assert_eq!(frame.payload["generation"], 9);
            assert_eq!(
                frame.payload["event"],
                serde_json::to_value(event).unwrap(),
                "事件必须原样透传(零渲染、零丢字段): {event:?}"
            );
        }
        assert!(rx.try_recv().is_err(), "一事件一帧,不得多发");
    }

    /// 分级丢弃通道:授权类事件(tui_control / agent_config_edit /
    /// schedule_change)与 chat_finished 等关键事件的帧必须落不可丢通道
    /// (is_droppable == false);只有 text_delta / reasoning_delta 可丢。
    /// 判定是 relay_client 出站缓冲实际消费的信封层探测
    /// (app_frame_is_droppable)——sink 产出帧直接过它,路径即真实路径。
    #[test]
    fn grant_and_terminal_event_frames_are_not_droppable() {
        let conv = "conv-1";
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = RemoteEventSink::new(conv, 1, tx);
        let events = vec![
            (
                LlmEvent::TuiControlGrantRequested {
                    conversation_id: conv.into(),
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
                false,
            ),
            (
                LlmEvent::AgentConfigEditRequested {
                    conversation_id: conv.into(),
                    agent_id: "claude-code".into(),
                    path: "/p".into(),
                    keys: vec!["model".into()],
                    ts: 0,
                },
                false,
            ),
            (
                LlmEvent::ScheduleChangeRequested {
                    change_id: "c".into(),
                    conversation_id: conv.into(),
                    action: "remove".into(),
                    schedule_id: Some("s1".into()),
                    enabled: None,
                    prompt: None,
                    schedule_kind: None,
                    interval_minutes: None,
                    daily_time: None,
                    max_runs: None,
                },
                false,
            ),
            (
                LlmEvent::ChatFinished {
                    conversation_id: conv.into(),
                    finish_reason: "stop".into(),
                    error: None,
                    warnings: None,
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 0,
                },
                false,
            ),
            (
                LlmEvent::ToolCallStarted {
                    conversation_id: conv.into(),
                    message_id: "m".into(),
                    tool_call_id: "t".into(),
                    name: "run_shell".into(),
                    args: serde_json::json!({}),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 0,
                },
                false,
            ),
            (text_delta(conv, "x"), true),
            (
                LlmEvent::ReasoningDelta {
                    conversation_id: conv.into(),
                    message_id: "m".into(),
                    delta: "x".into(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 0,
                },
                true,
            ),
        ];
        for (event, _) in &events {
            sink.emit(event.clone());
        }
        for (event, expect_droppable) in events {
            let frame = rx.try_recv().unwrap();
            assert_eq!(
                app_frame_is_droppable(&frame),
                expect_droppable,
                "可丢通道判定不符合预期: {event:?}"
            );
        }
    }

    // ─── 同步性纪律 ───────────────────────────────────────────────────────

    /// emit 是纯同步入口:出口无人消费(unbounded channel 只进不出)时连发
    /// 大量事件也立即返回。本测试若在同步 #[test] 里跑完即证明不阻塞 —
    /// 真阻塞会以测试超时形态暴露,不做绝对墙钟断言(时序三反模式 §1)。
    #[test]
    fn emit_never_blocks_when_outlet_not_drained() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = RemoteEventSink::new("conv-1", 1, tx);
        for i in 0..2000 {
            sink.emit(text_delta("conv-1", &i.to_string()));
        }
    }

    /// 出口已关闭(rx 已 drop)时 emit 不 panic、不阻塞,发送失败被吞
    /// (一次性留痕;无 runtime 上下文时留痕跳过,日志不能影响主链路)。
    #[test]
    fn emit_after_outlet_closed_is_silent_no_panic() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AppFrame>();
        drop(rx);
        let sink = RemoteEventSink::new("conv-1", 1, tx);
        sink.emit(text_delta("conv-1", "x"));
        sink.emit(text_delta("conv-1", "y"));
    }

    // ─── forwarder(帧出口)行为 ──────────────────────────────────────────

    /// 组装函数端到端:emit 的帧经 forwarder 送达 transport;代次由
    /// registry 现场晋级;sink drop 后 forwarder 自行收敛。
    #[tokio::test]
    async fn assembled_sink_delivers_frames_to_transport() {
        let transport = MockTransport::new();
        let registry = GenerationRegistry::new();
        let (sink, forwarder) = remote_event_sink(transport.clone(), "conv-1", &registry);
        assert_eq!(sink.generation(), 1);

        sink.emit(text_delta("conv-1", "你好"));
        let t = transport.clone();
        wait_until(move || t.len() == 1).await;

        let frames = transport.snapshot();
        assert_eq!(frames[0].payload["kind"], "event");
        assert_eq!(frames[0].payload["conversation_id"], "conv-1");
        assert_eq!(frames[0].payload["generation"], 1);
        assert_eq!(frames[0].payload["event"]["delta"], "你好");

        drop(sink);
        join_within_5s(forwarder, "sink drop 后 forwarder").await;
    }

    /// 同 conv 两 turn:registry 晋级后新 sink 带新代次;旧 sink 的残余
    /// 事件仍带旧代次(帧上代次正确即可,SPA 据此丢弃)。
    #[tokio::test]
    async fn stale_sink_keeps_old_generation_after_advance() {
        let transport = MockTransport::new();
        let registry = GenerationRegistry::new();
        let (sink_turn1, fwd1) = remote_event_sink(transport.clone(), "conv-1", &registry);
        let (sink_turn2, fwd2) = remote_event_sink(transport.clone(), "conv-1", &registry);
        assert_eq!(sink_turn1.generation(), 1);
        assert_eq!(sink_turn2.generation(), 2, "第二 turn 代次必须晋级");
        assert_eq!(registry.current("conv-1"), Some(2));

        // signal-prev 重叠场景:旧 sink 仍有残余事件要发。
        sink_turn1.emit(text_delta("conv-1", "旧 turn 残余"));
        sink_turn2.emit(text_delta("conv-1", "新 turn 正文"));
        let t = transport.clone();
        wait_until(move || t.len() == 2).await;

        let frames = transport.snapshot();
        assert_eq!(frames[0].payload["generation"], 1, "旧 sink 残余帧带旧代次");
        assert_eq!(frames[0].payload["event"]["delta"], "旧 turn 残余");
        assert_eq!(frames[1].payload["generation"], 2);
        assert_eq!(frames[1].payload["event"]["delta"], "新 turn 正文");

        drop(sink_turn1);
        drop(sink_turn2);
        join_within_5s(fwd1, "turn1 forwarder").await;
        join_within_5s(fwd2, "turn2 forwarder").await;
    }

    /// BufferFull(不可丢帧遇缓冲满):显式失败但 forwarder 不死 ——
    /// 一次性留痕后继续,后续帧照常送达(transport 恢复后)。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn forwarder_survives_buffer_full_and_keeps_delivering() {
        let _lock = HOME_ENV_LOCK.lock();
        let home = HomeGuard::new();
        let transport = MockTransport::failing(RemoteError::BufferFull);
        let registry = GenerationRegistry::new();
        let (sink, forwarder) = remote_event_sink(transport.clone(), "conv-1", &registry);
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "conv-1".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        // 等失败路径落定(app_log 留痕出现 = forwarder 已处理完第一帧)。
        wait_until(move || {
            let dir = crate::app_log::io::app_log_dir();
            std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                        .any(|c| c.contains("sink_forward_buffer_full"))
                })
                .unwrap_or(false)
        })
        .await;
        assert!(home.app_log_content().contains("sink_forward_buffer_full"));

        // transport 恢复:后续帧照常送达,forwarder 未退出。
        *transport.fail_with.lock().unwrap() = None;
        sink.emit(text_delta("conv-1", "恢复后的帧"));
        let t = transport.clone();
        wait_until(move || t.len() == 1).await;
        assert_eq!(
            transport.snapshot()[0].payload["event"]["delta"],
            "恢复后的帧"
        );

        drop(sink);
        join_within_5s(forwarder, "BufferFull 后 forwarder").await;
    }

    /// Closed 终态:forwarder 记一条留痕后退出;sink 后续 emit 不 panic
    /// (发送失败由 sink 侧一次性留痕接管)。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:同上。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn forwarder_exits_on_closed_transport_and_sink_degrades() {
        let _lock = HOME_ENV_LOCK.lock();
        let home = HomeGuard::new();
        let transport = MockTransport::failing(RemoteError::Closed("auth 终态".into()));
        let registry = GenerationRegistry::new();
        let (sink, forwarder) = remote_event_sink(transport, "conv-1", &registry);
        sink.emit(text_delta("conv-1", "x"));

        join_within_5s(forwarder, "Closed 后 forwarder").await;
        assert!(
            home.app_log_content()
                .contains("sink_forward_transport_closed"),
            "Closed 必须留痕"
        );

        // forwarder 已退出:sink 再 emit 不 panic、不阻塞。
        sink.emit(text_delta("conv-1", "y"));
        drop(sink);
    }

    #[tokio::test]
    async fn revocable_sink_delivers_when_active_and_stops_immediately_on_revocation() {
        use std::sync::atomic::AtomicU64;

        let transport = MockTransport::new();
        let registry = GenerationRegistry::new();
        let epoch = Arc::new(AtomicU64::new(1));
        let epoch_check = epoch.clone();
        let (revoke_tx, revoke_rx) = watch::channel(false);
        let ticket = SinkRevocationTicket::new(
            revoke_rx,
            Some(Arc::new(move || epoch_check.load(Ordering::Acquire) == 1)),
        );
        let (sink, forwarder) =
            remote_event_sink_revocable(transport.clone(), "conv-1", &registry, ticket.clone());

        // 正向基线：未撤销前正常送达。
        sink.emit(text_delta("conv-1", "active-frame"));
        let t = transport.clone();
        wait_until(move || t.len() == 1).await;
        assert_eq!(
            transport.snapshot()[0].payload["event"]["delta"],
            "active-frame"
        );

        // 撤销票据（transport 保持开启、sink 句柄也未 drop）：forwarder 必须立即退出，
        // 后续 emit 也不得写入 channel 或送达 transport。
        epoch.store(2, Ordering::Release);
        revoke_tx.send(true).unwrap();
        join_within_5s(forwarder, "撤销票据后 forwarder").await;
        assert!(ticket.is_revoked());

        sink.emit(text_delta("conv-1", "after-revoke"));
        assert_eq!(transport.len(), 1);

        // 直接用 new_revocable 验证 emit 本身根本不会往 channel 写入帧。
        let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let raw_sink = RemoteEventSink::new_revocable("conv-1", 2, raw_tx, ticket);
        raw_sink.emit(text_delta("conv-1", "must-not-enqueue"));
        assert!(raw_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn revocable_forwarder_drops_queued_frames_behind_paused_send_on_revocation() {
        struct BarrierTransport {
            frames: StdMutex<Vec<AppFrame>>,
            first_entered: Arc<tokio::sync::Notify>,
            allow_first: Arc<tokio::sync::Notify>,
            first_paused: AtomicBool,
        }

        #[async_trait]
        impl RemoteTransport for BarrierTransport {
            async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
                if !self.first_paused.swap(true, Ordering::SeqCst) {
                    self.first_entered.notify_one();
                    self.allow_first.notified().await;
                }
                self.frames.lock().unwrap().push(frame);
                Ok(())
            }

            fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
                broadcast::channel(1).1
            }

            fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
                broadcast::channel(1).1
            }

            fn status(&self) -> watch::Receiver<TransportStatus> {
                watch::channel(TransportStatus::Online).1
            }
        }

        let first_entered = Arc::new(tokio::sync::Notify::new());
        let allow_first = Arc::new(tokio::sync::Notify::new());
        let transport = Arc::new(BarrierTransport {
            frames: StdMutex::new(Vec::new()),
            first_entered: first_entered.clone(),
            allow_first: allow_first.clone(),
            first_paused: AtomicBool::new(false),
        });

        let (revoke_tx, revoke_rx) = watch::channel(false);
        let ticket = SinkRevocationTicket::new(revoke_rx, None);
        let registry = GenerationRegistry::new();
        let (sink, forwarder) =
            remote_event_sink_revocable(transport.clone(), "conv-q", &registry, ticket);

        // 第一帧进入 transport.send 并阻塞在屏障；随后入队的 f2 / f3 留在 rx 队列中。
        sink.emit(text_delta("conv-q", "f1"));
        first_entered.notified().await;
        sink.emit(text_delta("conv-q", "f2"));
        sink.emit(text_delta("conv-q", "f3"));

        // 撤销后放行第一帧：forwarder 必须丢弃排队的 f2 / f3 并退出。
        revoke_tx.send(true).unwrap();
        allow_first.notify_one();
        join_within_5s(forwarder, "撤销后带排队帧的 forwarder").await;

        let frames = transport.frames.lock().unwrap().clone();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload["event"]["delta"], "f1");
    }

    #[tokio::test]
    async fn revocable_forwarder_checks_live_check_before_transport_send_even_before_watch_fires() {
        use std::sync::atomic::AtomicU64;

        let transport = MockTransport::new();
        let epoch = Arc::new(AtomicU64::new(1));
        let epoch_check = epoch.clone();
        let (_revoke_tx, revoke_rx) = watch::channel(false);
        let ticket = SinkRevocationTicket::new(
            revoke_rx,
            Some(Arc::new(move || epoch_check.load(Ordering::Acquire) == 1)),
        );

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let raw_sink = RemoteEventSink::new_revocable("conv-lc", 1, tx, ticket.clone());
        raw_sink.emit(text_delta("conv-lc", "queued-before-epoch-bump"));
        // 仅变更 epoch（尚未经 watch 发送 true）：forwarder 启动后必须拦截排队帧并退出。
        epoch.store(2, Ordering::Release);
        let forwarder = spawn_frame_forwarder_revocable(transport.clone(), rx, Some(ticket));
        join_within_5s(forwarder, "live_check 失效后的 forwarder").await;
        assert_eq!(transport.len(), 0);
    }

    #[tokio::test]
    async fn reopening_new_generation_does_not_revive_old_sink_ticket() {
        use std::sync::atomic::AtomicU64;

        let transport = MockTransport::new();
        let registry = GenerationRegistry::new();
        let epoch = Arc::new(AtomicU64::new(1));

        let (tx1, rx1) = watch::channel(false);
        let ep1 = epoch.clone();
        let ticket1 = SinkRevocationTicket::new(
            rx1,
            Some(Arc::new(move || ep1.load(Ordering::Acquire) == 1)),
        );
        let (sink1, fwd1) =
            remote_event_sink_revocable(transport.clone(), "conv-reopen", &registry, ticket1);

        // 关停代次 1。
        epoch.store(2, Ordering::Release);
        tx1.send(true).unwrap();
        join_within_5s(fwd1, "gen1 forwarder").await;

        // 重开代次 2（新 watch channel + epoch == 2）：不得复活代次 1。
        let (_tx2, rx2) = watch::channel(false);
        let ep2 = epoch.clone();
        let ticket2 = SinkRevocationTicket::new(
            rx2,
            Some(Arc::new(move || ep2.load(Ordering::Acquire) == 2)),
        );
        let (sink2, fwd2) =
            remote_event_sink_revocable(transport.clone(), "conv-reopen", &registry, ticket2);

        sink1.emit(text_delta("conv-reopen", "stale-from-gen1"));
        sink2.emit(text_delta("conv-reopen", "fresh-from-gen2"));

        let t = transport.clone();
        wait_until(move || t.len() == 1).await;
        let frames = transport.snapshot();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload["generation"], 2);
        assert_eq!(frames[0].payload["event"]["delta"], "fresh-from-gen2");

        drop(sink1);
        drop(sink2);
        join_within_5s(fwd2, "gen2 forwarder").await;
    }

    #[tokio::test]
    async fn revocable_forwarder_tags_spa_epoch_and_attaches_pre_send_guard_for_purge() {
        use std::sync::atomic::AtomicU64;

        struct RecordingCheckedTransport {
            entries: StdMutex<Vec<(AppFrame, OutboundFrameMeta, Option<PreSendGuard>)>>,
        }

        #[async_trait]
        impl RemoteTransport for RecordingCheckedTransport {
            async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
                self.entries
                    .lock()
                    .unwrap()
                    .push((frame, OutboundFrameMeta::default(), None));
                Ok(())
            }

            async fn send_checked(
                &self,
                frame: AppFrame,
                meta: OutboundFrameMeta,
                guard: Option<PreSendGuard>,
            ) -> Result<(), RemoteError> {
                if let Some(ref g) = guard {
                    if !g() {
                        return Err(RemoteError::Closed("pre_send_guard_rejected".into()));
                    }
                }
                self.entries.lock().unwrap().push((frame, meta, guard));
                Ok(())
            }

            fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
                broadcast::channel(1).1
            }

            fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
                broadcast::channel(1).1
            }

            fn status(&self) -> watch::Receiver<TransportStatus> {
                watch::channel(TransportStatus::Online).1
            }
        }

        let transport = Arc::new(RecordingCheckedTransport {
            entries: StdMutex::new(Vec::new()),
        });
        let registry = GenerationRegistry::new();
        let epoch = Arc::new(AtomicU64::new(7));
        let ep_check = epoch.clone();
        let (revoke_tx, revoke_rx) = watch::channel(false);
        let ticket = SinkRevocationTicket::new(
            revoke_rx,
            Some(Arc::new(move || ep_check.load(Ordering::Acquire) == 7)),
        )
        .with_spa_epoch(7);
        assert_eq!(ticket.spa_epoch(), Some(7));

        let (sink, forwarder) =
            remote_event_sink_revocable(transport.clone(), "conv-ep", &registry, ticket);
        sink.emit(text_delta("conv-ep", "hello-epoch-7"));
        let t = transport.clone();
        wait_until(move || t.entries.lock().unwrap().len() == 1).await;

        let (_, meta, guard) = {
            let lock = transport.entries.lock().unwrap();
            let (f, m, g) = &lock[0];
            (f.clone(), m.clone(), g.clone())
        };
        assert_eq!(meta.spa_epoch, Some(7));
        let guard = guard.expect("forwarder 必须附带 PreSendGuard");
        assert!(guard(), "撤销前 guard 必须为 true");

        // 撤销后，已入队帧持有的 guard 必须立即翻转为 false。
        epoch.store(8, Ordering::Release);
        revoke_tx.send(true).unwrap();
        assert!(!guard(), "撤销后已入队帧的 PreSendGuard 必须立即拒绝");

        drop(sink);
        join_within_5s(forwarder, "epoch forwarder").await;
    }
}
