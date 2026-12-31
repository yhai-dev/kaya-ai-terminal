//! `RemoteTransport` — 远程控制的传输层抽象(设计 §8,Phase 1 任务 1-A)。
//!
//! 方案 B([`super::relay_client::RelayTransport`],WSS 主动外连 yunhou relay)
//! 与 Phase 3 可选的 `LanTransport`(局域网直连)共享同一 trait:应用帧
//! (payload 层)、RemoteEventSink、入站分发、CardGrantResume、会话映射全部
//! transport 无关 —— 两种传输共用一份协议、一份 SPA、一份 kaya 核心。

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{broadcast, watch};

use super::protocol::{AppFrame, PresenceFrame};

/// 发送前实时守卫闭包：writer loop 真正写上 WebSocket sink 前调用，返回 `false` 即静默取消发送。
pub type PreSendGuard = Arc<dyn Fn() -> bool + Send + Sync>;

/// 可选出站调度/撤权清理元数据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutboundFrameMeta {
    pub peer_target_device_id: Option<String>,
    pub peer_pane_id: Option<String>,
    pub sensitive_peer_content: bool,
    pub force_non_droppable: bool,
    pub spa_epoch: Option<u64>,
}

/// 出站「**已写上 wire**」回执(2026-10-20)。
///
/// resolve 于帧真正写上网络(Ok)或写失败 / 传输关闭(Err)。
/// 用途:让「审计 = 帧已发出」这类断言有事实依据 —— 此前 peer 收尾审计
/// 在**入队**后就落盘,`phase:"final"` 证明不了帧真的出去了(实机排查
/// 跨机对话回执丢失时,这条假信号把排查方向带偏了)。
pub type TransportWriteAck = tokio::sync::oneshot::Receiver<Result<(), String>>;

/// 传输层状态(设计 §8 的 status 流;Phase 1 任务 1-D 的 `remote_status`
/// 命令以此为主数据源,另拼 liveness 时间戳与 last_error)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportStatus {
    /// 正在建立连接(含重连退避后的下一次尝试)。
    Connecting,
    /// hello_ok 已收到,连接在线。
    Online,
    /// 传输级断开,将按指数退避自动重连。
    Offline { reason: String },
    /// auth 类断开(closed reason=auth|entitlement)的**终态**:不再自动
    /// 重连,等外部重新 enable / 登录或付费恢复后重新拉起(设计 §4.2,
    /// 与 watchChannelAuthRecovery 同款自愈语义)。
    AuthFailed { reason: String },
}

/// `send` 的失败形态。缓冲压力对可丢帧不可见(丢最旧腾位),只有「入队
/// 帧不可丢且缓冲里已无任何可丢帧」的极端情况才报 `BufferFull`。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RemoteError {
    /// 出站缓冲已满且队列里没有任何可丢帧可腾位。存在这条错误是为了让
    /// 「不丢授权帧」成为硬保证(显式失败)而不是默默扩容或丢帧。
    #[error("remote 出站缓冲已满且无可丢弃帧")]
    BufferFull,
    /// 单帧超协议上限(规格 §8 MAX_FRAME_BYTES = 256 KiB):超限帧**绝不
    /// 入队** —— 它一旦出站,relay 会以 closed reason=protocol 关连,重连
    /// 后出站缓冲又冲刷同一帧,形成「关连 → 重连 → 再关连」livelock
    /// (2026-09-15 review I1)。发送方据此留痕丢弃。
    #[error("remote 出站帧超协议上限({actual} > {max} 字节),未入队")]
    FrameTooLarge {
        /// 实际序列化长度(字节)。
        actual: usize,
        /// 协议上限(MAX_FRAME_BYTES)。
        max: usize,
    },
    /// 传输已关闭(shutdown 或 AuthFailed 终态),之后的 send 一律立即失败。
    #[error("remote 传输已关闭: {0}")]
    Closed(String),
}

/// 远程传输层(relay / LAN)统一抽象。实现必须 Send + Sync ——
/// RemoteEventSink(同步投递纪律)与入站分发会跨 task 共享同一份句柄。
#[async_trait]
pub trait RemoteTransport: Send + Sync {
    /// 投递一个下行帧(kaya → SPA)。**同步语义**:只进出站缓冲,不等网络;
    /// 断线期间帧在缓冲里堆积,重连后按序冲刷(设计 §4.2:权威重建靠 SPA
    /// 主动 snapshot_req,缓冲冲刷只是 best-effort)。缓冲满时按分级丢弃
    /// (text_delta 类可丢最旧,授权 / ack / error 不丢,判定见
    /// [`super::protocol::app_frame_is_droppable`]);单帧超
    /// [`super::protocol::MAX_FRAME_BYTES`] 时拒绝入队
    /// ([`RemoteError::FrameTooLarge`],理由见该变体注释)。
    async fn send(&self, frame: AppFrame) -> Result<(), RemoteError>;

    /// 投递帧并回执「**已写上 wire**」(2026-10-20)。
    ///
    /// 默认实现:`send` 成功即 resolve Ok —— 但 [`RemoteTransport::send`]
    /// 的契约是「只进出站缓冲,不等网络」,所以默认实现给的是**弱回执**:
    /// 只证明传输层**接受**了这一帧,不能证明写完。relay 传输层覆写为
    /// 真回执(WS 写完成后 resolve);「审计 = 帧已上网」这个断言只在真
    /// 回执实现上成立,弱回执实现上只到「传输层已接受」这一层。
    ///
    /// 错误(而非静默 Ok):传输层拒收(已关闭 / 帧超限 / 缓冲满)时**不**
    /// 返回回执 —— 调用方据此判定「这一帧没发出去」。
    async fn send_acked(&self, frame: AppFrame) -> Result<TransportWriteAck, RemoteError> {
        self.send(frame).await?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(()));
        Ok(rx)
    }

    /// 同步非阻塞尝试入队并返回真实 wire 回执（`RelayTransport` 覆写为 `Some(...)`，
    /// 供需要严格保序的非异步推送路径使用，避免额外 `tokio::spawn` 打乱帧序）。
    fn try_send_acked(&self, _frame: AppFrame) -> Option<Result<TransportWriteAck, RemoteError>> {
        None
    }

    /// 带可选路由元数据与发送前实时守卫的同步非阻塞入队（`RelayTransport` 覆写）。
    ///
    /// 默认实现在入队前同步校验 `guard` 并委托 `try_send_acked`，确保外部 mock 无需改动即可编译。
    fn try_send_checked_acked(
        &self,
        frame: AppFrame,
        _meta: OutboundFrameMeta,
        guard: Option<PreSendGuard>,
    ) -> Option<Result<TransportWriteAck, RemoteError>> {
        if let Some(ref g) = guard {
            if !g() {
                return Some(Err(RemoteError::Closed("pre_send_guard_rejected".into())));
            }
        }
        self.try_send_acked(frame)
    }

    /// 带可选路由元数据与发送前实时守卫的异步入队（`RelayTransport` 覆写）。
    ///
    /// 默认实现在入队前同步校验 `guard` 并委托 `send`，确保外部 mock 无需改动即可编译。
    async fn send_checked(
        &self,
        frame: AppFrame,
        _meta: OutboundFrameMeta,
        guard: Option<PreSendGuard>,
    ) -> Result<(), RemoteError> {
        if let Some(ref g) = guard {
            if !g() {
                return Err(RemoteError::Closed("pre_send_guard_rejected".into()));
            }
        }
        self.send(frame).await
    }

    /// 立即移除出站队列中尚未写出的发往 `target_device_id`（可选限定 `pane_id`）的敏感对端内容帧；
    /// 绝不清理 `Bye` / `Exited` / `GrantSync` 等控制帧。默认空操作以兼容外部 mock。
    fn purge_peer_queued(&self, _target_device_id: &str, _pane_id: Option<&str>) {}

    /// 登出/切号时立即移除出站队列中全部尚未写出的非 `Bye` 对端业务帧；默认空操作以兼容外部 mock。
    fn purge_peer_queued_all(&self) {}

    /// 立即移除出站队列中尚未写出的指定代际（`Some(m)` 表示 `epoch <= m`，`None` 表示全部 SPA 帧）的
    /// SPA 下行帧；绝不清理无 `spa_epoch` 标记的 peer 帧。默认空操作以兼容外部 mock。
    fn purge_spa_queued(&self, _max_epoch: Option<u64>) {}

    /// 订阅上行帧流(SPA → kaya 的 app 帧,relay 已补 `from_client_id`)。
    /// broadcast 语义:慢订阅者掉队丢帧(Lagged);命令帧有服务端
    /// 100 帧/s 限流兜底,正常交互远低于容量。
    fn subscribe(&self) -> broadcast::Receiver<AppFrame>;

    /// 订阅 presence 帧流(2026-10-15,跨机协同 Task 6):relay 自产的
    /// device 上下线通知(含 LWT 离线与入会快照,服务端改动见
    /// `docs/superpowers/specs/2026-10-15-relay-peer-routing-server-delta.md`
    /// 改动 3)。peer 发现链路的唯一数据源(hello 定向发送的触发点)。
    /// broadcast 语义同上;实现侧无订阅者时静默丢弃。
    fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame>;

    /// 订阅传输状态流(watch:只保留最新值,新订阅者立即拿到当前状态)。
    fn status(&self) -> watch::Receiver<TransportStatus>;
}
