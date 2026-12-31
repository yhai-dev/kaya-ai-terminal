//! 远程控制(云中继)的 Tauri 接线(Phase 1 任务 1-D,2026-09-15)。
//!
//! 依据 `docs/superpowers/specs/2026-09-15-remote-access-design.md` §4.6
//! 与 `docs/superpowers/plans/2026-09-15-remote-access-implementation-plan.md`
//! 的 1-D 行:把 kaya-core 的远程模块(1-A RelayTransport / 1-B
//! RemoteEventSink + GenerationRegistry / 1-C RemoteInbound +
//! RemoteAgentSink)装配成可运行的远程访问运行时,并暴露 Tauri 命令。
//!
//! ## 装配图(remote_enable 一次成型)
//!
//! ```text
//! remote_enable(付费门 require_paid_access("remote"):yunhou 服务器
//! 中转类功能需登录 + 有效订阅/试用)
//!   → 设备身份 device_path_for(home)(0o600,ULID,首次生成)
//!   → fail-fast 取票(chat_access_token → POST /relay/ticket → ticket + ws_url)
//!   → RelayTransport::start(hello/续期/重连全生命周期 supervisor)
//!   → 下行通道:unbounded 队列 + 单 forwarder(QueueDownlink)
//!   → watcher fanout 注册 RemoteAgentSink(AgentStatusSinkRegistry 槽位)
//!   → RemoteInbound(端口:watcher glue / 快照投影 / audit 会话)
//!   → 入站 dispatch task(transport.subscribe → dispatch)
//!   → sub_task watchdog × 3(supervisor / dispatch / forwarder)
//!
//! 2026-10-15(跨机协同 Task 6):同一 enable 流程顺带装配 peer 子系统
//! (device↔device,spec 2026-10-15-cross-device-coordination-design.md)
//! —— watcher 扇出第二槽 `peer_agent`(PeerWatcherSink / PeerAgentSink)、节点装配
//! (`peer_tauri::assemble_with_ticket` → `PeerAssembly` / `NodeExecDeps` + `PeerBridge`)、
//! 读循环旁路(`PeerPump`:presence 定向 hello 发现 + v2 帧消费与
//! `peer:frame` 事件桥)全部复用本条 relay 连接;命令壳与装配细节见
//! `peer_tauri.rs` 模块头。
//! ```
//!
//! ## llm_chat 接线(桌面 turn → 远程可见)
//!
//! llm_chat 每个 turn 调 [`RemoteState::build_turn_sink`]:远程在线时经
//! 共享 GenerationRegistry 现场 `begin_turn` 建 RemoteEventSink,与
//! TauriLlmEventSink(及 IM mirror sink)经 FanoutSink 并列 —— 对齐
//! build_mirror_sink 先例。**零成本路径**:远程未启用时 build_turn_sink
//! 仅一次 runtime 锁读返回 None(不建 channel、不 spawn task、代次表
//! 无登记),llm_chat 行为与接线前逐字节一致(测试锁死)。
//!
//! 反方向(远程发起的 turn → 桌面可见):RemoteInbound 的 event_sink 是
//! FanoutSink[TauriLlmEventSink, RemoteTurnMultiplexSink] —— 远程 turn
//! 的原始 LlmEvent 同时喂 WebView 与 SPA(设计 §2「多端同看一个
//! turn」)。
//!
//! ## boot 自动拉起 + 登录态自愈的选型
//!
//! channel 先例是前端驱动(startChannelFromStore + watchChannelAuthRecovery
//! 订阅 useAuth 迁移)。远程在 1-D 没有前端面板(1-E 才交),故选 **Rust
//! 侧等价**:[`spawn_remote_auth_watch`] 用 Rust listener 订阅 auth 的
//! Tauri 事件(auth:logged-in / auth:entitlement-updated / billing:paid —
//! 与前端 watchChannelAuthRecovery 订阅的是同一批状态迁移的信号源),
//! 事件到达(及 5min 兜底节拍)时复查「持久化 enabled && 未在跑(或
//! transport 已 AuthFailed 终态)&& 付费快照通过」→ enable。5min 兜底
//! **不是** entitlement 轮询(运行期付费收敛走 relay ticket 续期,规格
//! §3.1/§7;kaya 侧 AuthFailed 终态即停并写 status.last_error,不做
//! 额外轮询 —— 设计 §6.2),只是「启用意图因离线 boot 未落地」的重试
//! 兜底,未启用 / 已在跑时每拍是纯内存读。
//!
//! ## 生命周期对齐 channel 先例
//!
//! 单实例 enable(隐式 stop 旧实例 + starting 变更段互斥 + pending_stop);
//! disable 永远放行(fail-safe,付费门只拦 enable);disable = shutdown +
//! 定向 abort `remote:` 前缀的 conv(不碰桌面 / IM 的在途
//! turn)+ watcher fanout 摘除;sub_task watchdog 监督各 task
//! panic(same_channel 身份比对,旧实例的收尾竞态不误停新实例)。
//!
//! 已知取舍(如实记录):remote 与 IM 各自持有 sessions.json 的内存实例,
//! 一方 flush 会用自己(可能稍旧的)全量视图覆盖磁盘 —— 并发 put 窗口内
//! 另一方的最新映射可能丢一条,后果是该 chat 下条消息新开一个会话
//! (自愈降级,与 SessionMap「损坏视为可丢弃缓存」的既有口径一致);
//! 映射 put 全部经 ensure_identity_mapping 即建即 flush,窗口极小。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex as FastMutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Listener, Manager, Runtime, State};
use tokio::sync::{broadcast, mpsc, watch, Mutex};

use kaya_core::agents::state_registry::AgentStateRegistry;
use kaya_core::channels::dedup::MsgIdDedup;
use kaya_core::channels::{ChannelKind, ClientFactory, SessionMap, TurnConfig};
use kaya_core::llm::agent_events::LlmEventSink;
use kaya_core::llm::client::LLMClient;
use kaya_core::llm::events::LlmEvent;
use kaya_core::llm::fanout_sink::FanoutSink;
use kaya_core::llm::locale::Locale;
use kaya_core::llm::provider::PreSendCheck;
#[cfg(test)]
use kaya_core::llm::provider::PreSendHook;
use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::llm::state::LLMState;
use kaya_core::llm::tools::task_list::TaskItem;
use kaya_core::pty::history::TerminalHistoryStore;
use kaya_core::pty::status_sink::AgentStatusSink;
use kaya_core::pty::writer_store::TerminalWriterStore;
use kaya_core::remote::agent_sink::{RemoteAgentSink, RemoteDownlink};
use kaya_core::remote::event_sink::{RemoteEventSink, SinkRevocationTicket};
use kaya_core::remote::inbound::{
    AgentCommandValidator, RemoteAbortFlags, RemoteAgentControl, RemoteInbound, RemoteInboundDeps,
    RemoteSessionsSource, RemoteSnapshotData, RemoteSnapshotSource, REMOTE_RESUME_MAX_WAIT,
    REMOTE_RESUME_POLL,
};
use kaya_core::remote::peer_access::load_peer_access;
use kaya_core::remote::peer_agent_access::{
    RemoteAgentBridge, RemoteAgentEntry, RemoteReadOutput, RemoteWriteInput, RemoteWriteOutcome,
    TargetResolution,
};
use kaya_core::remote::peer_protocol::PeerErrorCode;
use kaya_core::remote::peer_registry::PeerInfo;
use kaya_core::remote::peer_sender::PeerSender;
use kaya_core::remote::protocol::{
    AgentEventState, AppFrame, ConversationMeta, DeviceInfo, DownPayload, ErrorPayload,
    EventPayload, NoticePayload, RemoteAgentStatusEntry, RemoteErrorCode, MAX_FRAME_BYTES,
    PROTOCOL_VERSION,
};
use kaya_core::remote::registry::GenerationRegistry;
use kaya_core::remote::relay_client::{
    RelayTransport, RelayTransportConfig, TokenError, TokenProvider,
};
use kaya_core::remote::transport::{
    OutboundFrameMeta, PreSendGuard, RemoteError, RemoteTransport, TransportStatus,
};

use crate::auth_region::users_base;
use crate::auth_tauri::{chat_access_token_for_scope, require_paid_access, AuthState};
use crate::channel_tauri::{sessions_path_for, ChannelState};
use crate::interaction_watch_tauri::{
    agent_status_entries_blocking, run_agent_command_validated_with_fence,
    run_interaction_answer_committed_with_fence, validate_agent_command_text, AgentStatusEntry,
    AgentStatusSinkRegistry, InteractionIdleStore, WriteFence, WRITE_DOMAIN_WAIT,
};
use crate::llm_commands::TauriLlmEventSink;
use crate::peer_tauri::SessionRevocationTicket;
use crate::pty_tauri::PtyState;
use crate::remote_config::{resolve_remote_chat_config, RemoteChatConfig};

pub(crate) const REMOTE_STATUS_EVENT: &str = "remote:status";

// ─── 设备身份(device_path_for(home),0o600 原子写)────────────────────

#[cfg(test)]
pub(crate) use kaya_core::remote::device::save_device;
pub(crate) use kaya_core::remote::device::{
    device_path_for, ensure_device_at, load_device, update_device_at, update_device_if_exists_at,
    DeviceIdentity,
};
#[cfg(test)]
pub(crate) use kaya_core::remote::device::{new_ulid, CROCKFORD};

/// 共享启动依赖:remote 从未启用也可取得稳定身份;已有 `spa_enabled` 原样保留。
/// 供 lib.rs 在构造 coordination 前调用并注入 core,不另建设备 ID。
pub(crate) async fn ensure_device_identity(home: &str) -> Result<DeviceIdentity, String> {
    ensure_device_at(&device_path_for(home)).await
}

/// remote_set_device_name 的入参校验:trim 后非空、≤64 字符、无控制字符。
fn validate_device_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("设备名不能为空".into());
    }
    if name.chars().count() > 64 {
        return Err("设备名过长(≤64 字符)".into());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("设备名不能包含控制字符".into());
    }
    Ok(name.to_string())
}

// ─── relay ticket 拉取(规格 §3.1)──────────────────────────────────────────

/// 取票源(enable 的 fail-fast 预取与 TokenProvider 共用):产出
/// (ticket, ws_url)。测试注入假源;生产 = [`prod_ticket_source`]。
/// 错误是 [`TicketError`](403 entitlement 需传到 TokenProvider 层分类 —
/// 拍平成 String 会让 relay_client 的终态判定无从分辨)。
/// pub(crate)(2026-10-15,Task 6):peer_tauri 集成测试跨模块构造
/// EnableOverrides 需要命名 TicketSource 及其内部类型。
pub(crate) type TicketSourceFut = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(String, String), TicketError>> + Send>,
>;
pub(crate) type TicketSource = Arc<dyn Fn() -> TicketSourceFut + Send + Sync>;

/// /relay/ticket 的错误形态(文案绝不带 token / ticket 本体 —— 与
/// relay 服务端「错误文案固定化」同口径)。
///
/// **契约提醒**:`TicketError::Other` 原样内嵌服务端 message —— 该约定
/// 是 load-bearing 的:relay 服务端承诺错误文案固定化、绝不含凭据 /
/// 用户数据(`docs/superpowers/specs/2026-09-15-yunhou-relay-server-spec.md`
/// 的错误格式节)。relay 若改这条契约,这里的 message 会直接进 UI 的
/// last_error 与 app_log,两侧必须同步评审。
#[derive(Debug)]
pub(crate) enum TicketError {
    /// 401:access_token 失效 —— 由调用方 force refresh 重放一次。
    Unauthorized,
    /// 403:entitlement 不足(relay 侧付费门,设计 §6.2)。
    Entitlement,
    /// 429:签发限流(每 user ≤ 30 次/min)。
    RateLimited,
    /// 其他(网络 / 非 2xx / 响应形状不符)。
    Other(String),
}

impl std::fmt::Display for TicketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => write!(f, "relay ticket: 401(access_token 失效)"),
            Self::Entitlement => write!(f, "relay ticket: 远程访问需要有效订阅(403)"),
            Self::RateLimited => write!(f, "relay ticket: 签发限流(429),稍后重试"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

/// /relay/ticket 的 HTTP client:每次取票按当前代理运行态构造(应用级
/// 代理感知构造器;未启用代理时显式 Direct,运行态不可用 → Err,
/// fail closed)。低频调用,不保留进程级单例。
fn ticket_http() -> Result<reqwest::Client, String> {
    kaya_core::net::proxy_reqwest::build_reqwest12_for(
        kaya_core::net::proxy::ProxyScope::Remote,
        reqwest::Client::builder().timeout(Duration::from_secs(15)),
    )
}

/// POST {users_base}/relay/ticket(规格 §3.1):Bearer access_token 换短期
/// relay ticket + ws_url。响应沿用 yunhou envelope 惯例(code/data/message)。
async fn fetch_relay_ticket(
    http: &reqwest::Client,
    users_base: &str,
    access_token: &str,
) -> Result<(String, String), TicketError> {
    let url = format!("{}/relay/ticket", users_base.trim_end_matches('/'));
    let resp = http
        .post(&url)
        .bearer_auth(access_token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .map_err(|e| TicketError::Other(format!("relay ticket 请求失败: {e}")))?;
    let status = resp.status();
    match status.as_u16() {
        401 => return Err(TicketError::Unauthorized),
        403 => return Err(TicketError::Entitlement),
        429 => return Err(TicketError::RateLimited),
        _ => {}
    }
    if !status.is_success() {
        return Err(TicketError::Other(format!(
            "relay ticket 响应异常: HTTP {status}"
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| TicketError::Other(format!("relay ticket 响应解析失败: {e}")))?;
    let code = body["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let msg = body["message"].as_str().unwrap_or("unknown");
        return Err(TicketError::Other(format!(
            "relay ticket 签发被拒(code={code}): {msg}"
        )));
    }
    let data = &body["data"];
    let ticket = data["ticket"].as_str().filter(|s| !s.is_empty());
    let ws_url = data["ws_url"].as_str().filter(|s| !s.is_empty());
    match (ticket, ws_url) {
        (Some(t), Some(w)) => Ok((t.to_string(), w.to_string())),
        _ => Err(TicketError::Other(
            "relay ticket 响应缺少 data.ticket / data.ws_url".into(),
        )),
    }
}

/// 401 重放(与 yunhou_chat provider 同款语义):先常规取票(force=false,
/// 走 chat_access_token 的 10min 缓存);401 → force refresh 拿新 token
/// 重试一次。`get_token(force)` 是唯一的 token 来源 —— 生产实现 =
/// chat_access_token(auth_tauri.rs:1462,不碰 keychain、不自调
/// /auth/refresh,rotation family revoke 风险由它内建的 op_lock 照管)。
/// get_token 的失败(chat 侧 token 获取)按 transient 处理。
async fn fetch_relay_ticket_with_replay(
    users_base: &str,
    get_token: impl Fn(bool) -> kaya_core::remote::relay_client::TokenFuture,
) -> Result<(String, String), TicketError> {
    let token = get_token(false)
        .await
        .map_err(|e| TicketError::Other(format!("chat access token 获取失败: {e}")))?;
    let make_http = || {
        ticket_http().map_err(|_| {
            TicketError::Other(kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())
        })
    };
    match fetch_relay_ticket(&make_http()?, users_base, &token).await {
        Ok(pair) => Ok(pair),
        Err(TicketError::Unauthorized) => {
            let token = get_token(true)
                .await
                .map_err(|e| TicketError::Other(format!("chat access token 强刷失败: {e}")))?;
            fetch_relay_ticket(&make_http()?, users_base, &token).await
        }
        Err(e) => Err(e),
    }
}

/// 生产取票源:chat_access_token(唯一合法 JWT 入口)→ POST
/// {users_base}/relay/ticket。users_base 走 auth_region 的
/// region × staging 解析(与 /chat 同源,不用任何前端传值)。
fn prod_ticket_source<R: Runtime>(app: &AppHandle<R>) -> TicketSource {
    let app = app.clone();
    Arc::new(move || {
        let app = app.clone();
        Box::pin(async move {
            let (region, staging) = {
                let auth = app.state::<AuthState>();
                (auth.region(), auth.staging.load(Ordering::Relaxed))
            };
            let base = users_base(region, staging).to_string();
            let get_token = move |force: bool| -> kaya_core::remote::relay_client::TokenFuture {
                let app = app.clone();
                Box::pin(async move {
                    let auth = app.state::<AuthState>();
                    chat_access_token_for_scope(
                        &app,
                        &auth,
                        staging,
                        force,
                        kaya_core::net::proxy::ProxyScope::Remote,
                    )
                    .await
                    .map_err(TokenError::Transient)
                })
            };
            fetch_relay_ticket_with_replay(&base, get_token).await
        })
    })
}

/// relay ticket 在 TokenProvider 层的复用窗口(规格 §3.1:TTL 300s,
/// 留 60s 余量)。不缓存则 enable 预取 + transport 首连 + 每次重连都
/// 各打一次签发端点 —— 限流 30/min 远够,但白打浪费且放大失败面。
const TICKET_CACHE_TTL: Duration = Duration::from_secs(240);

/// 由取票源组装 RelayTransport 的 TokenProvider:enable 的 fail-fast
/// 预取票作首条缓存(transport 首连零网络);TTL 内复用,过期现取。
/// TicketError → TokenError 分类:entitlement(403)是终态信号
/// (relay_client 据此转 AuthFailed,不再无限退避打签发限流)。
fn make_token_provider(source: TicketSource, seed_ticket: String) -> TokenProvider {
    let cache: Arc<parking_lot::Mutex<(Instant, String)>> =
        Arc::new(parking_lot::Mutex::new((Instant::now(), seed_ticket)));
    Arc::new(move |force_refresh: bool| {
        let cache = cache.clone();
        let source = source.clone();
        Box::pin(async move {
            if !force_refresh {
                let (at, ticket) = &*cache.lock();
                if at.elapsed() < TICKET_CACHE_TTL {
                    return Ok(ticket.clone());
                }
            }
            let (ticket, _ws_url) = source().await.map_err(|e| match e {
                TicketError::Entitlement => TokenError::Entitlement(e.to_string()),
                other => TokenError::Transient(other.to_string()),
            })?;
            // 以实际签票完成时刻计缓存，避免签票 RTT 吃掉复用窗口。
            *cache.lock() = (Instant::now(), ticket.clone());
            Ok(ticket)
        })
    })
}

fn make_token_provider_gated(
    source: TicketSource,
    seed_ticket: String,
    can_dial: Arc<dyn Fn() -> bool + Send + Sync>,
    transport_shutdown: watch::Sender<bool>,
) -> TokenProvider {
    let base = make_token_provider(source, seed_ticket);
    Arc::new(move |force_refresh: bool| {
        let base = base.clone();
        let can_dial = can_dial.clone();
        let transport_shutdown = transport_shutdown.clone();
        Box::pin(async move {
            if !can_dial() {
                let _ = transport_shutdown.send(true);
                return std::future::pending().await;
            }
            let ticket = base(force_refresh).await?;
            if !can_dial() {
                let _ = transport_shutdown.send(true);
                return std::future::pending().await;
            }
            Ok(ticket)
        })
    })
}

// ─── RemoteState(tauri manage)─────────────────────────────────────────────

/// 远程运行时单实例句柄(channel_tauri RuntimeHandle 的对远程变体)。
/// 独立云中继通道（RelayChannel）：由 `spa_enabled || peers.enabled` 驱动，
/// 不再强依赖 Chat 模型或 SPA。
struct RemoteRuntime {
    /// 运行时安装代次（单调递增，供登出后台 teardown 判定是否已被更新登录取代）。
    epoch: u64,
    /// 独立于 `runtime` 锁的会话级同步撤销票据（C2）。
    session_ticket: Arc<SessionRevocationTicket>,
    /// 业务停止票:send(true) 立即阻断 peer 显示/准入、dispatch 与补回合。
    shutdown: watch::Sender<bool>,
    /// 传输关停独立延后到 bye 真回执/统一短期限,业务停止票不得因此续活。
    transport_shutdown: watch::Sender<bool>,
    /// 与 watchdog 共享的 receiver 句柄:same_channel 身份比对用。
    shutdown_rx: watch::Receiver<bool>,
    /// 具体类型句柄(liveness / last_error 读取)。
    relay: Arc<RelayTransport>,
    transport: Arc<dyn RemoteTransport>,
    status_rx: watch::Receiver<TransportStatus>,
    /// 当前是否挂载 SPA 入口（可随 remote_enable/remote_disable 在线切换而不震荡 peer）。
    spa_enabled: Arc<AtomicBool>,
    /// 当前是否启用跨机协同（与 `spa_enabled` 共同决定 Relay 拨号门控，复用实例时同步更新）。
    peer_enabled: Arc<AtomicBool>,
    /// SPA 启停代次（每次 disable / re-enable 单调递增，阻断跨代在途懒加载）。
    spa_epoch: Arc<AtomicU64>,
    /// 当前 SPA 代次的独立业务停止票（启用初值 false，停用发 true，re-enable 整体替换新通道）。
    spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
    /// 与 DynamicRemoteInbound 共享的懒加载缓存槽（停用/切代时同步清空）。
    spa_cached: Arc<FastMutex<Option<CachedDynamicInbound>>>,
    /// 共享有界 SPA 下行前置队列（#9：所有 SPA 响应/事件/桌面 turn 共用，支持按代次立即清队）。
    spa_downlink_queue: Arc<SpaDownlinkQueue>,
    /// 进程级共享代次表(与 Inner.generations 同一 Arc)。
    generations: Arc<GenerationRegistry>,
    /// 本实例的会话映射句柄:disable 时按 remote: 前缀定向 abort。
    sessions: Arc<Mutex<SessionMap>>,
    /// 与桌面/IM 共享的 abort 表(LLMState 那一份)。
    abort_flags: RemoteAbortFlags,
    /// watcher 事件注册表:disable 时摘除 RemoteAgentSink / PeerWatcherSink。
    sink_registry: Arc<AgentStatusSinkRegistry>,
    /// SPA 下行状态 sink（仅 spa_enabled 为 true 时注册到 sink_registry）。
    agent_sink: Arc<dyn AgentStatusSink>,
    /// peer v2 子系统部件（与具体 Tauri Runtime 无关，兼容 MockRuntime 单测）。
    peer_sink_dyn: Arc<dyn AgentStatusSink>,
    peer_reconcile: Arc<dyn Fn() + Send + Sync>,
    peer_push_status: Arc<dyn Fn(&str) + Send + Sync>,
    peer_sender: Arc<dyn PeerSender>,
    peer_bridge: Arc<crate::peer_tauri::bridge::PeerBridge>,
    peer_node_deps: crate::peer_tauri::node::NodeExecDeps,
    peer_shared: crate::peer_tauri::PeerShared,
    peer_self_device_id: String,
}

/// 严守叶锁的活跃运行时快速撤销句柄（C2 / #8）：
/// 登出 `stop_and_clear_sync`（持 `AuthState.snapshot.write()`）与并发 `remote_disable_inner`
/// 可在不碰 `inner.starting` / `inner.runtime` 的前提下 O(1) 同步吊销旧会话与全部队列。
struct ActiveRuntimeRevoker {
    epoch: u64,
    session_ticket: Arc<SessionRevocationTicket>,
    spa_epoch: Arc<AtomicU64>,
    spa_enabled: Arc<AtomicBool>,
    spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
    spa_cached: Arc<FastMutex<Option<CachedDynamicInbound>>>,
    spa_downlink_queue: Arc<SpaDownlinkQueue>,
    relay: Arc<RelayTransport>,
    transport: Arc<dyn RemoteTransport>,
    peer_sender: Arc<dyn PeerSender>,
    shutdown_tx: watch::Sender<bool>,
    sink_registry: Arc<AgentStatusSinkRegistry>,
    agent_sink: Arc<dyn AgentStatusSink>,
    peer_sink_dyn: Arc<dyn AgentStatusSink>,
    sessions: Arc<Mutex<SessionMap>>,
    abort_flags: RemoteAbortFlags,
}

fn revoker_from_runtime(handle: &RemoteRuntime) -> Arc<ActiveRuntimeRevoker> {
    Arc::new(ActiveRuntimeRevoker {
        epoch: handle.epoch,
        session_ticket: handle.session_ticket.clone(),
        spa_epoch: handle.spa_epoch.clone(),
        spa_enabled: handle.spa_enabled.clone(),
        spa_shutdown: handle.spa_shutdown.clone(),
        spa_cached: handle.spa_cached.clone(),
        spa_downlink_queue: handle.spa_downlink_queue.clone(),
        relay: handle.relay.clone(),
        transport: handle.transport.clone(),
        peer_sender: handle.peer_sender.clone(),
        shutdown_tx: handle.shutdown.clone(),
        sink_registry: handle.sink_registry.clone(),
        agent_sink: handle.agent_sink.clone(),
        peer_sink_dyn: handle.peer_sink_dyn.clone(),
        sessions: handle.sessions.clone(),
        abort_flags: handle.abort_flags.clone(),
    })
}

fn clear_active_revoker_if_epoch(inner: &Inner, epoch: u64) {
    let mut slot = inner.active_revoker.lock();
    if slot.as_ref().is_some_and(|r| r.epoch == epoch) {
        *slot = None;
    }
}

#[derive(Default)]
struct Inner {
    runtime: Mutex<Option<RemoteRuntime>>,
    /// enable / disable / reconcile / logout 变更段互斥。
    starting: Mutex<()>,
    /// 变更代次 + 登出纪元，消除 starting 锁释放前的竞态与登出后僵尸复活。
    reconcile_seq: AtomicU64,
    logged_out_epoch: Arc<AtomicU64>,
    /// 运行时安装与登出清理统一纪元，防止旧登出后台任务误清后续 rapid re-login 的新状态。
    runtime_epoch: AtomicU64,
    /// `stop_and_clear_sync` 后台停机计数与排空通知（确保新登录等待旧 teardown 完成）。
    in_flight_teardowns: AtomicUsize,
    teardown_drained: tokio::sync::Notify,
    /// SPA 停用纪元与持久化失败后的强制吊销开关（防止 reconcile 从陈旧磁盘重开 SPA）。
    spa_disable_epoch: AtomicU64,
    spa_persist_failed_revoked: AtomicBool,
    pending_stop: AtomicBool,
    graceful_shutdown_once: AtomicBool,
    /// 进程级共享 turn 代次表(跨 enable/disable 周期存活)。
    generations: Arc<GenerationRegistry>,
    /// 装配/监督级错误共享槽。
    last_error: Arc<parking_lot::Mutex<Option<String>>>,
    /// peer v2 子系统纯内存态（登出/换号时 `clear_all` 整体清空）。
    peer: crate::peer_tauri::PeerShared,
    /// 当前活跃 `PeerBridge` 快照；随 runtime 装入/卸载同步更新，供长活 IM TurnConfig 实时读取。
    active_bridge: Arc<parking_lot::RwLock<Option<Arc<crate::peer_tauri::bridge::PeerBridge>>>>,
    /// 严守叶锁的当前运行时快速撤销槽（C2 / #8）：只存/取 Arc，绝不嵌套其它锁。
    active_revoker: FastMutex<Option<Arc<ActiveRuntimeRevoker>>>,
    #[cfg(test)]
    auth_watch_ticks: AtomicU64,
    #[cfg(test)]
    auth_watch_tick_notify: tokio::sync::Notify,
    #[cfg(test)]
    test_turn_sink_cb: parking_lot::Mutex<Option<Arc<dyn Fn(AppFrame) + Send + Sync>>>,
}

struct TeardownGuard {
    inner: Arc<Inner>,
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        if self
            .inner
            .in_flight_teardowns
            .fetch_sub(1, Ordering::SeqCst)
            == 1
        {
            self.inner.teardown_drained.notify_waiters();
        }
    }
}

async fn wait_for_in_flight_teardowns(inner: &Inner) {
    loop {
        let notified = inner.teardown_drained.notified();
        tokio::pin!(notified);
        // 先注册 waiter 再读原子计数，防止与 TeardownGuard::drop 的 notify_waiters() 发生 lost-wakeup。
        notified.as_mut().enable();
        if inner.in_flight_teardowns.load(Ordering::SeqCst) == 0 {
            return;
        }
        notified.await;
    }
}

/// 跟踪当前活跃 `PeerBridge` 的动态桥接器：避免长活 IM 会话或切换周期持有陈旧桥接或空锁。
pub(crate) struct DynamicRemoteBridge {
    active: Arc<parking_lot::RwLock<Option<Arc<crate::peer_tauri::bridge::PeerBridge>>>>,
}

#[async_trait]
impl RemoteAgentBridge for DynamicRemoteBridge {
    fn self_device_id(&self) -> Option<String> {
        self.active.read().as_ref().and_then(|b| b.self_device_id())
    }

    fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
        self.active
            .read()
            .as_ref()
            .map(|b| b.list_agents(device_id))
            .unwrap_or_default()
    }

    fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
        self.active
            .read()
            .as_ref()
            .map(|b| b.resolve_remote(pane_id, device_id))
            .unwrap_or(TargetResolution::NotFound)
    }

    async fn read_screen(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        let bridge = self
            .active
            .read()
            .clone()
            .ok_or(PeerErrorCode::StaleInstance)?;
        bridge.read_screen(target, tail_kb, strict_scrub).await
    }

    async fn read_report(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        let bridge = self
            .active
            .read()
            .clone()
            .ok_or(PeerErrorCode::StaleInstance)?;
        bridge.read_report(target, tail_kb, strict_scrub).await
    }

    async fn write_input(
        &self,
        target: &RemoteAgentEntry,
        input: RemoteWriteInput,
    ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
        let bridge = self
            .active
            .read()
            .clone()
            .ok_or(PeerErrorCode::StaleInstance)?;
        bridge.write_input(target, input).await
    }

    async fn answer_menu(
        &self,
        target: &RemoteAgentEntry,
        key: String,
        waiting_token: String,
    ) -> Result<(), PeerErrorCode> {
        let bridge = self
            .active
            .read()
            .clone()
            .ok_or(PeerErrorCode::StaleInstance)?;
        bridge.answer_menu(target, key, waiting_token).await
    }

    async fn send_grant_decision(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
    ) -> Result<(), String> {
        let bridge = self
            .active
            .read()
            .clone()
            .ok_or_else(|| "remote relay not active".to_string())?;
        bridge
            .send_grant_decision(device_id, grant_id, pane_id, agent_id, generation, approved)
            .await
    }

    async fn check_grant_decision_paid_access(&self, approved: bool) -> Result<(), String> {
        let bridge = self
            .active
            .read()
            .clone()
            .ok_or_else(|| "remote relay not active".to_string())?;
        bridge.check_grant_decision_paid_access(approved).await
    }

    fn try_send_grant_decision_sync(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
        extra_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Option<Result<(), String>> {
        let guard = self.active.read();
        let Some(bridge) = guard.as_ref() else {
            return Some(Err("remote relay not active".to_string()));
        };
        bridge.try_send_grant_decision_sync(
            device_id,
            grant_id,
            pane_id,
            agent_id,
            generation,
            approved,
            extra_guard,
        )
    }

    fn lookup_grant_origin(
        &self,
        device_id: &str,
        grant_id: &str,
    ) -> Option<kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot> {
        self.active
            .read()
            .as_ref()
            .and_then(|b| b.lookup_grant_origin(device_id, grant_id))
    }
}

/// Tauri managed state（封装 `RelayChannel` 独立运行时与 `PeerShared`）。
#[derive(Default)]
pub struct RemoteState {
    inner: Arc<Inner>,
}

impl RemoteState {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn set_test_turn_sink_callback(&self, cb: Arc<dyn Fn(AppFrame) + Send + Sync>) {
        *self.inner.test_turn_sink_cb.lock() = Some(cb);
    }

    pub async fn has_live_spa(&self) -> bool {
        #[cfg(test)]
        if self.inner.test_turn_sink_cb.lock().is_some() {
            return true;
        }
        self.inner.runtime.lock().await.as_ref().is_some_and(|h| {
            let live = !*h.shutdown_rx.borrow() && h.session_ticket.is_live();
            live && h.spa_enabled.load(Ordering::Acquire) && !*h.spa_shutdown.lock().borrow()
        })
    }
    /// llm_chat 接入点: 仅当 Relay 运行且当前会话与 SPA 代次均存活时，复用共享有界 `SpaDownlinkQueue` 构建可撤销 `RemoteEventSink`。
    pub async fn build_turn_sink(&self, conversation_id: &str) -> Option<Arc<RemoteEventSink>> {
        #[cfg(test)]
        if let Some(cb) = self.inner.test_turn_sink_cb.lock().clone() {
            let generation = self.inner.generations.begin_turn(conversation_id);
            return Some(RemoteEventSink::new_with_callback(
                conversation_id,
                generation,
                cb,
                None,
            ));
        }
        let rt = self.inner.runtime.lock().await;
        let handle = rt.as_ref()?;
        if !handle.session_ticket.is_live() {
            return None;
        }
        let (captured_epoch, spa_rx) = {
            let shutdown_tx = handle.spa_shutdown.lock();
            if *handle.shutdown_rx.borrow()
                || !handle.session_ticket.is_live()
                || !handle.spa_enabled.load(Ordering::Acquire)
            {
                return None;
            }
            let captured_epoch = handle.spa_epoch.load(Ordering::Acquire);
            let spa_rx = shutdown_tx.subscribe();
            if *spa_rx.borrow() {
                return None;
            }
            (captured_epoch, spa_rx)
        };
        let relay_shutdown = handle.shutdown_rx.clone();
        let spa_enabled = handle.spa_enabled.clone();
        let spa_epoch = handle.spa_epoch.clone();
        let session_ticket = handle.session_ticket.clone();
        let spa_rx_for_guard = spa_rx.clone();
        let live_check: PreSendGuard = Arc::new(move || {
            session_ticket.is_live()
                && !*relay_shutdown.borrow()
                && !*spa_rx_for_guard.borrow()
                && spa_enabled.load(Ordering::Acquire)
                && spa_epoch.load(Ordering::Acquire) == captured_epoch
        });
        let ticket = SinkRevocationTicket::new(spa_rx, Some(live_check.clone()))
            .with_spa_epoch(captured_epoch);
        let generation = handle.generations.begin_turn(conversation_id);
        let queue = handle.spa_downlink_queue.clone();
        let emit_cb: Arc<dyn Fn(AppFrame) + Send + Sync> = Arc::new(move |frame| {
            queue.push(frame, captured_epoch, live_check.clone());
        });
        Some(RemoteEventSink::new_with_callback(
            conversation_id,
            generation,
            emit_cb,
            Some(ticket),
        ))
    }

    pub(crate) fn peer_shared(&self) -> &crate::peer_tauri::PeerShared {
        &self.inner.peer
    }

    pub(crate) async fn peer_bridge(&self) -> Option<Arc<crate::peer_tauri::bridge::PeerBridge>> {
        let rt = self.inner.runtime.lock().await;
        rt.as_ref().map(|h| h.peer_bridge.clone())
    }

    pub(crate) fn dynamic_bridge(&self) -> Arc<dyn RemoteAgentBridge> {
        Arc::new(DynamicRemoteBridge {
            active: self.inner.active_bridge.clone(),
        })
    }

    pub(crate) async fn peer_node_context(
        &self,
    ) -> Option<(Arc<dyn PeerSender>, crate::peer_tauri::node::NodeExecDeps)> {
        let rt = self.inner.runtime.lock().await;
        rt.as_ref()
            .map(|h| (h.peer_sender.clone(), h.peer_node_deps.clone()))
    }

    pub(crate) async fn peer_snapshot(&self) -> Vec<crate::peer_tauri::events::PeerFrameEvent> {
        let self_id = {
            let rt = self.inner.runtime.lock().await;
            rt.as_ref()
                .map(|h| h.peer_self_device_id.clone())
                .unwrap_or_default()
        };
        crate::peer_tauri::events::snapshot_entries(&self.inner.peer, &self_id)
    }

    /// cwd / 项目标签变更后的定向补推（统一经 `PeerWatcherSink` 登记 `exposed` 与投影）。
    pub(crate) async fn peer_push_tab_status(
        &self,
        _registry: &AgentStateRegistry,
        tab_ids: &[String],
    ) {
        if tab_ids.is_empty() {
            return;
        }
        let push_fn = {
            let rt = self.inner.runtime.lock().await;
            let Some(handle) = rt.as_ref() else {
                return;
            };
            handle.peer_push_status.clone()
        };
        for tab_id in tab_ids {
            push_fn(tab_id);
        }
    }

    /// `peer_access_set` / `remote_enable` / `remote_disable` 后的协调入口。
    pub(crate) async fn reconcile_relay_and_access<R: Runtime>(&self, app: &AppHandle<R>) {
        reconcile_relay_with_overrides(app, &self.inner, EnableOverrides::default(), false).await;
    }

    /// 登出 / 切换账号时立即停机并清空全部跨机内存态（先完成显示关闭/撤权/Bye 广播，再清空 `PeerShared`）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn stop_and_clear<R: Runtime>(&self, app: &AppHandle<R>) {
        self.stop_and_clear_with_login_check(app, false).await;
    }

    /// 仅当 `AuthState.snapshot` 仍为 `None` 时执行异步停机清态：供 `"auth:logged-out"` 事件唤醒使用，
    /// 防止延迟到达的旧登出事件撕掉快速重登的新 runtime 与 `PeerShared`。
    pub(crate) async fn stop_and_clear_if_logged_out<R: Runtime>(&self, app: &AppHandle<R>) {
        let logged_out = match app.try_state::<AuthState>() {
            Some(auth) => auth.snapshot.read().await.is_none(),
            None => true,
        };
        if !logged_out {
            return;
        }
        self.stop_and_clear_with_login_check(app, true).await;
    }

    async fn stop_and_clear_with_login_check<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        require_logged_out: bool,
    ) {
        let pre_epochs = (!require_logged_out).then(|| {
            let my_logout = self.inner.logged_out_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let my_teardown = self.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.inner.reconcile_seq.fetch_add(1, Ordering::SeqCst);
            self.inner.pending_stop.store(true, Ordering::SeqCst);
            (my_logout, my_teardown)
        });
        // 锁序恒定：starting -> auth.snapshot（与 reconcile_relay_locked 一致）。
        let _start_guard = self.inner.starting.lock().await;
        let (my_logout_epoch, my_teardown_epoch) = if let Some(epochs) = pre_epochs {
            self.inner.pending_stop.store(false, Ordering::SeqCst);
            epochs
        } else {
            let still_logged_out = match app.try_state::<AuthState>() {
                Some(auth) => auth.snapshot.read().await.is_none(),
                None => true,
            };
            if !still_logged_out {
                return;
            }
            self.inner.pending_stop.store(false, Ordering::SeqCst);
            let my_logout = self.inner.logged_out_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            let my_teardown = self.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.inner.reconcile_seq.fetch_add(1, Ordering::SeqCst);
            (my_logout, my_teardown)
        };
        if self.inner.logged_out_epoch.load(Ordering::SeqCst) != my_logout_epoch
            || self.inner.runtime_epoch.load(Ordering::SeqCst) != my_teardown_epoch
        {
            return;
        }
        stop_inner(&self.inner, app).await;
        close_and_clear_peer_display(app, &self.inner.peer, "");
        if let Some(llm) = app.try_state::<LLMState>() {
            emit_remote_status(app, &self.inner, &llm.home).await;
        }
    }

    /// 供 `AuthState::replace_snapshot` 持有快照写锁期间调用的同步立即撤权与停机清态入口（无异步死锁）。
    pub(crate) fn stop_and_clear_sync<R: Runtime>(&self, app: &AppHandle<R>) {
        // 1. 先递增纪元并挂起 teardown 计数（纯原子操作，锁外零阻塞）。
        let my_logout_epoch = self.inner.logged_out_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let my_teardown_epoch = self.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.reconcile_seq.fetch_add(1, Ordering::SeqCst);
        self.inner
            .in_flight_teardowns
            .fetch_add(1, Ordering::SeqCst);
        let teardown_guard = TeardownGuard {
            inner: self.inner.clone(),
        };

        // 2. 在尝试取 runtime 锁之前即同步摘除动态桥，并通过严格叶锁 active_revoker 吊销会话票据、
        //    SPA 组件、SPA/peer 全部出站前置与传输队列并触发业务 shutdown，杜绝 runtime 锁忙时的泄帧/写入窗口（C2）。
        *self.inner.active_bridge.write() = None;
        let active_revoker = {
            let mut slot = self.inner.active_revoker.lock();
            if slot.as_ref().is_some_and(|r| r.epoch < my_teardown_epoch) {
                slot.take()
            } else {
                None
            }
        };
        let active_revoker_abort_targets = active_revoker
            .as_ref()
            .map(|r| (r.sessions.clone(), r.abort_flags.clone()));
        let mut aborted_turns_sync = true;
        if let Some(revoker) = active_revoker {
            revoker.session_ticket.revoke();
            revoke_spa_components(
                &revoker.spa_epoch,
                &revoker.spa_enabled,
                &revoker.spa_shutdown,
                &revoker.spa_cached,
                Some(&revoker.spa_downlink_queue),
            );
            revoker.spa_downlink_queue.purge_revoked(None);
            revoker.transport.purge_spa_queued(None);
            revoker.relay.purge_peer_queued_all();
            revoker.peer_sender.purge_peer_queued_all();
            let _ = revoker.shutdown_tx.send(true);
            revoker.sink_registry.unregister_sink(&revoker.agent_sink);
            revoker
                .sink_registry
                .unregister_sink(&revoker.peer_sink_dyn);
            aborted_turns_sync =
                try_abort_remote_channel_turns_sync(&revoker.sessions, &revoker.abort_flags);
        }
        let revoker_abort_targets = if aborted_turns_sync {
            None
        } else {
            active_revoker_abort_targets
        };

        let (prepared, cleared_sync) = match self.inner.runtime.try_lock() {
            Ok(mut rt) => {
                if let Some(handle) = rt.take() {
                    clear_active_revoker_if_epoch(&self.inner, handle.epoch);
                    *self.inner.active_bridge.write() = None;
                    drop(rt);
                    let prep = prepare_stop_handle(app, handle);
                    crate::peer_tauri::bridge::fail_all_remaining_origins(app, &self.inner.peer);
                    self.inner.peer.clear_all();
                    (Some(prep), true)
                } else {
                    drop(rt);
                    close_and_clear_peer_display(app, &self.inner.peer, "");
                    (None, true)
                }
            }
            Err(_) => (None, false),
        };
        let inner = self.inner.clone();
        let app_bg = app.clone();
        tauri::async_runtime::spawn(async move {
            let _teardown_guard = teardown_guard;
            let mut cleared_sync = cleared_sync;
            if let Some(prep) = prepared {
                finish_stop_handle(prep).await;
            } else {
                // 在 `_teardown_guard` 保护下并发执行：
                // (a) 若同步中止未拿到 sessions/abort_flags 锁，不等 `inner.runtime` 锁即刻中止在途 SPA 回合；
                // (b) 凡是安装纪元早于本次登出 teardown 纪元的旧 runtime，无论后续是否发生新的
                //     登录/纪元递增，都必须无条件摘除并完成撤权/清态，绝不能把账号 A 的旧 runtime
                //     或 PeerShared 留给账号 B 复用（#11a + C2）。
                // 两者全部完成后才释放 `_teardown_guard`，防止账号 B 在账号 A 的 abort 仍在途时复用同 conv_id。
                let early_abort_fut = async move {
                    if let Some((sessions, abort_flags)) = revoker_abort_targets {
                        abort_remote_channel_turns(&sessions, &abort_flags).await;
                    }
                };
                let runtime_stop_fut = async {
                    let handle = {
                        let mut rt = inner.runtime.lock().await;
                        let is_stale_rt = rt.as_ref().is_some_and(|h| h.epoch < my_teardown_epoch);
                        if is_stale_rt {
                            let taken = rt.take();
                            if let Some(ref h) = taken {
                                clear_active_revoker_if_epoch(&inner, h.epoch);
                            }
                            *inner.active_bridge.write() = None;
                            taken
                        } else {
                            None
                        }
                    };
                    if let Some(handle) = handle {
                        let prep = prepare_stop_handle(&app_bg, handle);
                        crate::peer_tauri::bridge::fail_all_remaining_origins(&app_bg, &inner.peer);
                        inner.peer.clear_all();
                        finish_stop_handle(prep).await;
                        true
                    } else {
                        false
                    }
                };
                let (_, stopped_stale) = tokio::join!(early_abort_fut, runtime_stop_fut);
                if stopped_stale {
                    cleared_sync = true;
                }
            }
            // 仅当未发生更新登录/启动/登出纪元且无新 runtime 挂载时，才执行滞后清态与状态广播。
            let can_clear_tail = {
                let rt = inner.runtime.lock().await;
                rt.is_none()
                    && inner.logged_out_epoch.load(Ordering::SeqCst) == my_logout_epoch
                    && inner.runtime_epoch.load(Ordering::SeqCst) == my_teardown_epoch
            };
            if can_clear_tail {
                if !cleared_sync {
                    close_and_clear_peer_display(&app_bg, &inner.peer, "");
                } else {
                    inner.peer.clear_all();
                }
                if let Some(llm) = app_bg.try_state::<LLMState>() {
                    emit_remote_status(&app_bg, &inner, &llm.home).await;
                }
            }
        });
    }

    /// App 正常退出：发 `PeerFrameV2::Bye(Shutdown)` 并在 250ms 截止窗口内等待写回执。
    pub(crate) async fn shutdown_graceful<R: Runtime>(&self, app: &AppHandle<R>) {
        if self
            .inner
            .graceful_shutdown_once
            .swap(true, Ordering::SeqCst)
        {
            return;
        }
        self.inner.reconcile_seq.fetch_add(1, Ordering::SeqCst);
        self.inner.pending_stop.store(true, Ordering::SeqCst);
        let handle = {
            let mut rt = self.inner.runtime.lock().await;
            let taken = rt.take();
            if let Some(ref h) = taken {
                clear_active_revoker_if_epoch(&self.inner, h.epoch);
            }
            *self.inner.active_bridge.write() = None;
            taken
        };
        if let Some(handle) = handle {
            stop_handle(app, handle).await;
        }
    }

    pub(crate) fn shutdown_graceful_blocking<R: Runtime>(&self, app: &AppHandle<R>) {
        if self.inner.graceful_shutdown_once.load(Ordering::Acquire) {
            return;
        }
        let fut = self.shutdown_graceful(app);
        match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| h.block_on(fut));
            }
            _ => tauri::async_runtime::block_on(fut),
        }
    }

    #[cfg(test)]
    pub(crate) fn auth_watch_tick_count(&self) -> u64 {
        self.inner.auth_watch_ticks.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_auth_watch_ticks(&self, target: u64) {
        loop {
            let notified = self.inner.auth_watch_tick_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.auth_watch_ticks.load(Ordering::SeqCst) >= target {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
type BeforeEnsureInboundReturnHook =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

#[cfg(test)]
type TestKeyStoreFactory =
    Arc<dyn Fn() -> Box<dyn crate::model_library::KeyStore + Send> + Send + Sync>;

#[cfg(test)]
type TestOAuthLookup = Arc<
    dyn Fn(
            crate::auth_region::Region,
            bool,
            &str,
        ) -> Result<Option<kaya_core::oauth::OAuthTokenBundle>, String>
        + Send
        + Sync,
>;

#[derive(Clone, Copy, Debug)]
struct SpaRevocationResult {
    #[allow(dead_code)]
    was_enabled: bool,
    revoked_epoch: u64,
}

fn revoke_spa_components(
    spa_epoch: &AtomicU64,
    spa_enabled: &AtomicBool,
    spa_shutdown: &FastMutex<watch::Sender<bool>>,
    spa_cached: &FastMutex<Option<CachedDynamicInbound>>,
    spa_downlink_queue: Option<&SpaDownlinkQueue>,
) -> SpaRevocationResult {
    let shutdown_tx = spa_shutdown.lock();
    let revoked_epoch = spa_epoch.fetch_add(1, Ordering::SeqCst);
    let was_enabled = spa_enabled.swap(false, Ordering::SeqCst);
    let _ = shutdown_tx.send(true);
    *spa_cached.lock() = None;
    drop(shutdown_tx);
    if let Some(queue) = spa_downlink_queue {
        queue.purge_revoked(Some(revoked_epoch));
    }
    SpaRevocationResult {
        was_enabled,
        revoked_epoch,
    }
}

fn enable_spa_components(
    spa_epoch: &AtomicU64,
    spa_enabled: &AtomicBool,
    spa_shutdown: &FastMutex<watch::Sender<bool>>,
    spa_cached: &FastMutex<Option<CachedDynamicInbound>>,
) {
    let mut shutdown_tx = spa_shutdown.lock();
    *shutdown_tx = watch::channel(false).0;
    spa_epoch.fetch_add(1, Ordering::SeqCst);
    *spa_cached.lock() = None;
    spa_enabled.store(true, Ordering::SeqCst);
}

#[derive(Default)]
pub(crate) struct EnableOverrides {
    pub(crate) ticket_source: Option<TicketSource>,
    pub(crate) clients: Option<ClientFactory>,
    #[cfg(test)]
    pub(crate) peer_sender: Option<Arc<dyn PeerSender>>,
    #[cfg(test)]
    pub(crate) before_ensure_inbound_return_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    pub(crate) before_byok_cache_hit_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    pub(crate) before_first_request_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    pub(crate) byok_pre_send_hook: Option<PreSendHook>,
    #[cfg(test)]
    pub(crate) agent_control: Option<Arc<dyn RemoteAgentControl>>,
    #[cfg(test)]
    pub(crate) spa_dispatch_queue_cap: Option<usize>,
    #[cfg(test)]
    pub(crate) key_store_factory: Option<TestKeyStoreFactory>,
    #[cfg(test)]
    pub(crate) oauth_lookup: Option<TestOAuthLookup>,
    #[cfg(test)]
    pub(crate) before_install_runtime_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    pub(crate) after_install_revoker_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// enable 实现(command 与 boot watch 共用):校验与装配全部完成之前
/// 不动运行中的旧实例(隐式 stop 在装入新实例之前一刻)。
///
/// 付费门在调用方(remote_enable 命令 / remote_auth_tick / peer 命令的
/// ensure_running_for_peer)已过 —— 本函数不重复 gate(与 channel_start
/// 的排序原则一致)。
async fn enable_inner<R: Runtime>(
    app: &AppHandle<R>,
    inner: &Arc<Inner>,
    overrides: EnableOverrides,
) -> Result<(), String> {
    let llm = app.try_state::<LLMState>().ok_or("LLMState 未就绪")?;
    let device_path = device_path_for(&llm.home);
    wait_for_in_flight_teardowns(inner).await;
    let _start_guard = inner.starting.lock().await;
    inner.pending_stop.store(false, Ordering::SeqCst);
    update_device_at(&device_path, |d| d.spa_enabled = true).await?;
    inner
        .spa_persist_failed_revoked
        .store(false, Ordering::SeqCst);
    reconcile_relay_locked(app, inner, &_start_guard, overrides, true, true).await
}

async fn reconcile_relay_with_overrides<R: Runtime>(
    app: &AppHandle<R>,
    inner: &Arc<Inner>,
    overrides: EnableOverrides,
    force_restart: bool,
) {
    if let Err(e) = reconcile_relay_internal(app, inner, overrides, false, force_restart).await {
        *inner.last_error.lock() = Some(e.clone());
        eprintln!("[remote] reconcile failed: {e}");
    }
    if let Some(llm) = app.try_state::<LLMState>() {
        emit_remote_status(app, inner, &llm.home).await;
    }
}

async fn reconcile_relay_internal<R: Runtime>(
    app: &AppHandle<R>,
    inner: &Arc<Inner>,
    overrides: EnableOverrides,
    fail_fast_ticket: bool,
    force_restart: bool,
) -> Result<(), String> {
    wait_for_in_flight_teardowns(inner).await;
    let _start_guard = inner.starting.lock().await;
    reconcile_relay_locked(
        app,
        inner,
        &_start_guard,
        overrides,
        fail_fast_ticket,
        force_restart,
    )
    .await
}

async fn reconcile_relay_locked<R: Runtime>(
    app: &AppHandle<R>,
    inner: &Arc<Inner>,
    _start_guard: &tokio::sync::MutexGuard<'_, ()>,
    overrides: EnableOverrides,
    fail_fast_ticket: bool,
    force_restart: bool,
) -> Result<(), String> {
    let target_seq = inner.reconcile_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let start_logged_out = inner.logged_out_epoch.load(Ordering::SeqCst);
    let start_spa_disable_epoch = inner.spa_disable_epoch.load(Ordering::SeqCst);

    let llm = app.try_state::<LLMState>().ok_or("LLMState 未就绪")?;
    let pty = app.try_state::<PtyState>().ok_or("PtyState 未就绪")?;
    let channel = app
        .try_state::<ChannelState>()
        .ok_or("ChannelState 未就绪")?;
    let auth = app.try_state::<AuthState>().ok_or("AuthState 未就绪")?;
    let registry = app
        .try_state::<Arc<AgentStatusSinkRegistry>>()
        .ok_or("watcher sink 注册表未就绪")?;
    let idle = app
        .try_state::<InteractionIdleStore>()
        .ok_or("InteractionIdleStore 未就绪")?;
    let state_registry = app
        .try_state::<AgentStateRegistry>()
        .ok_or("AgentStateRegistry 未就绪")?;

    let device_path = device_path_for(&llm.home);
    let device = ensure_device_at(&device_path).await?;
    let access_dir = crate::peer_tauri::peer_access_dir_for(&llm.home);
    let access_cfg = tokio::task::spawn_blocking(move || load_peer_access(&access_dir))
        .await
        .map_err(|e| format!("load_peer_access join error: {e}"))?;
    let effective_spa_enabled = device.spa_enabled
        && !inner.spa_persist_failed_revoked.load(Ordering::SeqCst)
        && inner.spa_disable_epoch.load(Ordering::SeqCst) == start_spa_disable_epoch;
    let should_connect = effective_spa_enabled || access_cfg.enabled;

    if !should_connect {
        inner.pending_stop.store(false, Ordering::SeqCst);
        stop_inner(inner, app).await;
        *inner.last_error.lock() = None;
        emit_remote_status(app, inner, &llm.home).await;
        return Ok(());
    }

    // 付费门必须在现有 runtime 复用早退之前校验：订阅失效/降级时立即停机清桥。
    if let Err(e) = require_paid_access(&auth, "remote").await {
        stop_inner(inner, app).await;
        if fail_fast_ticket {
            return Err(e);
        }
        *inner.last_error.lock() = Some(e);
        emit_remote_status(app, inner, &llm.home).await;
        return Ok(());
    }

    *inner.last_error.lock() = None;

    let no_test_overrides = {
        #[cfg(test)]
        {
            overrides.before_ensure_inbound_return_hook.is_none()
                && overrides.before_byok_cache_hit_hook.is_none()
                && overrides.before_first_request_hook.is_none()
                && overrides.byok_pre_send_hook.is_none()
                && overrides.agent_control.is_none()
                && overrides.spa_dispatch_queue_cap.is_none()
                && overrides.key_store_factory.is_none()
                && overrides.oauth_lookup.is_none()
                && overrides.before_install_runtime_hook.is_none()
                && overrides.after_install_revoker_hook.is_none()
        }
        #[cfg(not(test))]
        {
            true
        }
    };

    if inner.logged_out_epoch.load(Ordering::SeqCst) != start_logged_out
        || inner.pending_stop.load(Ordering::SeqCst)
        || inner.reconcile_seq.load(Ordering::SeqCst) != target_seq
    {
        return Ok(());
    }

    if !force_restart
        && overrides.ticket_source.is_none()
        && overrides.clients.is_none()
        && no_test_overrides
    {
        let rt = inner.runtime.lock().await;
        if let Some(h) = rt.as_ref() {
            if inner.logged_out_epoch.load(Ordering::SeqCst) == start_logged_out
                && h.session_ticket.is_live()
                && !matches!(*h.status_rx.borrow(), TransportStatus::AuthFailed { .. })
                && h.peer_self_device_id == device.device_id
            {
                h.peer_enabled.store(access_cfg.enabled, Ordering::Release);
                (h.peer_reconcile)();
                let effective_spa_now = effective_spa_enabled
                    && !inner.spa_persist_failed_revoked.load(Ordering::SeqCst)
                    && inner.spa_disable_epoch.load(Ordering::SeqCst) == start_spa_disable_epoch;
                let was_spa = h.spa_enabled.load(Ordering::Acquire);
                if effective_spa_now && !was_spa {
                    enable_spa_components(
                        &h.spa_epoch,
                        &h.spa_enabled,
                        &h.spa_shutdown,
                        &h.spa_cached,
                    );
                    h.sink_registry.register("remote", h.agent_sink.clone());
                    drop(rt);
                } else if !effective_spa_now && was_spa {
                    let revoked = revoke_spa_components(
                        &h.spa_epoch,
                        &h.spa_enabled,
                        &h.spa_shutdown,
                        &h.spa_cached,
                        Some(&h.spa_downlink_queue),
                    );
                    let transport = h.transport.clone();
                    h.sink_registry.unregister_sink(&h.agent_sink);
                    let sessions = h.sessions.clone();
                    let abort_flags = h.abort_flags.clone();
                    drop(rt);
                    transport.purge_spa_queued(Some(revoked.revoked_epoch));
                    abort_remote_channel_turns(&sessions, &abort_flags).await;
                } else {
                    drop(rt);
                }
                emit_remote_status(app, inner, &llm.home).await;
                return Ok(());
            }
        }
    }

    let ticket_source = overrides
        .ticket_source
        .unwrap_or_else(|| prod_ticket_source(app));
    let (seed_ticket, ws_url) = ticket_source().await.map_err(|e| e.to_string())?;

    // 异步取票期间若收到登出、停用或更新一次的 reconcile 请求，不得挂载旧实例。
    if inner.logged_out_epoch.load(Ordering::SeqCst) != start_logged_out
        || inner.pending_stop.load(Ordering::SeqCst)
        || inner.reconcile_seq.load(Ordering::SeqCst) != target_seq
    {
        return Ok(());
    }

    let sessions_path = sessions_path_for(&llm.home);
    if let Some(parent) = sessions_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建 channels 目录失败: {e}"))?;
    }
    let sessions: Arc<Mutex<SessionMap>> =
        Arc::new(Mutex::new(SessionMap::load(sessions_path).await));
    let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
    let abort_flags = llm.abort_flags.clone();

    // Step 1（#8）：在创建/启动任何候选 Relay、watcher sink、display 或 dispatch 任务之前先停掉旧实例，
    // 消除 stop_inner 阻塞窗口内候选已对外发 Hello / 注册 sink / 执行入站命令的分裂状态。
    stop_inner(inner, app).await;

    // Step 2（#8）：stop_inner 返回后立即复核停止/登出/SPA 状态；若已无需建连则零副作用早退。
    if inner.logged_out_epoch.load(Ordering::SeqCst) != start_logged_out
        || inner.pending_stop.load(Ordering::SeqCst)
    {
        if inner.logged_out_epoch.load(Ordering::SeqCst) != start_logged_out {
            close_and_clear_peer_display(app, &inner.peer, "");
        }
        emit_remote_status(app, inner, &llm.home).await;
        return Ok(());
    }
    let runtime_spa_enabled = device.spa_enabled
        && !inner.spa_persist_failed_revoked.load(Ordering::SeqCst)
        && inner.spa_disable_epoch.load(Ordering::SeqCst) == start_spa_disable_epoch;
    if !runtime_spa_enabled && !access_cfg.enabled {
        emit_remote_status(app, inner, &llm.home).await;
        return Ok(());
    }

    // Step 3（#8）：纯被动构造候选部件（零网络连接、零后台 task、零 watcher sink 注册、零 display 激活）。
    let session_ticket = Arc::new(SessionRevocationTicket::new(
        inner.logged_out_epoch.clone(),
        start_logged_out,
    ));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport_shutdown_tx, transport_shutdown_rx) = watch::channel(false);
    let spa_enabled = Arc::new(AtomicBool::new(runtime_spa_enabled));
    let peer_enabled_flag = Arc::new(AtomicBool::new(access_cfg.enabled));
    let can_dial: Arc<dyn Fn() -> bool + Send + Sync> = {
        let ticket = session_ticket.clone();
        let shut = shutdown_rx.clone();
        let spa_flag = spa_enabled.clone();
        let peer_flag = peer_enabled_flag.clone();
        Arc::new(move || {
            ticket.is_live()
                && !*shut.borrow()
                && (peer_flag.load(Ordering::Acquire) || spa_flag.load(Ordering::Acquire))
        })
    };
    let relay_config = RelayTransportConfig::new(
        ws_url,
        device.device_id.clone(),
        device.device_name.clone(),
        env!("CARGO_PKG_VERSION").to_string(),
        make_token_provider_gated(
            ticket_source,
            seed_ticket,
            can_dial,
            transport_shutdown_tx.clone(),
        ),
    );
    let (relay, relay_starter) = RelayTransport::prepare(relay_config, transport_shutdown_rx);
    let relay = Arc::new(relay);
    let transport: Arc<dyn RemoteTransport> = relay.clone();
    let status_rx = transport.status();
    let (status_emit_tx, mut status_emit_rx) = mpsc::channel::<()>(1);
    let spa_downlink_queue = Arc::new(SpaDownlinkQueue::new_with_observability(
        SPA_PREQUEUE_MAX_FRAMES,
        SPA_PREQUEUE_MAX_BYTES,
        Some(inner.last_error.clone()),
        Some(status_emit_tx.clone()),
    ));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_shutdown_tx, _) = watch::channel(!runtime_spa_enabled);
    let spa_shutdown = Arc::new(FastMutex::new(spa_shutdown_tx));
    let spa_cached = Arc::new(FastMutex::new(None));

    let agent_downlink: Arc<dyn RemoteDownlink> = Arc::new(QueueDownlink::dynamic(
        spa_downlink_queue.clone(),
        spa_enabled.clone(),
        spa_epoch.clone(),
        spa_shutdown.clone(),
        shutdown_rx.clone(),
        session_ticket.clone(),
    ));
    let agent_sink: Arc<dyn AgentStatusSink> = Arc::new(RemoteAgentSink::new(
        agent_downlink,
        state_registry.inner().clone(),
    ));

    let snapshot_source: Arc<dyn RemoteSnapshotSource> = Arc::new(DesktopSnapshotSource {
        history: pty.terminal_history.clone(),
        writers: pty.terminal_writers.clone(),
        idle: idle.inner().clone(),
        state_registry: state_registry.inner().clone(),
        shared_tasks: channel.inner_shared_tasks(),
        coding_mode: channel.shared_coding_mode(),
        conversations: llm.conversations.clone(),
    });
    let sessions_source: Arc<dyn RemoteSessionsSource> = Arc::new(AuditSessionsSource {
        base_dir: llm.audit_base_dir(),
    });

    let dynamic_inbound = Arc::new(DynamicRemoteInbound {
        app: app.clone(),
        device_id: device.device_id.clone(),
        device_path: device_path.clone(),
        fallback_device_name: device.device_name.clone(),
        session_ticket: session_ticket.clone(),
        spa_enabled: spa_enabled.clone(),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        sessions: sessions.clone(),
        conversations: llm.conversations.clone(),
        dedup,
        abort_flags: abort_flags.clone(),
        generations: inner.generations.clone(),
        downlink_queue: spa_downlink_queue.clone(),
        #[cfg(test)]
        downlink_override: None,
        pty_control: Some((pty.terminal_history.clone(), pty.terminal_writers.clone())),
        #[cfg(test)]
        agent_control_override: overrides.agent_control,
        snapshot_source: Some(snapshot_source),
        sessions_source: Some(sessions_source),
        shutdown: shutdown_rx.clone(),
        clients_override: overrides.clients,
        cached: spa_cached.clone(),
        #[cfg(test)]
        before_ensure_inbound_return_hook: overrides.before_ensure_inbound_return_hook,
        #[cfg(test)]
        before_byok_cache_hit_hook: overrides.before_byok_cache_hit_hook,
        #[cfg(test)]
        before_first_request_hook: overrides.before_first_request_hook,
        #[cfg(test)]
        byok_pre_send_hook: overrides.byok_pre_send_hook,
        #[cfg(test)]
        key_store_factory: overrides.key_store_factory,
        #[cfg(test)]
        oauth_lookup: overrides.oauth_lookup,
    });

    #[cfg(test)]
    let peer = match overrides.peer_sender {
        Some(sender_override) => crate::peer_tauri::assemble_with_sender_and_ticket(
            app,
            sender_override,
            &transport,
            inner.peer.clone(),
            &llm,
            &pty,
            &device.device_id,
            device_path,
            &device.device_name,
            session_ticket.clone(),
        ),
        None => crate::peer_tauri::assemble_with_ticket(
            app,
            relay.clone(),
            &transport,
            inner.peer.clone(),
            &llm,
            &pty,
            &device.device_id,
            device_path,
            &device.device_name,
            session_ticket.clone(),
        ),
    };
    #[cfg(not(test))]
    let peer = crate::peer_tauri::assemble_with_ticket(
        app,
        relay.clone(),
        &transport,
        inner.peer.clone(),
        &llm,
        &pty,
        &device.device_id,
        device_path,
        &device.device_name,
        session_ticket.clone(),
    );
    let peer_sink_dyn: Arc<dyn AgentStatusSink> = peer.sink.clone();
    let peer_sink_reconcile = peer.sink.clone();
    let peer_reconcile: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        peer_sink_reconcile.reconcile_access();
    });
    let peer_sink_push = peer.sink.clone();
    let peer_push_status: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |tab_id: &str| {
        peer_sink_push.push_tab_status(tab_id);
    });
    let mut peer_pump = peer.pump;

    const SPA_DISPATCH_QUEUE_CAP: usize = 256;
    #[cfg(test)]
    let spa_dispatch_queue_cap = overrides
        .spa_dispatch_queue_cap
        .unwrap_or(SPA_DISPATCH_QUEUE_CAP)
        .max(1);
    #[cfg(not(test))]
    let spa_dispatch_queue_cap = SPA_DISPATCH_QUEUE_CAP;

    let mut candidate = RemoteRuntime {
        epoch: 0,
        session_ticket: session_ticket.clone(),
        shutdown: shutdown_tx,
        transport_shutdown: transport_shutdown_tx.clone(),
        shutdown_rx: shutdown_rx.clone(),
        relay,
        transport: transport.clone(),
        status_rx,
        spa_enabled: spa_enabled.clone(),
        peer_enabled: peer_enabled_flag.clone(),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        spa_cached: spa_cached.clone(),
        spa_downlink_queue: spa_downlink_queue.clone(),
        generations: inner.generations.clone(),
        sessions: sessions.clone(),
        abort_flags: abort_flags.clone(),
        sink_registry: registry.inner().clone(),
        agent_sink: agent_sink.clone(),
        peer_sink_dyn: peer_sink_dyn.clone(),
        peer_reconcile,
        peer_push_status,
        peer_sender: peer.sender,
        peer_bridge: peer.bridge,
        peer_node_deps: peer.node_deps,
        peer_shared: inner.peer.clone(),
        peer_self_device_id: device.device_id.clone(),
    };

    #[cfg(test)]
    if let Some(ref hook) = overrides.before_install_runtime_hook {
        hook().await;
    }

    // Step 4（#8 + C2）：在 `inner.runtime.lock().await` 内执行零 `.await` 原子提交与启动；
    // 若已停用/登出，直接丢弃被动候选（0 帧、0 sink、0 后台任务、不推进 runtime_epoch）。
    {
        let mut rt = inner.runtime.lock().await;
        let stop_requested = inner.pending_stop.swap(false, Ordering::SeqCst);
        let logged_out = inner.logged_out_epoch.load(Ordering::SeqCst) != start_logged_out;
        let spa_now = device.spa_enabled
            && !inner.spa_persist_failed_revoked.load(Ordering::SeqCst)
            && inner.spa_disable_epoch.load(Ordering::SeqCst) == start_spa_disable_epoch;
        if !spa_now && candidate.spa_enabled.load(Ordering::Acquire) {
            revoke_spa_components(
                &candidate.spa_epoch,
                &candidate.spa_enabled,
                &candidate.spa_shutdown,
                &candidate.spa_cached,
                Some(&candidate.spa_downlink_queue),
            );
        }
        let should_commit = !stop_requested && !logged_out && (spa_now || access_cfg.enabled);
        if !should_commit {
            candidate.session_ticket.revoke();
            let _ = candidate.shutdown.send(true);
            let _ = candidate.transport_shutdown.send(true);
            drop(rt);
            drop(candidate);
            drop(relay_starter);
            if logged_out {
                close_and_clear_peer_display(app, &inner.peer, "");
            }
        } else {
            let installed_epoch = inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            candidate.epoch = installed_epoch;
            let revoker = revoker_from_runtime(&candidate);
            // Dekker 提交序：先挂叶锁 active_revoker 与 active_bridge，再复核 pending_stop /
            // logged_out_epoch / SPA 停用位，确保并发 stop_and_clear_sync / remote_disable_inner
            // 要么被此处观测到并完整回滚，要么必然观测到新 revoker 并同步吊销。
            *inner.active_revoker.lock() = Some(revoker.clone());
            *inner.active_bridge.write() = Some(candidate.peer_bridge.clone());
            #[cfg(test)]
            if let Some(ref hook) = overrides.after_install_revoker_hook {
                hook();
            }
            let stop_after = inner.pending_stop.swap(false, Ordering::SeqCst);
            let logged_out_after = inner.logged_out_epoch.load(Ordering::SeqCst)
                != start_logged_out
                || !revoker.session_ticket.is_live();
            let spa_revoked_after = inner.spa_persist_failed_revoked.load(Ordering::SeqCst)
                || inner.spa_disable_epoch.load(Ordering::SeqCst) != start_spa_disable_epoch
                || (device.spa_enabled && !candidate.spa_enabled.load(Ordering::Acquire));
            if spa_revoked_after {
                revoke_spa_components(
                    &candidate.spa_epoch,
                    &candidate.spa_enabled,
                    &candidate.spa_shutdown,
                    &candidate.spa_cached,
                    Some(&candidate.spa_downlink_queue),
                );
            }
            let spa_now_after = device.spa_enabled
                && !spa_revoked_after
                && candidate.spa_enabled.load(Ordering::Acquire);
            if stop_after || logged_out_after || (!spa_now_after && !access_cfg.enabled) {
                *inner.active_bridge.write() = None;
                clear_active_revoker_if_epoch(inner, installed_epoch);
                revoker.session_ticket.revoke();
                let _ = candidate.shutdown.send(true);
                let _ = candidate.transport_shutdown.send(true);
                drop(rt);
                drop(candidate);
                drop(relay_starter);
                if logged_out_after {
                    close_and_clear_peer_display(app, &inner.peer, "");
                }
            } else {
                // Step 4b（#8）：在仍持有 `inner.runtime` 锁的同一零 `.await` 临界区内同步启动
                // supervisor / forwarder / display / dispatch / watchdog 与 sink 注册，消除提交后放锁
                // 与 `relay_starter.start()` 之间的并发登出/停用窗口；若启动瞬间感知撤销则同步滚回。
                *rt = Some(candidate);
                let supervisor_join = relay_starter.start();
                let forwarder_join = spawn_tagged_spa_forwarder(
                    transport.clone(),
                    spa_downlink_queue.clone(),
                    shutdown_rx.clone(),
                    revoker.session_ticket.clone(),
                );

                let mut inbound_rx = transport.subscribe();
                let mut shutdown_for_dispatch = shutdown_rx.clone();
                peer_pump.activate_display(shutdown_rx.clone());
                let _grant_sweeper_join = crate::peer_tauri::node::spawn_expired_grant_sweeper(
                    app.clone(),
                    peer_pump.sender.clone(),
                    peer_pump.shared.grants.clone(),
                    peer_pump.node_deps.clone(),
                    shutdown_rx.clone(),
                    peer_pump.status_rx.clone(),
                );

                let app_for_status = app.clone();
                let inner_for_status = inner.clone();
                let home_for_status = llm.home.clone();
                {
                    let mut status_shutdown = shutdown_rx.clone();
                    let app = app_for_status;
                    let inner = inner_for_status;
                    let home = home_for_status;
                    tokio::spawn(async move {
                        loop {
                            let next = tokio::select! {
                                _ = status_shutdown.changed() => break,
                                item = status_emit_rx.recv() => item,
                            };
                            if next.is_none() || *status_shutdown.borrow() {
                                break;
                            }
                            emit_remote_status(&app, &inner, &home).await;
                        }
                    });
                }

                let dynamic_inbound_for_dispatch = dynamic_inbound.clone();
                let dispatch_session_ticket = revoker.session_ticket.clone();
                let dispatch_join = tokio::spawn(async move {
                    let mut spa_worker: Option<SpaDispatchWorker> = None;
                    let mut last_warn_at: Option<Instant> = None;
                    let mut ticket_rx = dispatch_session_ticket.subscribe();
                    loop {
                        if *shutdown_for_dispatch.borrow() || !dispatch_session_ticket.is_live() {
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown_for_dispatch.changed() => {
                                break;
                            }
                            _ = ticket_rx.changed() => {
                                if !dispatch_session_ticket.is_live() {
                                    break;
                                }
                            }
                            item = inbound_rx.recv() => match item {
                                Ok(frame) => {
                                    if *shutdown_for_dispatch.borrow() || !dispatch_session_ticket.is_live() {
                                        break;
                                    }
                                    if !peer_pump.handle_app_frame(&frame).await {
                                        dispatch_spa_frame_to_worker(
                                            &mut spa_worker,
                                            &dynamic_inbound_for_dispatch,
                                            &shutdown_for_dispatch,
                                            spa_dispatch_queue_cap,
                                            &mut last_warn_at,
                                            frame,
                                        );
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(n)) => {
                                    eprintln!("[remote] inbound 帧掉队丢弃 {n} 条(broadcast 溢出)");
                                    let _ = kaya_core::app_log::io::append_line(
                                        "remote",
                                        "warn",
                                        serde_json::json!({ "event": "inbound_lagged_dropped", "count": n }),
                                    )
                                    .await;
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                            },
                            p = peer_pump.presence_rx.recv() => match p {
                                Ok(p) => {
                                    if *shutdown_for_dispatch.borrow() || !dispatch_session_ticket.is_live() {
                                        break;
                                    }
                                    peer_pump.handle_presence(&p);
                                }
                                Err(broadcast::error::RecvError::Lagged(n)) => {
                                    let _ = kaya_core::app_log::io::append_line(
                                        "peer",
                                        "warn",
                                        serde_json::json!({ "event": "presence_lagged_dropped", "count": n }),
                                    )
                                    .await;
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                            },
                            changed = peer_pump.status_rx.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                                if *shutdown_for_dispatch.borrow() || !dispatch_session_ticket.is_live() {
                                    break;
                                }
                                let st = peer_pump.status_rx.borrow().clone();
                                peer_pump.handle_status_change(&st);
                                let _ = status_emit_tx.try_send(());
                            }
                        }
                    }
                });

                spawn_remote_watchdog(
                    inner,
                    app,
                    shutdown_rx.clone(),
                    "transport_supervisor",
                    supervisor_join,
                );
                spawn_remote_watchdog(
                    inner,
                    app,
                    shutdown_rx.clone(),
                    "inbound_dispatch",
                    dispatch_join,
                );
                spawn_remote_watchdog(
                    inner,
                    app,
                    shutdown_rx.clone(),
                    "downlink_forwarder",
                    forwarder_join,
                );

                // 注册 watcher sink 前后各复核一次活体，避免与并发 stop_and_clear_sync / remote_disable_inner 竞态残留。
                if revoker.session_ticket.is_live() && !*shutdown_rx.borrow() {
                    registry.register("peer_agent", peer_sink_dyn.clone());
                    if !revoker.session_ticket.is_live() || *shutdown_rx.borrow() {
                        registry.unregister_sink(&peer_sink_dyn);
                    }
                }
                let spa_live_now = || {
                    let tx = spa_shutdown.lock();
                    revoker.session_ticket.is_live()
                        && !*shutdown_rx.borrow()
                        && spa_enabled.load(Ordering::Acquire)
                        && !*tx.borrow()
                };
                if spa_live_now() {
                    registry.register("remote", agent_sink.clone());
                    if !spa_live_now() {
                        registry.unregister_sink(&agent_sink);
                    }
                }

                // 放锁前终检：若在启动临界区内并发触发登出或 SPA-only 停用，此时尚无任何已建连对端需要 Bye，
                // 立即同步关停 transport_shutdown 并摘除新句柄与全部 sink。
                let spa_revoked_during_start = !access_cfg.enabled
                    && (inner.spa_persist_failed_revoked.load(Ordering::SeqCst)
                        || inner.spa_disable_epoch.load(Ordering::SeqCst)
                            != start_spa_disable_epoch
                        || !revoker.spa_enabled.load(Ordering::Acquire));
                if !revoker.session_ticket.is_live()
                    || *shutdown_rx.borrow()
                    || inner.logged_out_epoch.load(Ordering::SeqCst) != start_logged_out
                    || spa_revoked_during_start
                {
                    let _ = transport_shutdown_tx.send(true);
                    if rt.as_ref().is_some_and(|h| h.epoch == revoker.epoch) {
                        *rt = None;
                        *inner.active_bridge.write() = None;
                        clear_active_revoker_if_epoch(inner, revoker.epoch);
                        revoker.session_ticket.revoke();
                        let _ = revoker.shutdown_tx.send(true);
                    }
                    registry.unregister_sink(&peer_sink_dyn);
                    registry.unregister_sink(&agent_sink);
                }
                drop(rt);
            }
        }
    }
    emit_remote_status(app, inner, &llm.home).await;
    Ok(())
}

type SnapshotPushFut =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;
type SnapshotPushHook = Arc<dyn Fn() -> SnapshotPushFut + Send + Sync>;
type CredentialSentinelFut =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;
type CredentialSentinelHook = Arc<
    dyn Fn(
            crate::auth_region::Region,
            bool,
            String,
            String,
            kaya_core::net::proxy::ProxyScope,
        ) -> CredentialSentinelFut
        + Send
        + Sync,
>;

#[derive(Clone, PartialEq, Eq)]
enum ChatCfgFingerprint {
    Override,
    Placeholder,
    Builtin {
        model: String,
        base_url: String,
    },
    Byok {
        provider_id: String,
        model: String,
        base_url: String,
        key_hash: String,
        cfg_ver: u64,
        cred_ver: u64,
    },
    Library {
        provider_id: String,
        model: String,
        base_url: String,
        auth_kind: String,
        region_key: String,
        staging: bool,
        config_hash: String,
        credential_hash: String,
    },
}

fn region_key(region: crate::auth_region::Region) -> &'static str {
    match region {
        crate::auth_region::Region::Cn => "cn",
        crate::auth_region::Region::Intl => "intl",
    }
}

fn update_sha256_len_prefixed(hasher: &mut sha2::Sha256, bytes: &[u8]) {
    use sha2::Digest;
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

fn library_config_hash(
    provider: &crate::model_library::ModelProvider,
    model: &str,
    base_url: &str,
    auth_kind: &str,
    selected_model: &crate::model_library::ProviderModel,
) -> Result<String, String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    update_sha256_len_prefixed(&mut hasher, provider.id.as_bytes());
    update_sha256_len_prefixed(&mut hasher, model.as_bytes());
    update_sha256_len_prefixed(&mut hasher, base_url.as_bytes());
    update_sha256_len_prefixed(&mut hasher, auth_kind.as_bytes());
    update_sha256_len_prefixed(
        &mut hasher,
        provider.preset_id.as_deref().unwrap_or("").as_bytes(),
    );
    let chat_bytes = serde_json::to_vec(&provider.chat).map_err(|e| e.to_string())?;
    update_sha256_len_prefixed(&mut hasher, &chat_bytes);
    let openai_bytes = serde_json::to_vec(&provider.openai).map_err(|e| e.to_string())?;
    update_sha256_len_prefixed(&mut hasher, &openai_bytes);
    // extra_headers 含准敏感头值，只把长度前缀后的哈希写入指纹，不留存原文。
    hasher.update((provider.extra_headers.len() as u64).to_le_bytes());
    for (k, v) in &provider.extra_headers {
        update_sha256_len_prefixed(&mut hasher, k.as_bytes());
        update_sha256_len_prefixed(&mut hasher, v.as_bytes());
    }
    let model_bytes = serde_json::to_vec(selected_model).map_err(|e| e.to_string())?;
    update_sha256_len_prefixed(&mut hasher, &model_bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

fn oauth_bundle_credential_hash(
    bundle: &kaya_core::oauth::OAuthTokenBundle,
    is_expired: bool,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    update_sha256_len_prefixed(&mut hasher, b"oauth");
    update_sha256_len_prefixed(&mut hasher, bundle.access_token.trim().as_bytes());
    update_sha256_len_prefixed(&mut hasher, bundle.refresh_token.as_bytes());
    hasher.update(bundle.expires_at.to_le_bytes());
    update_sha256_len_prefixed(
        &mut hasher,
        bundle.account_id.as_deref().unwrap_or("").as_bytes(),
    );
    update_sha256_len_prefixed(&mut hasher, bundle.device_id.as_bytes());
    hasher.update([u8::from(is_expired)]);
    format!("{:x}", hasher.finalize())
}

type OAuthBundleGetFn<'a> =
    &'a dyn Fn(
        crate::auth_region::Region,
        bool,
        &str,
    ) -> Result<Option<kaya_core::oauth::OAuthTokenBundle>, String>;

#[cfg(test)]
fn oauth_bundle_available_with(
    region: crate::auth_region::Region,
    staging: bool,
    provider: &crate::model_library::ModelProvider,
    oauth_get: OAuthBundleGetFn<'_>,
) -> bool {
    let runtime = crate::provider_auth::auth_runtime();
    if runtime.is_expired(&provider.id)
        || !crate::provider_auth::oauth_endpoints_allowlisted(provider)
    {
        return false;
    }
    match oauth_get(region, staging, &provider.id) {
        Ok(kc_bundle) => runtime
            .resolve_effective_bundle_with_keychain(&provider.id, kc_bundle)
            .is_some(),
        Err(_) => {
            eprintln!("[remote] oauth token read for {} failed", provider.id);
            false
        }
    }
}

fn resolve_library_fingerprint(
    store_path: &Path,
    region: crate::auth_region::Region,
    staging: bool,
    provider_id: &str,
    model: &str,
    keys: &dyn crate::model_library::KeyStore,
    oauth_get: OAuthBundleGetFn<'_>,
) -> Result<ChatCfgFingerprint, String> {
    let providers = crate::model_library::read_providers(store_path)
        .map_err(|e| format!("模型库读取失败: {e}"))?;
    let target = crate::provider_chat::resolve_chat_target(&providers, provider_id, model)?;
    let provider = providers
        .iter()
        .find(|p| p.id == target.provider_id)
        .ok_or_else(|| {
            format!(
                "model_provider_not_found:{}",
                crate::model_library::clamp_sentinel_payload(&target.provider_id)
            )
        })?;
    let selected_model = provider
        .models
        .iter()
        .find(|m| m.enabled && m.id.trim() == target.model)
        .ok_or_else(|| {
            format!(
                "{}:{}:{}",
                crate::provider_chat::CHAT_MODEL_UNAVAILABLE,
                crate::model_library::clamp_sentinel_payload(&target.provider_id),
                crate::model_library::clamp_sentinel_payload(&target.model)
            )
        })?;
    let auth_kind = crate::model_library::provider_auth_kind(provider).to_string();
    let config_hash = library_config_hash(
        provider,
        &target.model,
        &target.base_url,
        &auth_kind,
        selected_model,
    )?;
    let credential_hash = if auth_kind == "oauth" {
        let runtime = crate::provider_auth::auth_runtime();
        let is_expired = runtime.is_expired(&target.provider_id);
        if is_expired {
            return Err(crate::provider_auth::OAUTH_EXPIRED.to_string());
        }
        if !crate::provider_auth::oauth_endpoints_allowlisted(provider) {
            return Err(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string());
        }
        let kc_bundle = oauth_get(region, staging, &target.provider_id)?;
        let Some(bundle) =
            runtime.resolve_effective_bundle_with_keychain(&target.provider_id, kc_bundle)
        else {
            return Err(crate::provider_auth::OAUTH_NOT_LOGGED_IN.to_string());
        };
        oauth_bundle_credential_hash(&bundle, is_expired)
    } else {
        match keys.get_for_provider(provider)? {
            Some(k) if !k.trim().is_empty() => {
                use sha2::Digest;
                let mut hasher = sha2::Sha256::new();
                update_sha256_len_prefixed(&mut hasher, b"api_key");
                update_sha256_len_prefixed(&mut hasher, k.trim().as_bytes());
                format!("{:x}", hasher.finalize())
            }
            _ if kaya_core::llm::openai_compatible::is_local_base_url(&target.base_url) => {
                sha256_hex(b"keyless")
            }
            _ => {
                return Err(format!(
                    "model_provider_no_api_key:{}",
                    crate::model_library::clamp_sentinel_payload(&target.provider_id)
                ));
            }
        }
    };
    Ok(ChatCfgFingerprint::Library {
        provider_id: target.provider_id,
        model: target.model,
        base_url: target.base_url,
        auth_kind,
        region_key: region_key(region).to_string(),
        staging,
        config_hash,
        credential_hash,
    })
}

#[allow(clippy::too_many_arguments)]
fn chat_cfg_fingerprint(
    cfg: &RemoteChatConfig,
    builtin_base: &str,
    store_path: &Path,
    region: crate::auth_region::Region,
    staging: bool,
    cfg_ver: u64,
    cred_ver: u64,
    keys: &dyn crate::model_library::KeyStore,
    oauth_get: OAuthBundleGetFn<'_>,
) -> Result<ChatCfgFingerprint, String> {
    match cfg {
        RemoteChatConfig::Builtin { model } => Ok(ChatCfgFingerprint::Builtin {
            model: model.clone(),
            base_url: builtin_base.to_owned(),
        }),
        RemoteChatConfig::Byok {
            provider_id,
            model,
            base_url,
            api_key,
        } => Ok(ChatCfgFingerprint::Byok {
            provider_id: provider_id.clone(),
            model: model.clone(),
            base_url: base_url.clone(),
            key_hash: sha256_hex(api_key.as_bytes()),
            cfg_ver,
            cred_ver,
        }),
        RemoteChatConfig::LibraryProvider { provider_id, model } => resolve_library_fingerprint(
            store_path,
            region,
            staging,
            provider_id,
            model,
            keys,
            oauth_get,
        ),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DynamicInboundSig {
    spa_epoch: u64,
    device_name: String,
    search_cfg_json: String,
    is_en: bool,
    chat: ChatCfgFingerprint,
}

struct CachedDynamicInbound {
    sig: DynamicInboundSig,
    inbound: RemoteInbound,
}

/// 按需动态构建并刷新 SPA `RemoteInbound`：
/// - `spa_enabled == false` 时完全阻断 SPA 入站帧；
/// - `TurnConfig` / `device_name` / 模型库 / keychain 在每笔 `chat_send` 现场刷新，
///   改设备名、换模型或撤 API Key 立即生效且绝不冻结于启动时刻；
/// - 非 `chat_send` 命令（`ping`/`agents_snapshot`/`snapshot_req` 等）零模型依赖即可响应。
struct DynamicRemoteInbound<R: Runtime> {
    app: AppHandle<R>,
    device_id: String,
    device_path: PathBuf,
    fallback_device_name: String,
    session_ticket: Arc<SessionRevocationTicket>,
    spa_enabled: Arc<AtomicBool>,
    spa_epoch: Arc<AtomicU64>,
    spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: RemoteAbortFlags,
    generations: Arc<GenerationRegistry>,
    downlink_queue: Arc<SpaDownlinkQueue>,
    #[cfg(test)]
    downlink_override: Option<Arc<dyn RemoteDownlink>>,
    pty_control: Option<(TerminalHistoryStore, TerminalWriterStore)>,
    #[cfg(test)]
    agent_control_override: Option<Arc<dyn RemoteAgentControl>>,
    snapshot_source: Option<Arc<dyn RemoteSnapshotSource>>,
    sessions_source: Option<Arc<dyn RemoteSessionsSource>>,
    shutdown: watch::Receiver<bool>,
    clients_override: Option<ClientFactory>,
    cached: Arc<FastMutex<Option<CachedDynamicInbound>>>,
    #[cfg(test)]
    before_ensure_inbound_return_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    before_byok_cache_hit_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    before_first_request_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    byok_pre_send_hook: Option<PreSendHook>,
    #[cfg(test)]
    key_store_factory: Option<TestKeyStoreFactory>,
    #[cfg(test)]
    oauth_lookup: Option<TestOAuthLookup>,
}

struct SpaDispatchWorker {
    epoch: u64,
    spa_rx: watch::Receiver<bool>,
    tx: mpsc::Sender<AppFrame>,
}

fn spawn_spa_dispatch_worker<R: Runtime>(
    dynamic_inbound: Arc<DynamicRemoteInbound<R>>,
    relay_shutdown: watch::Receiver<bool>,
    current_epoch: u64,
    worker_spa_rx: watch::Receiver<bool>,
    queue_cap: usize,
) -> SpaDispatchWorker {
    let (tx, mut rx) = mpsc::channel::<AppFrame>(queue_cap);
    let spa_rx_for_worker = worker_spa_rx.clone();
    tokio::spawn(async move {
        let mut worker_relay_rx = relay_shutdown;
        let mut worker_spa_rx = spa_rx_for_worker;
        loop {
            if *worker_relay_rx.borrow()
                || *worker_spa_rx.borrow()
                || dynamic_inbound.current_spa_epoch() != current_epoch
            {
                break;
            }
            let next = tokio::select! {
                biased;
                _ = worker_relay_rx.changed() => break,
                _ = worker_spa_rx.changed() => break,
                item = rx.recv() => item,
            };
            if *worker_relay_rx.borrow()
                || *worker_spa_rx.borrow()
                || dynamic_inbound.current_spa_epoch() != current_epoch
            {
                break;
            }
            let Some(frame) = next else {
                break;
            };
            dynamic_inbound
                .dispatch_for_generation(&frame, current_epoch, &worker_spa_rx)
                .await;
        }
    });
    SpaDispatchWorker {
        epoch: current_epoch,
        spa_rx: worker_spa_rx,
        tx,
    }
}

fn emit_spa_dispatch_busy_if_active<R: Runtime>(
    dynamic_inbound: &Arc<DynamicRemoteInbound<R>>,
    epoch: u64,
    spa_rx: &watch::Receiver<bool>,
    dropped_frame: &AppFrame,
    reason: &'static str,
    last_warn_at: &mut Option<Instant>,
) {
    let now = Instant::now();
    if last_warn_at.is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(5))
    {
        *last_warn_at = Some(now);
        eprintln!("[remote] SPA inbound dispatch queue drop ({reason})");
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = kaya_core::app_log::io::append_line(
                    "remote",
                    "warn",
                    serde_json::json!({ "event": "spa_dispatch_queue_drop", "reason": reason }),
                )
                .await;
            });
        }
    }
    if is_valid_spa_source(dropped_frame) && dynamic_inbound.is_spa_active(epoch, spa_rx) {
        let cmd_id = dropped_frame
            .payload
            .get("cmd_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let downlink = dynamic_inbound.downlink_for_generation(epoch, spa_rx);
        downlink.send_payload(&DownPayload::Error(ErrorPayload {
            cmd_id,
            code: RemoteErrorCode::Busy,
            message: "远程命令处理队列已满，请稍后重试".into(),
        }));
    }
}

fn dispatch_spa_frame_to_worker<R: Runtime>(
    spa_worker: &mut Option<SpaDispatchWorker>,
    dynamic_inbound: &Arc<DynamicRemoteInbound<R>>,
    shutdown_for_dispatch: &watch::Receiver<bool>,
    queue_cap: usize,
    last_warn_at: &mut Option<Instant>,
    frame: AppFrame,
) {
    // 零副作用前置来源校验（#13a）：非法来源（带 device_id 或缺/空白 client_id）
    // 绝不进入 SPA 队列、不触发 worker 启动、不挤占队列容量、不发错误广播。
    if !is_valid_spa_source(&frame) {
        return;
    }
    let Some((current_epoch, worker_spa_rx)) = dynamic_inbound.capture_spa_generation() else {
        *spa_worker = None;
        return;
    };
    let need_spawn = spa_worker
        .as_ref()
        .is_none_or(|w| w.epoch != current_epoch || w.tx.is_closed());
    if need_spawn {
        *spa_worker = Some(spawn_spa_dispatch_worker(
            dynamic_inbound.clone(),
            shutdown_for_dispatch.clone(),
            current_epoch,
            worker_spa_rx,
            queue_cap,
        ));
    }
    let Some(worker) = spa_worker.as_ref() else {
        return;
    };
    let worker_spa_rx_check = worker.spa_rx.clone();
    match worker.tx.try_send(frame) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(dropped_frame)) => {
            emit_spa_dispatch_busy_if_active(
                dynamic_inbound,
                current_epoch,
                &worker_spa_rx_check,
                &dropped_frame,
                "full",
                last_warn_at,
            );
        }
        Err(mpsc::error::TrySendError::Closed(dropped_frame)) => {
            *spa_worker = None;
            if dynamic_inbound.is_spa_active(current_epoch, &worker_spa_rx_check) {
                let fresh = spawn_spa_dispatch_worker(
                    dynamic_inbound.clone(),
                    shutdown_for_dispatch.clone(),
                    current_epoch,
                    worker_spa_rx_check.clone(),
                    queue_cap,
                );
                let retry = fresh.tx.try_send(dropped_frame);
                *spa_worker = Some(fresh);
                if let Err(err) = retry {
                    let dropped = match err {
                        mpsc::error::TrySendError::Full(f)
                        | mpsc::error::TrySendError::Closed(f) => f,
                    };
                    emit_spa_dispatch_busy_if_active(
                        dynamic_inbound,
                        current_epoch,
                        &worker_spa_rx_check,
                        &dropped,
                        "closed_retry",
                        last_warn_at,
                    );
                }
            }
        }
    }
}

fn is_valid_spa_source(frame: &AppFrame) -> bool {
    frame.from_device_id.is_none()
        && frame
            .from_client_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

impl<R: Runtime> DynamicRemoteInbound<R> {
    fn current_spa_epoch(&self) -> u64 {
        self.spa_epoch.load(Ordering::Acquire)
    }

    fn capture_spa_generation(&self) -> Option<(u64, watch::Receiver<bool>)> {
        if *self.shutdown.borrow() || !self.session_ticket.is_live() {
            return None;
        }
        let tx = self.spa_shutdown.lock();
        if !self.session_ticket.is_live() || !self.spa_enabled.load(Ordering::Acquire) {
            return None;
        }
        let epoch = self.spa_epoch.load(Ordering::Acquire);
        let rx = tx.subscribe();
        if *rx.borrow() {
            return None;
        }
        Some((epoch, rx))
    }

    fn is_spa_active(&self, epoch: u64, spa_rx: &watch::Receiver<bool>) -> bool {
        self.session_ticket.is_live()
            && !*self.shutdown.borrow()
            && !*spa_rx.borrow()
            && self.spa_enabled.load(Ordering::Acquire)
            && self.spa_epoch.load(Ordering::Acquire) == epoch
    }

    fn spa_live_check(
        &self,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let session_ticket = self.session_ticket.clone();
        let shutdown = self.shutdown.clone();
        let spa_rx = spa_rx.clone();
        let spa_enabled = self.spa_enabled.clone();
        let spa_epoch = self.spa_epoch.clone();
        Arc::new(move || {
            session_ticket.is_live()
                && !*shutdown.borrow()
                && !*spa_rx.borrow()
                && spa_enabled.load(Ordering::Acquire)
                && spa_epoch.load(Ordering::Acquire) == epoch
        })
    }

    /// 持 `spa_shutdown.lock()` 的发送期线性化守卫：与 `revoke_spa_components` 严格互斥，
    /// 锁序统一为 `listener -> spa_shutdown.lock() -> ChatPrincipal::with_current`。
    fn spa_send_authority(
        &self,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> kaya_core::net::proxy::SendGate {
        let spa_shutdown = self.spa_shutdown.clone();
        let session_ticket = self.session_ticket.clone();
        let shutdown = self.shutdown.clone();
        let spa_rx = spa_rx.clone();
        let spa_enabled = self.spa_enabled.clone();
        let spa_epoch = self.spa_epoch.clone();
        Arc::new(move |send| {
            let _gate = spa_shutdown.lock();
            if !session_ticket.is_live()
                || *shutdown.borrow()
                || *spa_rx.borrow()
                || !spa_enabled.load(Ordering::Acquire)
                || spa_epoch.load(Ordering::Acquire) != epoch
            {
                return false;
            }
            send();
            true
        })
    }

    fn downlink_for_generation(
        &self,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> Arc<dyn RemoteDownlink> {
        #[cfg(test)]
        if let Some(ref custom) = self.downlink_override {
            return custom.clone();
        }
        Arc::new(QueueDownlink::for_generation(
            self.downlink_queue.clone(),
            epoch,
            spa_rx.clone(),
            self.spa_enabled.clone(),
            self.spa_epoch.clone(),
            self.shutdown.clone(),
            self.session_ticket.clone(),
        ))
    }

    fn event_sink_for_generation(
        &self,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> (
        Arc<dyn LlmEventSink>,
        kaya_core::remote::inbound::TurnEventSinkFactory,
    ) {
        let multiplex = RemoteTurnMultiplexSink::new(
            self.downlink_queue.clone(),
            self.generations.clone(),
            epoch,
            spa_rx.clone(),
            self.spa_enabled.clone(),
            self.spa_epoch.clone(),
            self.shutdown.clone(),
            self.session_ticket.clone(),
        );
        let shared_sink: Arc<dyn LlmEventSink> = Arc::new(FanoutSink::new(vec![
            Arc::new(TauriLlmEventSink::new(self.app.clone())),
            multiplex.clone(),
        ]));
        let app_for_turn = self.app.clone();
        let turn_factory: kaya_core::remote::inbound::TurnEventSinkFactory = Arc::new(move || {
            Arc::new(FanoutSink::new(vec![
                Arc::new(TauriLlmEventSink::new(app_for_turn.clone())),
                multiplex.for_turn(),
            ]))
        });
        (shared_sink, turn_factory)
    }

    fn agent_control_for_generation(
        &self,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> Option<Arc<dyn RemoteAgentControl>> {
        #[cfg(test)]
        if let Some(ref custom) = self.agent_control_override {
            return Some(custom.clone());
        }
        self.pty_control
            .as_ref()
            .map(|(history, writers)| -> Arc<dyn RemoteAgentControl> {
                Arc::new(WatcherAgentControl::for_generation(
                    history.clone(),
                    writers.clone(),
                    self.spa_enabled.clone(),
                    self.spa_epoch.clone(),
                    self.spa_shutdown.clone(),
                    self.shutdown.clone(),
                    self.session_ticket.clone(),
                    epoch,
                    spa_rx.clone(),
                ))
            })
    }

    #[cfg(test)]
    async fn dispatch(&self, frame: &AppFrame) {
        let Some((epoch, spa_rx)) = self.capture_spa_generation() else {
            return;
        };
        self.dispatch_for_generation(frame, epoch, &spa_rx).await;
    }

    async fn dispatch_for_generation(
        &self,
        frame: &AppFrame,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) {
        if !self.is_spa_active(epoch, spa_rx) {
            return;
        }
        // 必须先校验 SPA 来源（与 RemoteInbound::dispatch 同一正白名单），
        // 非法来源（device 帧或缺失/空白 client_id）绝不触发 lazy-load / keychain / 下行错误回复。
        if !is_valid_spa_source(frame) {
            return;
        }
        let cmd = frame
            .payload
            .get("cmd")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cmd_id = frame
            .payload
            .get("cmd_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let res = self.ensure_inbound(cmd == "chat_send", epoch, spa_rx).await;
        if !self.is_spa_active(epoch, spa_rx) {
            return;
        }
        let inbound = match res {
            Ok(ib) => ib,
            Err(msg) => {
                let downlink = self.downlink_for_generation(epoch, spa_rx);
                downlink.send_payload(&DownPayload::Error(ErrorPayload {
                    cmd_id: cmd_id.to_owned(),
                    code: RemoteErrorCode::Internal,
                    message: msg,
                }));
                return;
            }
        };
        inbound.dispatch(frame).await;
    }

    async fn ensure_inbound(
        &self,
        require_chat_cfg: bool,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> Result<RemoteInbound, String> {
        let res = self
            .ensure_inbound_inner(require_chat_cfg, epoch, spa_rx)
            .await;
        #[cfg(test)]
        if let Some(hook) = &self.before_ensure_inbound_return_hook {
            hook().await;
        }
        res
    }

    fn clear_cache_if_active(&self, epoch: u64, spa_rx: &watch::Receiver<bool>) {
        let _shutdown_guard = self.spa_shutdown.lock();
        if self.is_spa_active(epoch, spa_rx) {
            *self.cached.lock() = None;
        }
    }

    async fn ensure_inbound_inner(
        &self,
        require_chat_cfg: bool,
        epoch: u64,
        spa_rx: &watch::Receiver<bool>,
    ) -> Result<RemoteInbound, String> {
        if !self.is_spa_active(epoch, spa_rx) {
            return Err("远程访问已停用".into());
        }
        let llm = self
            .app
            .try_state::<LLMState>()
            .ok_or_else(|| "LLMState 未就绪".to_string())?;
        let channel = self
            .app
            .try_state::<ChannelState>()
            .ok_or_else(|| "ChannelState 未就绪".to_string())?;
        let auth = self
            .app
            .try_state::<AuthState>()
            .ok_or_else(|| "AuthState 未就绪".to_string())?;

        let dev_path = self.device_path.clone();
        let device_name = tokio::task::spawn_blocking(move || {
            load_device(&dev_path).ok().flatten().map(|d| d.device_name)
        })
        .await
        .ok()
        .flatten()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| self.fallback_device_name.clone());
        if !self.is_spa_active(epoch, spa_rx) {
            return Err("远程访问已停用".into());
        }
        let search_cfg = llm.search_config.read().clone();
        let search_cfg_json = serde_json::to_string(&search_cfg).unwrap_or_default();
        let locale = remote_locale();
        let is_en = !locale.is_zh();

        let region = auth.region();
        let staging = auth.staging.load(Ordering::Relaxed);
        let builtin_base = users_base(region, staging).to_string();

        let mut resolved_store_path: Option<PathBuf> = None;
        let mut version_tickets: Option<(
            crate::model_library::LibraryVersionTicket,
            crate::secret_tauri::CredentialVersionTicket,
        )> = None;
        let mut pre_cfg_ver = crate::model_library::library_config_version();
        let mut pre_cred_ver = crate::secret_tauri::secret_credential_version();
        let (chat_cfg, chat_fp) = if self.clients_override.is_some() {
            (None, ChatCfgFingerprint::Override)
        } else if require_chat_cfg {
            let builtin_allowed = auth
                .snapshot
                .read()
                .await
                .as_ref()
                .map(|s| s.has_paid_access())
                .unwrap_or(false);
            if !self.is_spa_active(epoch, spa_rx) {
                return Err("远程访问已停用".into());
            }
            let store_path = match crate::model_library::store_path() {
                Ok(p) => p,
                Err(e) => {
                    self.clear_cache_if_active(epoch, spa_rx);
                    return Err(e);
                }
            };
            resolved_store_path = Some(store_path.clone());
            let builtin_base_for_block = builtin_base.clone();
            #[cfg(test)]
            let key_store_factory = self.key_store_factory.clone();
            #[cfg(test)]
            let oauth_lookup = self.oauth_lookup.clone();
            let resolved_res = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                let mut keys = match key_store_factory {
                    Some(f) => f(),
                    None => crate::model_library::keychain_store(region, staging),
                };
                #[cfg(not(test))]
                let mut keys = crate::model_library::keychain_store(region, staging);

                #[cfg(test)]
                let has_test_oauth = oauth_lookup.is_some();
                #[cfg(test)]
                let oauth_get_fn = move |r, s, id: &str| match &oauth_lookup {
                    Some(lookup) => lookup(r, s, id),
                    None => crate::secret_tauri::oauth_token_get_sync(r, s, id),
                };
                #[cfg(not(test))]
                let oauth_get_fn =
                    |r, s, id: &str| crate::secret_tauri::oauth_token_get_sync(r, s, id);

                // 先完成幂等一次性迁移，再采样跨进程版本票据与进程内版本号，
                // 避免首次读取旧/未迁移库文件时自身的迁移落盘误触发自失效（#12 / #11）。
                if !builtin_allowed {
                    crate::model_library::ensure_migrated_v2(&store_path, keys.as_mut());
                }
                let snap_cfg_ver = crate::model_library::library_config_version();
                let snap_cred_ver = crate::secret_tauri::secret_credential_version();
                let lib_ticket =
                    crate::model_library::capture_library_version_ticket_at(&store_path);
                let cred_ticket = capture_credential_ticket_for_store(&store_path);

                let resolved = resolve_remote_chat_config(
                    builtin_allowed,
                    &store_path,
                    keys.as_mut(),
                    &|p| {
                        #[cfg(test)]
                        if has_test_oauth {
                            return oauth_bundle_available_with(region, staging, p, &oauth_get_fn);
                        }
                        crate::remote_config::oauth_bundle_available(region, staging, p)
                    },
                )?;
                match resolved {
                    Some(cfg) => {
                        let fp = chat_cfg_fingerprint(
                            &cfg,
                            &builtin_base_for_block,
                            &store_path,
                            region,
                            staging,
                            snap_cfg_ver,
                            snap_cred_ver,
                            keys.as_ref(),
                            &oauth_get_fn,
                        )?;
                        let tickets_current = matches!(cfg, RemoteChatConfig::Builtin { .. })
                            || (lib_ticket.is_current() && cred_ticket.is_current());
                        if !tickets_current
                            || (
                                crate::model_library::library_config_version(),
                                crate::secret_tauri::secret_credential_version(),
                            ) != (snap_cfg_ver, snap_cred_ver)
                        {
                            return Err("remote_byok_config_changed_or_revoked".to_string());
                        }
                        Ok(Some((
                            cfg,
                            fp,
                            snap_cfg_ver,
                            snap_cred_ver,
                            lib_ticket,
                            cred_ticket,
                        )))
                    }
                    None => Ok(None),
                }
            })
            .await
            .map_err(|e| format!("resolve remote chat config join: {e}"));
            if !self.is_spa_active(epoch, spa_rx) {
                return Err("远程访问已停用".into());
            }
            match resolved_res {
                Ok(Ok(Some((cfg, fp, snap_cfg_ver, snap_cred_ver, lib_ticket, cred_ticket)))) => {
                    pre_cfg_ver = snap_cfg_ver;
                    pre_cred_ver = snap_cred_ver;
                    if !matches!(cfg, RemoteChatConfig::Builtin { .. }) {
                        version_tickets = Some((lib_ticket, cred_ticket));
                    }
                    (Some(cfg), fp)
                }
                Ok(Ok(None)) => {
                    self.clear_cache_if_active(epoch, spa_rx);
                    return Err(
                        "远程访问需要已登录(内置模型)或在 设置 → 模型 配置至少一条可用模型".into(),
                    );
                }
                Ok(Err(e)) | Err(e) => {
                    self.clear_cache_if_active(epoch, spa_rx);
                    return Err(e);
                }
            }
        } else {
            (None, ChatCfgFingerprint::Placeholder)
        };

        let mut sig = DynamicInboundSig {
            spa_epoch: epoch,
            device_name: device_name.clone(),
            search_cfg_json,
            is_en,
            chat: chat_fp,
        };

        {
            let cache_hit = {
                let cache = self.cached.lock();
                cache.as_ref().and_then(|existing| {
                    let matched = existing.sig == sig
                        || (!require_chat_cfg
                            && existing.sig.spa_epoch == sig.spa_epoch
                            && existing.sig.device_name == sig.device_name
                            && existing.sig.search_cfg_json == sig.search_cfg_json
                            && existing.sig.is_en == sig.is_en);
                    matched.then(|| existing.inbound.clone())
                })
            };
            if let Some(hit_inbound) = cache_hit {
                #[cfg(test)]
                if require_chat_cfg {
                    if let Some(hook) = &self.before_byok_cache_hit_hook {
                        hook().await;
                    }
                }
                if !self.is_spa_active(epoch, spa_rx) {
                    return Err("远程访问已停用".into());
                }
                let tickets_ok = version_tickets
                    .as_ref()
                    .is_none_or(|(lib, cred)| lib.is_current() && cred.is_current());
                if require_chat_cfg
                    && self.clients_override.is_none()
                    && (!tickets_ok
                        || (
                            crate::model_library::library_config_version(),
                            crate::secret_tauri::secret_credential_version(),
                        ) != (pre_cfg_ver, pre_cred_ver))
                {
                    self.clear_cache_if_active(epoch, spa_rx);
                    return Err("remote_byok_config_changed_or_revoked".into());
                }
                return Ok(hit_inbound);
            }
        }

        let library_target_info = match &chat_cfg {
            Some(RemoteChatConfig::LibraryProvider { provider_id, model }) => {
                Some((provider_id.clone(), model.clone()))
            }
            _ => None,
        };

        let spa_live_check = self.spa_live_check(epoch, spa_rx);
        let spa_send_authority = self.spa_send_authority(epoch, spa_rx);
        let byok_ctx = ByokRevalidateContext {
            store_path: resolved_store_path.clone(),
            cached: self.cached.clone(),
            spa_guard: Some(spa_live_check.clone()),
            spa_authority: Some(spa_send_authority),
            session_ticket: self.session_ticket.clone(),
            #[cfg(test)]
            key_store_factory: self.key_store_factory.clone(),
            #[cfg(test)]
            oauth_lookup: self.oauth_lookup.clone(),
            #[cfg(test)]
            before_first_request_hook: self.before_first_request_hook.clone(),
            #[cfg(test)]
            pre_send_hook: self.byok_pre_send_hook.clone(),
        };
        let (mut cfg, clients) = match build_turn_deps(
            &self.app,
            &llm,
            &channel,
            &auth,
            chat_cfg,
            self.clients_override.clone(),
            byok_ctx,
        )
        .await
        {
            Ok(pair) => pair,
            Err(e) => {
                if require_chat_cfg {
                    self.clear_cache_if_active(epoch, spa_rx);
                }
                return Err(e);
            }
        };
        cfg.remote_bridge = None;

        // #11: `LibraryProvider` 在 `build_turn_deps` 预检期间可能执行 OAuth 主动刷新并落盘 Keychain，
        // 从而推进 `SECRET_CREDENTIAL_VERSION` 与 `credential.gate-epoch`。若模型库本身未变化但凭据版本推进，
        // 在锁外重新核验目标 provider 配置与当前凭据仍有效（排除外部撤销/替换），并刷新票据与指纹，
        // 绝不因自身 OAuth 刷新误杀。
        if require_chat_cfg && self.clients_override.is_none() {
            if let Some((ref pid, ref mdl)) = library_target_info {
                let lib_ok = version_tickets
                    .as_ref()
                    .is_none_or(|(lib, _)| lib.is_current())
                    && crate::model_library::library_config_version() == pre_cfg_ver;
                let cred_changed = version_tickets
                    .as_ref()
                    .is_some_and(|(_, cred)| !cred.is_current())
                    || crate::secret_tauri::secret_credential_version() != pre_cred_ver;
                if lib_ok && cred_changed {
                    let Some(store_path) = resolved_store_path.clone() else {
                        self.clear_cache_if_active(epoch, spa_rx);
                        return Err("remote_byok_config_changed_or_revoked".into());
                    };
                    let pid = pid.clone();
                    let mdl = mdl.clone();
                    let prev_fp = sig.chat.clone();
                    #[cfg(test)]
                    let key_store_factory = self.key_store_factory.clone();
                    #[cfg(test)]
                    let oauth_lookup = self.oauth_lookup.clone();
                    let recheck = tokio::task::spawn_blocking(move || {
                        #[cfg(test)]
                        let keys = match key_store_factory {
                            Some(f) => f(),
                            None => crate::model_library::keychain_store(region, staging),
                        };
                        #[cfg(not(test))]
                        let keys = crate::model_library::keychain_store(region, staging);
                        #[cfg(test)]
                        let oauth_get_fn = move |r, s, id: &str| match &oauth_lookup {
                            Some(lookup) => lookup(r, s, id),
                            None => crate::secret_tauri::oauth_token_get_sync(r, s, id),
                        };
                        #[cfg(not(test))]
                        let oauth_get_fn =
                            |r, s, id: &str| crate::secret_tauri::oauth_token_get_sync(r, s, id);

                        let snap_cfg_ver = crate::model_library::library_config_version();
                        let snap_cred_ver = crate::secret_tauri::secret_credential_version();
                        let post_lib =
                            crate::model_library::capture_library_version_ticket_at(&store_path);
                        let post_cred = capture_credential_ticket_for_store(&store_path);
                        let post_fp = resolve_library_fingerprint(
                            &store_path,
                            region,
                            staging,
                            &pid,
                            &mdl,
                            keys.as_ref(),
                            &oauth_get_fn,
                        )?;
                        let structural_match = match (&prev_fp, &post_fp) {
                            (
                                ChatCfgFingerprint::Library {
                                    provider_id: p1,
                                    model: m1,
                                    base_url: u1,
                                    auth_kind: a1,
                                    region_key: r1,
                                    staging: s1,
                                    config_hash: c1,
                                    credential_hash: k1,
                                },
                                ChatCfgFingerprint::Library {
                                    provider_id: p2,
                                    model: m2,
                                    base_url: u2,
                                    auth_kind: a2,
                                    region_key: r2,
                                    staging: s2,
                                    config_hash: c2,
                                    credential_hash: k2,
                                },
                            ) => {
                                p1 == p2
                                    && m1 == m2
                                    && u1 == u2
                                    && a1 == a2
                                    && r1 == r2
                                    && s1 == s2
                                    && c1 == c2
                                    && (a1 == "oauth" || k1 == k2)
                            }
                            _ => false,
                        };
                        if !structural_match
                            || !post_lib.is_current()
                            || !post_cred.is_current()
                            || (
                                crate::model_library::library_config_version(),
                                crate::secret_tauri::secret_credential_version(),
                            ) != (snap_cfg_ver, snap_cred_ver)
                        {
                            return Err("remote_byok_config_changed_or_revoked".to_string());
                        }
                        Ok((post_fp, snap_cfg_ver, snap_cred_ver, post_lib, post_cred))
                    })
                    .await;
                    match recheck {
                        Ok(Ok((post_fp, snap_cfg_ver, snap_cred_ver, post_lib, post_cred))) => {
                            sig.chat = post_fp;
                            pre_cfg_ver = snap_cfg_ver;
                            pre_cred_ver = snap_cred_ver;
                            version_tickets = Some((post_lib, post_cred));
                        }
                        _ => {
                            self.clear_cache_if_active(epoch, spa_rx);
                            return Err("remote_byok_config_changed_or_revoked".into());
                        }
                    }
                }
            }
        }

        let _shutdown_guard = self.spa_shutdown.lock();
        if !self.is_spa_active(epoch, spa_rx) {
            return Err("远程访问已停用".into());
        }
        let tickets_ok = version_tickets
            .as_ref()
            .is_none_or(|(lib, cred)| lib.is_current() && cred.is_current());
        if require_chat_cfg
            && self.clients_override.is_none()
            && (!tickets_ok
                || (
                    crate::model_library::library_config_version(),
                    crate::secret_tauri::secret_credential_version(),
                ) != (pre_cfg_ver, pre_cred_ver))
        {
            *self.cached.lock() = None;
            return Err("remote_byok_config_changed_or_revoked".into());
        }

        let downlink = self.downlink_for_generation(epoch, spa_rx);
        let (event_sink, turn_event_sink_factory) = self.event_sink_for_generation(epoch, spa_rx);
        let agent_control = self.agent_control_for_generation(epoch, spa_rx);

        let inbound = RemoteInbound::new(RemoteInboundDeps {
            sessions: self.sessions.clone(),
            conversations: self.conversations.clone(),
            dedup: self.dedup.clone(),
            abort_flags: self.abort_flags.clone(),
            cfg,
            clients,
            downlink,
            event_sink,
            device: DeviceInfo {
                device_id: self.device_id.clone(),
                device_name,
                app_version: env!("CARGO_PKG_VERSION").to_string(),
            },
            agent_control,
            snapshot_source: self.snapshot_source.clone(),
            sessions_source: self.sessions_source.clone(),
            shutdown: spa_rx.clone(),
            resume_max_wait: REMOTE_RESUME_MAX_WAIT,
            resume_poll: REMOTE_RESUME_POLL,
        })
        .with_shutdown_gate(self.spa_shutdown.clone())
        .with_spa_live_check(spa_live_check)
        .with_turn_event_sink_factory(turn_event_sink_factory);
        *self.cached.lock() = Some(CachedDynamicInbound {
            sig,
            inbound: inbound.clone(),
        });
        Ok(inbound)
    }
}

fn try_abort_remote_channel_turns_sync(
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &RemoteAbortFlags,
) -> bool {
    let Ok(conv_ids) = sessions
        .try_lock()
        .map(|s| s.conv_ids_for(ChannelKind::Remote.as_str()))
    else {
        return false;
    };
    if conv_ids.is_empty() {
        return true;
    }
    let Ok(flags) = abort_flags.try_lock() else {
        return false;
    };
    for conv in conv_ids {
        if let Some(flag) = flags.get(&conv) {
            let _ = flag.send_replace(true);
        }
    }
    true
}

async fn abort_remote_channel_turns(
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &RemoteAbortFlags,
) {
    let conv_ids = {
        let s = sessions.lock().await;
        s.conv_ids_for(ChannelKind::Remote.as_str())
    };
    let flags = abort_flags.lock().await;
    for conv in conv_ids {
        if let Some(flag) = flags.get(&conv) {
            let _ = flag.send_replace(true);
        }
    }
}

fn capture_credential_ticket_for_store(
    store_path: &Path,
) -> crate::secret_tauri::CredentialVersionTicket {
    #[cfg(test)]
    {
        if let Some(parent) = store_path.parent() {
            return crate::secret_tauri::capture_credential_version_ticket_at(
                &parent.join("vault-locks"),
            );
        }
    }
    let _ = store_path;
    crate::secret_tauri::capture_credential_version_ticket()
}

struct ByokRevalidateContext {
    store_path: Option<PathBuf>,
    cached: Arc<FastMutex<Option<CachedDynamicInbound>>>,
    spa_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    spa_authority: Option<kaya_core::net::proxy::SendGate>,
    session_ticket: Arc<SessionRevocationTicket>,
    #[cfg(test)]
    key_store_factory: Option<TestKeyStoreFactory>,
    #[cfg(test)]
    oauth_lookup: Option<TestOAuthLookup>,
    #[cfg(test)]
    before_first_request_hook: Option<BeforeEnsureInboundReturnHook>,
    #[cfg(test)]
    pre_send_hook: Option<PreSendHook>,
}

#[cfg(test)]
impl Default for ByokRevalidateContext {
    fn default() -> Self {
        Self {
            store_path: None,
            cached: Arc::new(FastMutex::new(None)),
            spa_guard: None,
            spa_authority: None,
            session_ticket: Arc::new(SessionRevocationTicket::always_live()),
            #[cfg(test)]
            key_store_factory: None,
            #[cfg(test)]
            oauth_lookup: None,
            #[cfg(test)]
            before_first_request_hook: None,
            #[cfg(test)]
            pre_send_hook: None,
        }
    }
}

/// SPA 远程对话客户端活体/中止前闸（#10b / C2）：
/// 包装 `Builtin` 与 `LibraryProvider` 客户端，在进入底层 `stream_chat`（及 OAuth 刷新 /
/// 令牌取用 / HTTP 请求）之前实时检查 `abort`、`session_ticket` 与 `spa_guard`。
struct SpaGuardedClient {
    inner: Arc<dyn LLMClient>,
    spa_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    session_ticket: Arc<SessionRevocationTicket>,
    #[cfg(test)]
    before_first_request_hook: Option<BeforeEnsureInboundReturnHook>,
}

#[async_trait]
impl LLMClient for SpaGuardedClient {
    fn model_history_key(&self) -> Option<&str> {
        self.inner.model_history_key()
    }

    async fn stream_chat(
        &self,
        request: kaya_core::llm::client::ChatRequest,
        abort: watch::Receiver<bool>,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            kaya_core::llm::types::StreamEvent,
                            kaya_core::llm::client::LlmError,
                        >,
                    > + Send,
            >,
        >,
        kaya_core::llm::client::LlmError,
    > {
        if *abort.borrow() {
            return Ok(crate::provider_chat::aborted_stream());
        }
        if !self.session_ticket.is_live() || self.spa_guard.as_ref().is_some_and(|g| !g()) {
            return Err(kaya_core::llm::client::LlmError::Api(
                "remote_spa_revoked".into(),
            ));
        }
        #[cfg(test)]
        if let Some(ref hook) = self.before_first_request_hook {
            hook().await;
        }
        if *abort.borrow() {
            return Ok(crate::provider_chat::aborted_stream());
        }
        if !self.session_ticket.is_live() || self.spa_guard.as_ref().is_some_and(|g| !g()) {
            return Err(kaya_core::llm::client::LlmError::Api(
                "remote_spa_revoked".into(),
            ));
        }
        self.inner.stream_chat(request, abort).await
    }
}

async fn build_turn_deps<R: Runtime>(
    app: &AppHandle<R>,
    llm: &LLMState,
    channel: &ChannelState,
    auth: &AuthState,
    chat_cfg: Option<RemoteChatConfig>,
    clients_override: Option<ClientFactory>,
    byok_ctx: ByokRevalidateContext,
) -> Result<(TurnConfig, ClientFactory), String> {
    build_turn_deps_with_seams(
        app,
        llm,
        channel,
        auth,
        chat_cfg,
        clients_override,
        byok_ctx,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn build_turn_deps_with_seams<R: Runtime>(
    app: &AppHandle<R>,
    llm: &LLMState,
    channel: &ChannelState,
    auth: &AuthState,
    chat_cfg: Option<RemoteChatConfig>,
    clients_override: Option<ClientFactory>,
    byok_ctx: ByokRevalidateContext,
    snapshot_push: Option<SnapshotPushHook>,
    credential_sentinel: Option<CredentialSentinelHook>,
) -> Result<(TurnConfig, ClientFactory), String> {
    let (model, api_key, base_url) = match &chat_cfg {
        Some(RemoteChatConfig::Builtin { model }) => (
            model.clone(),
            String::new(),
            users_base(auth.region(), auth.staging.load(Ordering::Relaxed)).to_string(),
        ),
        Some(RemoteChatConfig::Byok {
            model,
            base_url,
            api_key,
            ..
        }) => (model.clone(), api_key.clone(), base_url.clone()),
        Some(RemoteChatConfig::LibraryProvider { model, .. }) => {
            (model.clone(), String::new(), String::new())
        }
        None => (
            "remote-placeholder-model".into(),
            String::new(),
            String::new(),
        ),
    };
    let cfg = TurnConfig {
        turn_lifecycle: llm.turn_lifecycle.clone(),
        model,
        reasoning_model: None,
        thinking_enabled: false,
        api_key,
        base_url,
        locale: remote_locale(),
        scrub_level: ScrubLevel::Balanced,
        trusted_root: llm.trusted_root.clone(),
        search_cfg: Some(llm.search_config.read().clone()),
        coding_mode: channel.shared_coding_mode(),
        terminal_history: llm.terminal_history.clone(),
        terminal_writers: llm.terminal_writers.clone(),
        control_grants: llm.control_grants.clone(),
        config_edit_grants: llm.config_edit_grants.clone(),
        shared_tasks: channel.inner_shared_tasks(),
        tab_titles: channel.inner_tab_titles(),
        turn_origins: Some(channel.turn_origins()),
        env_snapshot: llm.env_snapshot.clone(),
        agent_registry: Some(llm.agent_state_registry.clone()),
        situation_fingerprints: Some(llm.situation_fingerprints.clone()),
        write_dedup: Some(llm.write_dedup.clone()),
        shared_todos: Default::default(),
        coordination: llm.coordination.clone(),
        remote_bridge: None,
        inbound_gate: None,
        remote_grant_hook: None,
        expected_conversation_id: None,
    };
    let clients: ClientFactory = match (clients_override, chat_cfg) {
        (Some(clients), _) => clients,
        (None, None) => Arc::new(|_: &TurnConfig| Arc::new(NoModelClient)),
        (None, Some(chat_cfg)) => {
            let client = resolve_remote_gateway_client(
                app,
                auth,
                chat_cfg,
                byok_ctx,
                snapshot_push,
                credential_sentinel,
            )
            .await?;
            Arc::new(move |_: &TurnConfig| client.clone())
        }
    };
    Ok((cfg, clients))
}

struct NoModelClient;

#[async_trait]
impl LLMClient for NoModelClient {
    async fn stream_chat(
        &self,
        _request: kaya_core::llm::client::ChatRequest,
        _abort: watch::Receiver<bool>,
    ) -> Result<crate::provider_chat::ProviderStream, kaya_core::llm::client::LlmError> {
        Err(kaya_core::llm::client::LlmError::Api(
            "未配置可用的远程对话模型".into(),
        ))
    }
}

/// SPA 只经本机网关访问模型；会话撤销与每跳库/凭据版本随同一路由继续核验。
async fn resolve_remote_gateway_client<R: Runtime>(
    app: &AppHandle<R>,
    auth: &AuthState,
    chat_cfg: RemoteChatConfig,
    byok_ctx: ByokRevalidateContext,
    snapshot_push: Option<SnapshotPushHook>,
    credential_sentinel: Option<CredentialSentinelHook>,
) -> Result<Arc<dyn LLMClient>, String> {
    use crate::native_gateway_chat::{self, GatewaySendChecks, NativeChatRouteSpec};
    use crate::provider_chat::ChatTarget;
    use kaya_core::gateway::consumer_capability::{ConsumerRouteCheck, NativeChatSendGate};
    use kaya_core::llm::client::LlmError;
    use kaya_core::net::proxy::{with_send_authority, ProxyScope, SendGate};

    let gateway = app
        .try_state::<crate::gateway_tauri::GatewayTauriState>()
        .ok_or_else(|| "gateway_unavailable".to_string())?;
    let spa_guard = byok_ctx.spa_guard.clone();
    let session_ticket = byok_ctx.session_ticket.clone();
    let session_check: PreSendCheck = Arc::new(move || {
        if session_ticket.is_live() && spa_guard.as_ref().is_none_or(|guard| guard()) {
            Ok(())
        } else {
            Err(LlmError::Api("remote_spa_revoked".into()))
        }
    });
    session_check().map_err(|e| e.to_string())?;
    let region = auth.region();
    let staging = auth.staging.load(Ordering::Relaxed);
    let session_authority: SendGate = Arc::new({
        let check = session_check.clone();
        move |send| {
            if check().is_err() {
                return false;
            }
            send();
            true
        }
    });
    let is_builtin = matches!(chat_cfg, RemoteChatConfig::Builtin { .. });
    let principal = Arc::new(crate::auth_tauri::ChatPrincipal::capture(auth, is_builtin).await?);
    if is_builtin {
        principal.check_builtin_environment(region, staging)?;
    }
    let spa_authority: SendGate = byok_ctx
        .spa_authority
        .clone()
        .unwrap_or_else(|| session_authority.clone());
    let account_authority: SendGate = {
        let app = app.clone();
        let principal = principal.clone();
        Arc::new(move |send| principal.with_current(&app.state(), send))
    };
    // 统一锁序：listener -> spa_shutdown.lock() -> ChatPrincipal::with_current
    // （与 native_gateway_chat.rs / gateway/server.rs 完全一致，Builtin 路径下由
    // gate.authority 持 spa_shutdown.lock()、gate.builtin.with_current 持 ChatPrincipal::with_current，
    // 避免 builtin_auth_lock 重复加锁）。在进入网关异步自愈前先捕获并校验原授权身份，恢复返回后立即复核。
    let authenticated_authority: SendGate = {
        let spa_authority = spa_authority.clone();
        let account_authority = account_authority.clone();
        Arc::new(move |send| {
            with_send_authority(Some(&spa_authority), || account_authority(send)).unwrap_or(false)
        })
    };
    if !authenticated_authority(&mut || {}) {
        return Err("remote_spa_revoked".into());
    }
    native_gateway_chat::ensure_gateway_ready_with_app(app).await?;
    if !authenticated_authority(&mut || {}) {
        return Err("remote_spa_revoked".into());
    }
    if is_builtin {
        principal.check_builtin_environment(region, staging)?;
    }
    let push_snapshot = || async {
        if !authenticated_authority(&mut || {}) {
            return Err("remote_spa_revoked".into());
        }
        let res = match &snapshot_push {
            Some(push) => push().await,
            None => crate::gateway_tauri::push_route_snapshot_for_native_async(app).await,
        };
        if !authenticated_authority(&mut || {}) {
            return Err("remote_spa_revoked".into());
        }
        res
    };

    let mut builtin_authorization = None;
    let gate_authority: Option<SendGate>;
    let mut oauth_preset = None;
    let (spec, target, refresher) = match chat_cfg {
        RemoteChatConfig::Builtin { .. } => {
            principal.check_builtin_environment(region, staging)?;
            let (refresher, authorization) = native_gateway_chat::bind_builtin_chat_for_principal(
                app,
                principal.clone(),
                kaya_core::gateway::consumer_capability::ConsumerKind::NativeKayaChat,
                Some(spa_authority.clone()),
            );
            builtin_authorization = Some(authorization);
            gate_authority = Some(spa_authority.clone());
            (
                NativeChatRouteSpec::Builtin {
                    region,
                    staging,
                    builtin_model: None,
                },
                None,
                Some(refresher),
            )
        }
        RemoteChatConfig::Byok {
            provider_id,
            model,
            base_url,
            api_key,
        } => {
            gate_authority = Some(authenticated_authority.clone());
            let target = ChatTarget {
                provider_id,
                model: model.clone(),
                base_url: base_url.clone(),
            };
            (
                NativeChatRouteSpec::LegacyByok {
                    base_url,
                    api_key,
                    model,
                },
                Some((target, false)),
                None,
            )
        }
        RemoteChatConfig::LibraryProvider { provider_id, model } => {
            gate_authority = Some(authenticated_authority.clone());
            let store_path = byok_ctx
                .store_path
                .clone()
                .unwrap_or_else(|| gateway.model_library_path());
            let (providers, library_ticket) =
                crate::provider_chat::read_library_send_authority(store_path).await?;
            if !authenticated_authority(&mut || {}) {
                return Err("remote_spa_revoked".into());
            }
            let target =
                crate::provider_chat::resolve_chat_target(&providers, &provider_id, &model)?;
            oauth_preset = providers
                .iter()
                .find(|provider| provider.id == target.provider_id)
                .and_then(|provider| provider.preset_id.clone());
            let listener = gateway.listener_send_authority()?;
            let diagnostic: SendGate = {
                let authenticated = authenticated_authority.clone();
                Arc::new(move |send| {
                    with_send_authority(Some(&listener), || authenticated(send)).unwrap_or(false)
                })
            };
            native_gateway_chat::resolve_library_route_with_recovery(
                &gateway,
                &target,
                &push_snapshot,
                || async {
                    if !authenticated_authority(&mut || {}) {
                        return Err("remote_spa_revoked".into());
                    }
                    let res = match &credential_sentinel {
                        Some(check) => {
                            check(
                                region,
                                staging,
                                provider_id.clone(),
                                model.clone(),
                                ProxyScope::Models,
                            )
                            .await
                        }
                        None => {
                            crate::provider_chat::validate_provider_chat_target_for_scope(
                                &providers,
                                &target,
                                region,
                                staging,
                                ProxyScope::Models,
                                crate::provider_auth::OAuthRefreshAuthority {
                                    library: library_ticket.clone(),
                                    send: diagnostic.clone(),
                                },
                            )
                            .await
                        }
                    };
                    if !authenticated_authority(&mut || {}) {
                        return Err("remote_spa_revoked".into());
                    }
                    res
                },
            )
            .await?;
            if !authenticated_authority(&mut || {}) {
                return Err("remote_spa_revoked".into());
            }
            (
                NativeChatRouteSpec::Library { provider_id, model },
                Some((target, true)),
                None,
            )
        }
    };
    let prepare_route = match (target, byok_ctx.store_path.clone()) {
        (Some((target, is_oauth)), Some(store_path)) => {
            let cached = byok_ctx.cached.clone();
            let invalidate: Arc<dyn Fn() + Send + Sync> = Arc::new(move || *cached.lock() = None);
            let expected_url =
                kaya_core::llm::openai_compatible::default_base_url_for(Some(&target.base_url));
            let expected_model = target.model.clone();
            let check = crate::provider_chat::build_library_send_check_factory(
                store_path,
                target,
                is_oauth,
                oauth_preset.clone(),
                region,
                staging,
                "remote_byok_config_changed_or_revoked",
                Some(invalidate.clone()),
                #[cfg(test)]
                byok_ctx.key_store_factory,
                #[cfg(test)]
                byok_ctx.oauth_lookup,
            );
            let prepare: ConsumerRouteCheck = Arc::new(move |route| {
                let actual_url =
                    kaya_core::llm::openai_compatible::default_base_url_for(Some(&route.base_url));
                if actual_url != expected_url
                    || route.model != expected_model
                    || route.oauth_bearer != is_oauth
                    || (is_oauth && route.oauth_preset_id != oauth_preset)
                {
                    invalidate();
                    return Box::pin(async {
                        Err(LlmError::Api(
                            "remote_byok_config_changed_or_revoked".into(),
                        ))
                    });
                }
                check(
                    route.api_key.clone().unwrap_or_default(),
                    is_oauth.then(|| route.extra_headers.clone()),
                )
            });
            Some(prepare)
        }
        (Some(_), None) if byok_ctx.spa_guard.is_some() => {
            return Err("remote_byok_config_changed_or_revoked".into())
        }
        _ => None,
    };
    if let (NativeChatRouteSpec::Library { provider_id, model }, Some(prepare)) =
        (&spec, &prepare_route)
    {
        let verify_snapshot = || async {
            let (route, _) = gateway.resolve_consumer_route(
                provider_id,
                model,
                kaya_core::gateway::pipeline::Protocol::OpenAiChat,
            )?;
            let rejected = |_| "remote_byok_config_changed_or_revoked".to_string();
            let ready = prepare(&route).await.map_err(rejected)?;
            (ready.check)().map_err(rejected)
        };
        if verify_snapshot().await.is_err() {
            if !authenticated_authority(&mut || {}) {
                return Err("remote_spa_revoked".into());
            }
            let push_error = native_gateway_chat::update_push_error(None, push_snapshot().await);
            if !authenticated_authority(&mut || {}) {
                return Err("remote_spa_revoked".into());
            }
            verify_snapshot()
                .await
                .map_err(|err| push_error.unwrap_or(err))?;
        }
    }
    let inner = native_gateway_chat::resolve_native_remote_gateway_client(
        &gateway,
        spec,
        refresher.clone(),
        GatewaySendChecks {
            gate: Some(Arc::new(NativeChatSendGate {
                handoff_project: None,
                authority: gate_authority,
                session: session_check.clone(),
                prepare_route,
                builtin: builtin_authorization,
            })),
            #[cfg(test)]
            before_send: byok_ctx.pre_send_hook,
        },
    )
    .await?;
    if !authenticated_authority(&mut || {}) {
        return Err("remote_spa_revoked".into());
    }
    if let Some(refresher) = refresher {
        let _ = refresher(false, None).await?;
    }
    Ok(Arc::new(SpaGuardedClient {
        inner,
        spa_guard: byok_ctx.spa_guard,
        session_ticket: byok_ctx.session_ticket,
        #[cfg(test)]
        before_first_request_hook: byok_ctx.before_first_request_hook,
    }))
}

/// 远程 turn 的 locale:系统 locale 英文 → En,其余 ZhCn(与
/// channel parse_locale 同口径;远程没有前端快照,OS 语言是最好近似)。
fn remote_locale() -> Locale {
    if crate::locale_tauri::detect_system_locale().starts_with("en") {
        Locale::En
    } else {
        Locale::ZhCn
    }
}

/// stop 的「在途 enable 避让」封装(对齐 channel stop_or_defer):
/// enable 不在途 → 持锁 stop;在途 → 登记 pending-stop 后挂等锁 task
/// 兜底(enable 锁尾也会消费)。app 透传给 stop_handle:disable 路径
/// 要为 online 对端合成 bye 转发前端(Fix-1)。
#[cfg(test)]
async fn stop_or_defer<R: Runtime>(app: &AppHandle<R>, inner: &Arc<Inner>) {
    inner.pending_stop.store(true, Ordering::SeqCst);
    if let Ok(_guard) = inner.starting.try_lock() {
        if inner.pending_stop.swap(false, Ordering::SeqCst) {
            stop_inner(inner, app).await;
        }
        return;
    }
    let inner = inner.clone();
    let app = app.clone();
    tokio::spawn(async move {
        let _guard = inner.starting.lock().await;
        if inner.pending_stop.swap(false, Ordering::SeqCst) {
            stop_inner(&inner, &app).await;
        }
    });
}

/// stop 共享实现:锁内 take runtime 条目后交给 [`stop_handle`] 落定
/// (take 即放锁,stop_handle 全程不持 runtime 锁)。
async fn stop_inner<R: Runtime>(inner: &Inner, app: &AppHandle<R>) -> bool {
    let handle = {
        let mut rt = inner.runtime.lock().await;
        let taken = rt.take();
        if let Some(ref h) = taken {
            clear_active_revoker_if_epoch(inner, h.epoch);
        }
        *inner.active_bridge.write() = None;
        taken
    };
    let Some(handle) = handle else {
        return false;
    };
    stop_handle(app, handle).await;
    true
}

/// 传输关停兜底 guard(2026-11-04,#172)。
///
/// 业务停止票与传输关停是**两件事**:业务票在显示事务里立刻关闭,传输
/// 关停要等真实回执(统一 250ms 绝对期限)之后才发。本 guard 只兜底
/// **传输**这一侧:
///
/// - 正常路径:`finish_shutdown_byes` 已发关闭 → `disarm()` 解除,不再重复;
/// - 任何非正常退出路径(future 在 await 处被 drop / cancel / panic):
///   Drop 里发一次关闭,传输 supervisor 不再存活。
///
/// watch 发送幂等,且 guard 至多发一次(`Option::take`)——「任何退出路径
/// 都发一次关闭」与「正常路径只发一次」同时成立。
struct TransportShutdownGuard {
    shutdown: Option<watch::Sender<bool>>,
}

impl TransportShutdownGuard {
    fn new(shutdown: watch::Sender<bool>) -> Self {
        Self {
            shutdown: Some(shutdown),
        }
    }

    /// 正常路径解除兜底(传输已由 finish_shutdown_byes 关闭)。
    fn disarm(&mut self) {
        self.shutdown = None;
    }
}

impl Drop for TransportShutdownGuard {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send_replace(true);
        }
    }
}

/// 句柄级落定(对齐 channel stop_handle):shutdown + watcher fanout
/// 摘除 + 定向 abort 本渠道在途 turn(sessions 里 remote: 前缀映射的
/// conv —— 共享 abort 表里的桌面 / IM 条目一概不碰)。调用方必须已在
/// runtime 锁内完成 take(stop_inner / on_remote_sub_task_exit)。
///
/// peer 侧(2026-10-16,Fix-1 + review Fix):mark_all_offline 单次锁内
/// 翻转 + 取名单,随后两条 bye 路径共用同一份名单(各恰好一次):
/// 1. 向翻转对端发**真实** `Bye{reason:"shutdown"}`(spec §3 优雅退出
///    帧)—— 必须先于 shutdown 信号发出:传输写循环尚未开始关停,
///    停止票与本机 abort 先落定,显示锁外按统一 250ms 总期限等真实写回执;
///    超时仍关停,丢帧由对端 presence/LWT 兜底。
///    2026-10-17 起走 `send_urgent` 越过 peer 有序队列(否则 bye 会排在
///    积压帧之后,而 shutdown 随即关停传输)。
///    此前这帧由 dispatch task 的 shutdown 分支经 `PeerPump::farewell`
///    发送,但 mark_all_offline 恒先落定使 online 过滤恒空,竞态必输,
///    优雅 bye 实际从不发出;farewell 已摘除,发送收进本函数。
/// 2. 向本机前端合成 bye(reason "offline")—— 本端掉线的合成 bye 原
///    只在泵的 handle_status_change(离开 Online)里做,而 disable 路径
///    上 dispatch task 的 shutdown 分支先于 supervisor 收尾的
///    Offline{reason:"shutdown"} 命中 break,泵永远等不到这次迁移;
///    不发帧则前端设备缓存停在 online、侧栏远程实例不摘除、在途远程
///    任务不标 link down,直到 app 重启。
///
/// peer显示修改、revision、emit和停止票共用显示锁；同步出站只入队，
/// 实际网络写由后台执行；所有await均在显示锁外。
struct PreparedHandleStop {
    transport_guard: TransportShutdownGuard,
    bye_acks: Vec<kaya_core::remote::peer_sender::PeerSendAck>,
    bye_deadline: tokio::time::Instant,
    sessions: Arc<Mutex<SessionMap>>,
    abort_flags: RemoteAbortFlags,
    transport_shutdown: watch::Sender<bool>,
}

fn close_and_clear_peer_display<R: Runtime>(
    app: &AppHandle<R>,
    peer: &crate::peer_tauri::PeerShared,
    self_device_id: &str,
) {
    {
        let mut streams = peer.agent_streams.lock();
        let _ = crate::peer_tauri::events::close_peer_display_locked(
            app,
            peer,
            self_device_id,
            &mut streams,
        );
    }
    crate::peer_tauri::bridge::fail_all_remaining_origins(app, peer);
    peer.clear_all();
}

fn prepare_stop_handle<R: Runtime>(
    app: &AppHandle<R>,
    handle: RemoteRuntime,
) -> PreparedHandleStop {
    let transport_guard = TransportShutdownGuard::new(handle.transport_shutdown.clone());
    handle.session_ticket.revoke();
    handle.sink_registry.unregister_sink(&handle.agent_sink);
    handle.sink_registry.unregister_sink(&handle.peer_sink_dyn);
    let revoked = revoke_spa_components(
        &handle.spa_epoch,
        &handle.spa_enabled,
        &handle.spa_shutdown,
        &handle.spa_cached,
        Some(&handle.spa_downlink_queue),
    );
    handle.spa_downlink_queue.purge_revoked(None);
    handle
        .transport
        .purge_spa_queued(Some(revoked.revoked_epoch));
    handle.relay.purge_peer_queued_all();
    handle.peer_sender.purge_peer_queued_all();
    let (bye_acks, bye_deadline) = {
        let mut streams = handle.peer_shared.agent_streams.lock();
        let flipped = crate::peer_tauri::events::close_peer_display_locked(
            app,
            &handle.peer_shared,
            &handle.peer_self_device_id,
            &mut streams,
        );
        let acks = crate::peer_tauri::events::send_shutdown_bye_to_peers(
            &handle.peer_sender,
            &flipped,
            &handle.peer_self_device_id,
        );
        // #7：在提交 Bye 帧的精确瞬间锁死 250ms 绝对截止期，不受后续 sessions/abort_flags 锁竞争拖延。
        let deadline = tokio::time::Instant::now() + crate::peer_tauri::PEER_SHUTDOWN_BYE_BUDGET;
        let _ = handle.shutdown.send_replace(true);
        if acks.is_empty() {
            // 无在线对端等待 Bye 回执时同步置位 transport_shutdown，不留给异步收尾窗口（#8）。
            let _ = handle.transport_shutdown.send_replace(true);
        }
        (acks, deadline)
    };
    PreparedHandleStop {
        transport_guard,
        bye_acks,
        bye_deadline,
        sessions: handle.sessions,
        abort_flags: handle.abort_flags,
        transport_shutdown: handle.transport_shutdown,
    }
}

async fn finish_stop_handle(mut prepared: PreparedHandleStop) {
    // #7：并发执行远程回合中止与 Bye 写回执等待，确保 sessions/abort_flags 锁竞争绝不推迟 transport_shutdown。
    let abort_fut = abort_remote_channel_turns(&prepared.sessions, &prepared.abort_flags);
    let bye_fut = crate::peer_tauri::finish_shutdown_byes_until(
        prepared.bye_acks,
        prepared.bye_deadline,
        &prepared.transport_shutdown,
    );
    tokio::join!(abort_fut, bye_fut);
    prepared.transport_guard.disarm();
}

async fn stop_handle<R: Runtime>(app: &AppHandle<R>, handle: RemoteRuntime) {
    finish_stop_handle(prepare_stop_handle(app, handle)).await;
}

/// 子 task(supervisor / dispatch / forwarder)的 panic 监督(对齐
/// channel spawn_sub_task_watchdog):这些 task 无人 await —— panic 变
/// JoinError 无人感知的话,远程「假显运行中」。判定与善后收在
/// [`on_remote_sub_task_exit`](可离线单测)。app 透传:panic 落定经
/// stop_handle 时仍要为 online 对端合成 bye(Fix-1)。
fn spawn_remote_watchdog<R: Runtime>(
    inner: &Arc<Inner>,
    app: &AppHandle<R>,
    identity_rx: watch::Receiver<bool>,
    name: &'static str,
    join: tokio::task::JoinHandle<()>,
) {
    let inner = inner.clone();
    let app = app.clone();
    tokio::spawn(async move {
        let outcome = join.await;
        on_remote_sub_task_exit(&inner, &app, &identity_rx, name, outcome).await;
    });
}

/// 子 task 退出善后(对齐 channel on_sub_task_exit):正常退出不动状态;
/// panic → 写 last_error + app_log + 落定(锁内 same_channel 身份比对
/// + take，并在starting串行锁下完成stop，旧实例的迟到收尾不误停新实例)。
async fn on_remote_sub_task_exit<R: Runtime>(
    inner: &Arc<Inner>,
    app: &AppHandle<R>,
    identity_rx: &watch::Receiver<bool>,
    name: &str,
    outcome: Result<(), tokio::task::JoinError>,
) {
    let Err(e) = outcome else {
        return; // 正常退出:终态由 transport / disable 负责
    };
    let msg = format!("remote {name} task panicked: {e}");
    eprintln!("[remote] {msg}");
    // 与enable/disable保持同一串行域；take后直到stop完成都不能让新实例启动。
    let start_guard = inner.starting.lock().await;
    let handle = {
        let mut rt = inner.runtime.lock().await;
        let still_current = rt
            .as_ref()
            .map(|h| h.shutdown_rx.same_channel(identity_rx))
            .unwrap_or(false);
        if !still_current {
            return; // 旧实例 / 已被停:不写状态、不动新实例
        }
        *inner.last_error.lock() = Some(msg.clone());
        let taken = rt.take();
        if let Some(ref h) = taken {
            clear_active_revoker_if_epoch(inner, h.epoch);
        }
        *inner.active_bridge.write() = None;
        taken
    };
    if let Some(handle) = handle {
        stop_handle(app, handle).await;
    }
    drop(start_guard);
    // app_log 不落 panic payload(可能含路径/内部状态);完整错误只在
    // last_error 供 UI。
    let _ = kaya_core::app_log::io::append_line(
        "remote",
        "warn",
        serde_json::json!({ "event": "sub_task_panic", "task": name, "is_panic": e.is_panic() }),
    )
    .await;
}

/// 一次性观测(stderr + app_log 双写:Windows GUI 构建 stderr 无人接收,
/// app_log 是唯一留痕)。无 tokio runtime 上下文(单元测试同步调用)时
/// 只留 stderr —— sink 同步纪律:日志绝不能影响主链路。
fn note_remote_warn_once(flag: &AtomicBool, stderr_msg: &str, event: &'static str, error: String) {
    if flag.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!("[remote] {stderr_msg}");
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn(async move {
            let _ = kaya_core::app_log::io::append_line(
                "remote",
                "warn",
                serde_json::json!({ "event": event, "error": error }),
            )
            .await;
        });
    }
}

// ─── 共享有界 SPA 下行前置队列与多路复用 sink（#9 / #10 / C2）─────────────

const SPA_PREQUEUE_MAX_FRAMES: usize = 512;
const SPA_PREQUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;
const SPA_CRITICAL_WARN_COOLDOWN: Duration = Duration::from_secs(5);
const SPA_RESYNC_NOTICE_TEXT: &str =
    "[remote_resync_required] 部分关键状态未能送达，请刷新同步最新状态";

/// 带 SPA 代次与发送前实时守卫的下行帧条目（#10c / #9）。
struct TaggedSpaFrame {
    frame: AppFrame,
    spa_epoch: u64,
    guard: PreSendGuard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpaP1Bucket {
    StatusUpdate,
    RunState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SpaFrameClass {
    /// P2：流式文本/思考增量（可驱逐最旧 P2，无可驱逐则丢新到并记 `p2_dropped`）。
    P2Delta,
    /// P1：非边沿 Agent 状态增量（同 `(tab_id, bucket)` 无后续边沿事件时就地合并并记 `p1_coalesced`）。
    P1AgentTelemetry { tab_id: String, bucket: SpaP1Bucket },
    /// P0：边沿 Agent 事件（阻隔同 `tab_id` 更早 P1 合并，绝不驱逐）。
    P0AgentEdge { tab_id: String },
    /// P0：其余关键帧（Ack / Error / Snapshot / AgentStatus / SessionsList / SessionRead /
    /// ChatNew / Notice / 非增量 LlmEvent，绝不驱逐）。
    P0Critical,
}

impl SpaFrameClass {
    fn is_critical(&self) -> bool {
        matches!(self, Self::P0Critical | Self::P0AgentEdge { .. })
    }
}

fn classify_spa_payload(payload: &serde_json::Value) -> SpaFrameClass {
    match payload.get("kind").and_then(|v| v.as_str()) {
        Some("event") => match payload
            .get("event")
            .and_then(|e| e.get("kind"))
            .and_then(|v| v.as_str())
        {
            Some("text_delta" | "reasoning_delta") => SpaFrameClass::P2Delta,
            _ => SpaFrameClass::P0Critical,
        },
        Some("agent_event") => {
            let tab_id = payload
                .get("tab_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            match payload.get("state").and_then(|v| v.as_str()) {
                Some("status_update") => SpaFrameClass::P1AgentTelemetry {
                    tab_id,
                    bucket: SpaP1Bucket::StatusUpdate,
                },
                Some("running" | "idle") => SpaFrameClass::P1AgentTelemetry {
                    tab_id,
                    bucket: SpaP1Bucket::RunState,
                },
                Some("waiting" | "appeared" | "exited" | "resolved") => {
                    SpaFrameClass::P0AgentEdge { tab_id }
                }
                _ => SpaFrameClass::P0Critical,
            }
        }
        _ => SpaFrameClass::P0Critical,
    }
}

fn payload_kind_label(payload: &serde_json::Value) -> String {
    let kind = payload
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    if kind == "event" {
        if let Some(ev_kind) = payload
            .get("event")
            .and_then(|e| e.get("kind"))
            .and_then(|v| v.as_str())
        {
            return format!("event:{ev_kind}");
        }
    } else if kind == "agent_event" {
        if let Some(st) = payload.get("state").and_then(|v| v.as_str()) {
            return format!("agent_event:{st}");
        }
    }
    kind.to_owned()
}

fn payload_conversation_id(payload: &serde_json::Value) -> String {
    payload
        .get("conversation_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .get("event")
                .and_then(|e| e.get("conversation_id").or_else(|| e.get("conversationId")))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_owned()
}

/// 零堆分配精确计算 `Envelope::App(frame)` 的 UTF-8 wire 序列化字节数，与 `RelayTransport` 上限同源。
fn exact_app_envelope_bytes(frame: &AppFrame) -> Option<usize> {
    #[derive(Serialize)]
    struct AppEnvelopeRef<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        v: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        target_device_id: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        from_device_id: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        from_client_id: &'a Option<String>,
        payload: &'a serde_json::Value,
    }

    struct CountingWriter(usize);
    impl std::io::Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let env = AppEnvelopeRef {
        kind: "app",
        v: frame.v,
        target_device_id: &frame.target_device_id,
        from_device_id: &frame.from_device_id,
        from_client_id: &frame.from_client_id,
        payload: &frame.payload,
    };
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, &env).ok()?;
    Some(counter.0)
}

fn build_resync_notice_frame(
    conversation_id: String,
    spa_epoch: u64,
    guard: PreSendGuard,
) -> Option<QueuedSpaItem> {
    let payload = serde_json::to_value(DownPayload::Notice(NoticePayload {
        conversation_id,
        text: SPA_RESYNC_NOTICE_TEXT.to_owned(),
    }))
    .ok()?;
    let frame = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: None,
        payload,
    };
    let byte_len = exact_app_envelope_bytes(&frame)?;
    Some(QueuedSpaItem {
        tagged: TaggedSpaFrame {
            frame,
            spa_epoch,
            guard,
        },
        class: SpaFrameClass::P0Critical,
        byte_len,
        is_resync: true,
    })
}

struct QueuedSpaItem {
    tagged: TaggedSpaFrame,
    class: SpaFrameClass,
    byte_len: usize,
    is_resync: bool,
}

#[derive(Default)]
struct SpaDownlinkQueueInner {
    items: VecDeque<QueuedSpaItem>,
    total_bytes: usize,
    /// 专用单槽紧凑 resync 信号：当主队列被 P0 占满或大帧被拒时仍能可靠向 SPA 发出同步提示。
    pending_resync: Option<QueuedSpaItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpaEnqueueOutcome {
    Enqueued,
    CoalescedP1,
    DroppedP2,
    DroppedP1,
    RejectedRevoked,
    RejectedQueueFull,
    RejectedTooLarge,
}

#[derive(Default)]
struct SpaDownlinkMetrics {
    p2_dropped: AtomicU64,
    p1_coalesced: AtomicU64,
    p1_evicted: AtomicU64,
    critical_rejected_queue_full: AtomicU64,
    critical_rejected_too_large: AtomicU64,
    critical_rejected_transport: AtomicU64,
}

/// 严守叶锁的共享有界 SPA 下行前置队列（#9）：
/// - 双重预算：`max_frames` + `max_bytes`，单帧硬上限 `MAX_FRAME_BYTES`；
/// - 三级分级策略严格保因果序：P2 驱逐最旧/丢新到、P1 在无边沿事件阻隔时就地合并、P0 绝不驱逐；
/// - 关键帧拒收（前置队列满 / 单帧超限 / 传输层 `BufferFull` 或 `FrameTooLarge`）显式落指标、
///   节流写元数据-only `app_log`、更新 `last_error` + 触发状态广播并挂载紧凑 resync `Notice`；
/// - `purge_revoked` 同步清空已撤销代次帧并归零字节计数。
struct SpaDownlinkQueue {
    inner: FastMutex<SpaDownlinkQueueInner>,
    notify: tokio::sync::Notify,
    max_frames: usize,
    max_bytes: usize,
    metrics: SpaDownlinkMetrics,
    last_error: Option<Arc<FastMutex<Option<String>>>>,
    status_emit_tx: Option<mpsc::Sender<()>>,
    last_warn_at: FastMutex<Option<Instant>>,
}

impl SpaDownlinkQueue {
    #[cfg(test)]
    fn new(max_frames: usize, max_bytes: usize) -> Self {
        Self::new_with_observability(max_frames, max_bytes, None, None)
    }

    fn new_with_observability(
        max_frames: usize,
        max_bytes: usize,
        last_error: Option<Arc<FastMutex<Option<String>>>>,
        status_emit_tx: Option<mpsc::Sender<()>>,
    ) -> Self {
        Self {
            inner: FastMutex::new(SpaDownlinkQueueInner::default()),
            notify: tokio::sync::Notify::new(),
            max_frames,
            max_bytes,
            metrics: SpaDownlinkMetrics::default(),
            last_error,
            status_emit_tx,
            last_warn_at: FastMutex::new(None),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().items.len()
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.inner.lock().total_bytes
    }

    #[cfg(test)]
    fn p2_dropped(&self) -> u64 {
        self.metrics.p2_dropped.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn p1_coalesced(&self) -> u64 {
        self.metrics.p1_coalesced.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn p1_evicted(&self) -> u64 {
        self.metrics.p1_evicted.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn critical_rejected_queue_full(&self) -> u64 {
        self.metrics
            .critical_rejected_queue_full
            .load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn critical_rejected_too_large(&self) -> u64 {
        self.metrics
            .critical_rejected_too_large
            .load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn critical_rejected_transport(&self) -> u64 {
        self.metrics
            .critical_rejected_transport
            .load(Ordering::Relaxed)
    }

    fn report_critical_rejection(
        &self,
        reason: &'static str,
        frame_kind: String,
        detail: String,
        queue_len: usize,
        queue_bytes: usize,
    ) {
        if let Some(ref slot) = self.last_error {
            *slot.lock() = Some(detail.clone());
        }
        if let Some(ref tx) = self.status_emit_tx {
            let _ = tx.try_send(());
        }
        let should_log = {
            let mut last = self.last_warn_at.lock();
            let now = Instant::now();
            if last.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= SPA_CRITICAL_WARN_COOLDOWN
            }) {
                *last = Some(now);
                true
            } else {
                false
            }
        };
        if should_log {
            eprintln!("[remote] spa_downlink_critical_rejected ({reason}, kind={frame_kind})");
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = kaya_core::app_log::io::append_line(
                        "remote",
                        "warn",
                        serde_json::json!({
                            "event": "spa_downlink_critical_rejected",
                            "reason": reason,
                            "frame_kind": frame_kind,
                            "queue_len": queue_len,
                            "queue_bytes": queue_bytes,
                        }),
                    )
                    .await;
                });
            }
        }
    }

    fn evict_p2_for_budget(
        g: &mut SpaDownlinkQueueInner,
        need_frames: usize,
        need_bytes: usize,
        max_frames: usize,
        max_bytes: usize,
        metrics: &SpaDownlinkMetrics,
    ) -> bool {
        while g.items.len() + need_frames > max_frames || g.total_bytes + need_bytes > max_bytes {
            let Some(pos) = g
                .items
                .iter()
                .position(|item| matches!(item.class, SpaFrameClass::P2Delta))
            else {
                return false;
            };
            if let Some(evicted) = g.items.remove(pos) {
                g.total_bytes = g.total_bytes.saturating_sub(evicted.byte_len);
                metrics.p2_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        true
    }

    /// 供 P0 关键帧使用：优先驱逐最旧 `P2Delta`，若预算仍不足则按 FIFO 驱逐最旧
    /// `P1AgentTelemetry`（绝不驱逐已有 P0，且在预检确认驱逐全部 P1 后仍无法腾出预算时不无谓破坏 P1）。
    fn evict_p2_then_p1_for_budget(
        g: &mut SpaDownlinkQueueInner,
        need_frames: usize,
        need_bytes: usize,
        max_frames: usize,
        max_bytes: usize,
        metrics: &SpaDownlinkMetrics,
    ) -> bool {
        if Self::evict_p2_for_budget(g, need_frames, need_bytes, max_frames, max_bytes, metrics) {
            return true;
        }
        // 预检：只保留 P0 时是否满足预算；若连纯 P0 都放不下则不误删现有 P1。
        let (p0_frames, p0_bytes) = g.items.iter().fold((0usize, 0usize), |(f, b), item| {
            if item.class.is_critical() {
                (f + 1, b.saturating_add(item.byte_len))
            } else {
                (f, b)
            }
        });
        if p0_frames + need_frames > max_frames || p0_bytes + need_bytes > max_bytes {
            return false;
        }
        while g.items.len() + need_frames > max_frames || g.total_bytes + need_bytes > max_bytes {
            let Some(pos) = g
                .items
                .iter()
                .position(|item| matches!(item.class, SpaFrameClass::P1AgentTelemetry { .. }))
            else {
                return false;
            };
            if let Some(evicted) = g.items.remove(pos) {
                g.total_bytes = g.total_bytes.saturating_sub(evicted.byte_len);
                metrics.p1_evicted.fetch_add(1, Ordering::Relaxed);
            }
        }
        true
    }

    fn push(&self, frame: AppFrame, spa_epoch: u64, guard: PreSendGuard) -> SpaEnqueueOutcome {
        if !guard() {
            return SpaEnqueueOutcome::RejectedRevoked;
        }
        let class = classify_spa_payload(&frame.payload);
        let Some(byte_len) = exact_app_envelope_bytes(&frame) else {
            return SpaEnqueueOutcome::RejectedTooLarge;
        };

        if byte_len > MAX_FRAME_BYTES {
            if matches!(class, SpaFrameClass::P2Delta) {
                self.metrics.p2_dropped.fetch_add(1, Ordering::Relaxed);
                return SpaEnqueueOutcome::DroppedP2;
            }
            if matches!(class, SpaFrameClass::P1AgentTelemetry { .. }) {
                return SpaEnqueueOutcome::DroppedP1;
            }
            let frame_kind = payload_kind_label(&frame.payload);
            let conv_id = payload_conversation_id(&frame.payload);
            self.metrics
                .critical_rejected_too_large
                .fetch_add(1, Ordering::Relaxed);
            let (q_len, q_bytes) = {
                let mut g = self.inner.lock();
                if guard() {
                    if let Some(resync) = build_resync_notice_frame(conv_id, spa_epoch, guard) {
                        g.pending_resync = Some(resync);
                    }
                }
                (g.items.len(), g.total_bytes)
            };
            self.notify.notify_one();
            self.report_critical_rejection(
                "frame_too_large",
                frame_kind,
                format!("SPA 关键帧超协议上限({byte_len} > {MAX_FRAME_BYTES} 字节),已触发 resync"),
                q_len,
                q_bytes,
            );
            return SpaEnqueueOutcome::RejectedTooLarge;
        }

        let item = QueuedSpaItem {
            tagged: TaggedSpaFrame {
                frame,
                spa_epoch,
                guard: guard.clone(),
            },
            class: class.clone(),
            byte_len,
            is_resync: false,
        };

        let mut critical_full_report: Option<(String, usize, usize)> = None;
        let outcome = {
            let mut g = self.inner.lock();
            if !guard() {
                return SpaEnqueueOutcome::RejectedRevoked;
            }
            match &class {
                SpaFrameClass::P2Delta => {
                    if self.max_frames == 0 || byte_len > self.max_bytes {
                        self.metrics.p2_dropped.fetch_add(1, Ordering::Relaxed);
                        SpaEnqueueOutcome::DroppedP2
                    } else if Self::evict_p2_for_budget(
                        &mut g,
                        1,
                        byte_len,
                        self.max_frames,
                        self.max_bytes,
                        &self.metrics,
                    ) {
                        g.total_bytes = g.total_bytes.saturating_add(byte_len);
                        g.items.push_back(item);
                        SpaEnqueueOutcome::Enqueued
                    } else {
                        self.metrics.p2_dropped.fetch_add(1, Ordering::Relaxed);
                        SpaEnqueueOutcome::DroppedP2
                    }
                }
                SpaFrameClass::P1AgentTelemetry { tab_id, bucket } => {
                    // 从队尾向前扫描：仅当该 tab_id 之后没有任何 P0 边沿事件时才允许同 `(tab_id, bucket)` 就地合并。
                    let mut coalesce_idx: Option<usize> = None;
                    for idx in (0..g.items.len()).rev() {
                        match &g.items[idx].class {
                            SpaFrameClass::P0AgentEdge { tab_id: edge_tab }
                                if edge_tab == tab_id =>
                            {
                                break;
                            }
                            SpaFrameClass::P1AgentTelemetry {
                                tab_id: t,
                                bucket: b,
                            } if t == tab_id
                                && b == bucket
                                && g.items[idx].tagged.spa_epoch == spa_epoch =>
                            {
                                coalesce_idx = Some(idx);
                                break;
                            }
                            _ => {}
                        }
                    }

                    if let Some(mut idx) = coalesce_idx {
                        let old_len = g.items[idx].byte_len;
                        let delta = byte_len.saturating_sub(old_len);
                        let mut fits =
                            g.total_bytes.saturating_sub(old_len) + byte_len <= self.max_bytes;
                        while !fits {
                            let Some(p2_pos) = g
                                .items
                                .iter()
                                .position(|it| matches!(it.class, SpaFrameClass::P2Delta))
                            else {
                                break;
                            };
                            if let Some(evicted) = g.items.remove(p2_pos) {
                                g.total_bytes = g.total_bytes.saturating_sub(evicted.byte_len);
                                self.metrics.p2_dropped.fetch_add(1, Ordering::Relaxed);
                                if p2_pos < idx {
                                    idx -= 1;
                                }
                            }
                            fits =
                                g.total_bytes.saturating_sub(old_len) + byte_len <= self.max_bytes;
                        }
                        let _ = delta;
                        if fits {
                            g.total_bytes = g
                                .total_bytes
                                .saturating_sub(old_len)
                                .saturating_add(byte_len);
                            g.items[idx] = item;
                            self.metrics.p1_coalesced.fetch_add(1, Ordering::Relaxed);
                            SpaEnqueueOutcome::CoalescedP1
                        } else {
                            SpaEnqueueOutcome::DroppedP1
                        }
                    } else if self.max_frames > 0
                        && byte_len <= self.max_bytes
                        && Self::evict_p2_for_budget(
                            &mut g,
                            1,
                            byte_len,
                            self.max_frames,
                            self.max_bytes,
                            &self.metrics,
                        )
                    {
                        g.total_bytes = g.total_bytes.saturating_add(byte_len);
                        g.items.push_back(item);
                        SpaEnqueueOutcome::Enqueued
                    } else {
                        SpaEnqueueOutcome::DroppedP1
                    }
                }
                SpaFrameClass::P0AgentEdge { .. } | SpaFrameClass::P0Critical => {
                    let has_room = self.max_frames > 0
                        && byte_len <= self.max_bytes
                        && Self::evict_p2_then_p1_for_budget(
                            &mut g,
                            1,
                            byte_len,
                            self.max_frames,
                            self.max_bytes,
                            &self.metrics,
                        );
                    if has_room {
                        g.total_bytes = g.total_bytes.saturating_add(byte_len);
                        g.items.push_back(item);
                        SpaEnqueueOutcome::Enqueued
                    } else {
                        // P0 绝不驱逐已有 P0：记录拒收指标 + 挂入单槽紧凑 resync 信号。
                        let frame_kind = payload_kind_label(&item.tagged.frame.payload);
                        let conv_id = payload_conversation_id(&item.tagged.frame.payload);
                        self.metrics
                            .critical_rejected_queue_full
                            .fetch_add(1, Ordering::Relaxed);
                        if let Some(resync) = build_resync_notice_frame(conv_id, spa_epoch, guard) {
                            g.pending_resync = Some(resync);
                        }
                        critical_full_report = Some((frame_kind, g.items.len(), g.total_bytes));
                        SpaEnqueueOutcome::RejectedQueueFull
                    }
                }
            }
        };

        if matches!(
            outcome,
            SpaEnqueueOutcome::Enqueued
                | SpaEnqueueOutcome::CoalescedP1
                | SpaEnqueueOutcome::RejectedQueueFull
        ) {
            self.notify.notify_one();
        }
        if let Some((frame_kind, q_len, q_bytes)) = critical_full_report {
            self.report_critical_rejection(
                "prequeue_full",
                frame_kind,
                format!(
                    "SPA 下行前置队列已满({q_len}/{} 帧, {q_bytes}/{} 字节),关键帧被拒并已触发 resync",
                    self.max_frames, self.max_bytes
                ),
                q_len,
                q_bytes,
            );
        }
        outcome
    }

    /// 同步清空已撤销代次（`Some(m)` 表示 `epoch <= m`，`None` 表示全部）的排队帧与 resync 槽并归零字节计数。
    fn purge_revoked(&self, max_epoch: Option<u64>) -> usize {
        let mut g = self.inner.lock();
        let mut removed = 0usize;
        if let Some(m) = max_epoch {
            let mut idx = 0;
            while idx < g.items.len() {
                if g.items[idx].tagged.spa_epoch <= m {
                    if let Some(evicted) = g.items.remove(idx) {
                        g.total_bytes = g.total_bytes.saturating_sub(evicted.byte_len);
                        removed += 1;
                    }
                } else {
                    idx += 1;
                }
            }
            if g.pending_resync
                .as_ref()
                .is_some_and(|r| r.tagged.spa_epoch <= m)
            {
                g.pending_resync = None;
                removed += 1;
            }
        } else {
            removed += g.items.len();
            g.items.clear();
            g.total_bytes = 0;
            if g.pending_resync.take().is_some() {
                removed += 1;
            }
        }
        removed
    }

    fn pop_next_item(&self) -> Option<QueuedSpaItem> {
        let mut g = self.inner.lock();
        if let Some(item) = g.items.pop_front() {
            g.total_bytes = g.total_bytes.saturating_sub(item.byte_len);
            return Some(item);
        }
        g.pending_resync.take()
    }

    /// 传输层持续 `BufferFull` 时把尚未送出的 resync `Notice` 重新放回单槽保留，待短暂退避后重试（#9）。
    fn requeue_pending_resync(&self, resync: QueuedSpaItem) -> bool {
        if !(resync.tagged.guard)() {
            return false;
        }
        let mut g = self.inner.lock();
        if !(resync.tagged.guard)() {
            return false;
        }
        if g.pending_resync.is_none() {
            g.pending_resync = Some(resync);
        }
        true
    }

    async fn pop_or_shutdown(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        session_ticket: &SessionRevocationTicket,
        ticket_rx: &mut watch::Receiver<bool>,
    ) -> Option<QueuedSpaItem> {
        loop {
            if *shutdown.borrow() || !session_ticket.is_live() {
                return None;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.pop_next_item() {
                return Some(item);
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return None;
                    }
                }
                _ = ticket_rx.changed() => {
                    if !session_ticket.is_live() {
                        return None;
                    }
                }
                _ = notified => {}
            }
        }
    }

    fn record_transport_critical_reject(
        &self,
        item: &QueuedSpaItem,
        reason: &'static str,
        detail: String,
    ) -> Option<QueuedSpaItem> {
        if item.is_resync || !item.class.is_critical() {
            return None;
        }
        self.metrics
            .critical_rejected_transport
            .fetch_add(1, Ordering::Relaxed);
        let (q_len, q_bytes) = {
            let g = self.inner.lock();
            (g.items.len(), g.total_bytes)
        };
        let frame_kind = payload_kind_label(&item.tagged.frame.payload);
        let conv_id = payload_conversation_id(&item.tagged.frame.payload);
        self.report_critical_rejection(reason, frame_kind, detail, q_len, q_bytes);
        if (item.tagged.guard)() {
            build_resync_notice_frame(conv_id, item.tagged.spa_epoch, item.tagged.guard.clone())
        } else {
            None
        }
    }

    #[cfg(test)]
    fn try_pop(&self) -> Option<TaggedSpaFrame> {
        self.pop_next_item().map(|item| item.tagged)
    }

    #[cfg(test)]
    async fn recv_for_test(&self) -> TaggedSpaFrame {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.pop_next_item() {
                return item.tagged;
            }
            notified.await;
        }
    }
}

const SPA_RESYNC_BACKOFF_MIN: Duration = Duration::from_millis(10);
const SPA_RESYNC_BACKOFF_MAX: Duration = Duration::from_millis(100);
const SPA_RESYNC_MAX_BUFFER_FULL_RETRIES: u32 = 50;

async fn sleep_spa_resync_backoff(
    attempt: u32,
    shutdown: &mut watch::Receiver<bool>,
    session_ticket: &SessionRevocationTicket,
    ticket_rx: &mut watch::Receiver<bool>,
) -> bool {
    if *shutdown.borrow() || !session_ticket.is_live() {
        return false;
    }
    let shift = attempt.saturating_sub(1).min(4);
    let delay = (SPA_RESYNC_BACKOFF_MIN * (1u32 << shift)).min(SPA_RESYNC_BACKOFF_MAX);
    tokio::select! {
        biased;
        _ = shutdown.changed() => !*shutdown.borrow(),
        _ = ticket_rx.changed() => session_ticket.is_live(),
        _ = tokio::time::sleep(delay) => !*shutdown.borrow() && session_ticket.is_live(),
    }
}

fn spawn_tagged_spa_forwarder(
    transport: Arc<dyn RemoteTransport>,
    queue: Arc<SpaDownlinkQueue>,
    mut shutdown: watch::Receiver<bool>,
    session_ticket: Arc<SessionRevocationTicket>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticket_rx = session_ticket.subscribe();
        let mut resync_buffer_full_retries: u32 = 0;
        loop {
            let Some(item) = queue
                .pop_or_shutdown(&mut shutdown, &session_ticket, &mut ticket_rx)
                .await
            else {
                return;
            };
            if *shutdown.borrow() || !session_ticket.is_live() {
                return;
            }
            if !(item.tagged.guard)() {
                continue;
            }
            let meta = OutboundFrameMeta {
                spa_epoch: Some(item.tagged.spa_epoch),
                ..Default::default()
            };
            match transport
                .send_checked(
                    item.tagged.frame.clone(),
                    meta,
                    Some(item.tagged.guard.clone()),
                )
                .await
            {
                Ok(()) => {
                    resync_buffer_full_retries = 0;
                }
                Err(RemoteError::Closed(msg)) if msg == "pre_send_guard_rejected" => {
                    // 单帧因旧 SPA 代次撤销被拒：保持 forwarder 运行以便后续新 SPA 代次继续复用。
                    continue;
                }
                Err(RemoteError::Closed(_)) => {
                    return;
                }
                Err(RemoteError::BufferFull) => {
                    if item.is_resync {
                        if resync_buffer_full_retries < SPA_RESYNC_MAX_BUFFER_FULL_RETRIES
                            && queue.requeue_pending_resync(item)
                        {
                            resync_buffer_full_retries += 1;
                            if !sleep_spa_resync_backoff(
                                resync_buffer_full_retries,
                                &mut shutdown,
                                &session_ticket,
                                &mut ticket_rx,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    } else if let Some(resync) = queue.record_transport_critical_reject(
                        &item,
                        "transport_buffer_full",
                        "SPA 关键帧被传输层出站缓冲拒收(BufferFull),已尝试下发 resync".into(),
                    ) {
                        let resync_meta = OutboundFrameMeta {
                            spa_epoch: Some(resync.tagged.spa_epoch),
                            ..Default::default()
                        };
                        match transport
                            .send_checked(
                                resync.tagged.frame.clone(),
                                resync_meta,
                                Some(resync.tagged.guard.clone()),
                            )
                            .await
                        {
                            Ok(()) => {
                                resync_buffer_full_retries = 0;
                            }
                            Err(RemoteError::BufferFull) => {
                                if resync_buffer_full_retries < SPA_RESYNC_MAX_BUFFER_FULL_RETRIES
                                    && queue.requeue_pending_resync(resync)
                                {
                                    resync_buffer_full_retries += 1;
                                    if !sleep_spa_resync_backoff(
                                        resync_buffer_full_retries,
                                        &mut shutdown,
                                        &session_ticket,
                                        &mut ticket_rx,
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                }
                            }
                            Err(RemoteError::Closed(msg)) if msg == "pre_send_guard_rejected" => {}
                            Err(RemoteError::Closed(_)) => return,
                            Err(RemoteError::FrameTooLarge { .. }) => {}
                        }
                    }
                }
                Err(RemoteError::FrameTooLarge { actual, max }) => {
                    if let Some(resync) = queue.record_transport_critical_reject(
                        &item,
                        "transport_frame_too_large",
                        format!(
                            "SPA 关键帧超传输层帧上限({actual} > {max} 字节),已尝试下发 resync"
                        ),
                    ) {
                        let resync_meta = OutboundFrameMeta {
                            spa_epoch: Some(resync.tagged.spa_epoch),
                            ..Default::default()
                        };
                        match transport
                            .send_checked(
                                resync.tagged.frame.clone(),
                                resync_meta,
                                Some(resync.tagged.guard.clone()),
                            )
                            .await
                        {
                            Ok(()) => {
                                resync_buffer_full_retries = 0;
                            }
                            Err(RemoteError::BufferFull) => {
                                if resync_buffer_full_retries < SPA_RESYNC_MAX_BUFFER_FULL_RETRIES
                                    && queue.requeue_pending_resync(resync)
                                {
                                    resync_buffer_full_retries += 1;
                                    if !sleep_spa_resync_backoff(
                                        resync_buffer_full_retries,
                                        &mut shutdown,
                                        &session_ticket,
                                        &mut ticket_rx,
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                }
                            }
                            Err(RemoteError::Closed(msg)) if msg == "pre_send_guard_rejected" => {}
                            Err(RemoteError::Closed(_)) => return,
                            Err(RemoteError::FrameTooLarge { .. }) => {}
                        }
                    }
                }
            }
        }
    })
}

enum QueueDownlinkBinding {
    /// 绑定到具体 SPA 代次（供 `RemoteInbound` 及入站分发回复使用）。
    Generation {
        captured_epoch: u64,
        guard: PreSendGuard,
    },
    /// 每次发送时在 `spa_shutdown.lock()` 下实时捕获当前 SPA 代次（供跨代驻留的 `RemoteAgentSink` 使用）。
    Dynamic {
        spa_enabled: Arc<AtomicBool>,
        spa_epoch: Arc<AtomicU64>,
        spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
        shutdown: watch::Receiver<bool>,
        session_ticket: Arc<SessionRevocationTicket>,
    },
}

/// RemoteDownlink 的有界实现（#9 / C2）：同步非阻塞投递至共享 `SpaDownlinkQueue`，
/// ack / error / snapshot / agent_event / notice / LLM event 全通道共享同一预算与撤销围栏。
struct QueueDownlink {
    queue: Arc<SpaDownlinkQueue>,
    binding: QueueDownlinkBinding,
}

impl QueueDownlink {
    #[allow(clippy::too_many_arguments)]
    fn for_generation(
        queue: Arc<SpaDownlinkQueue>,
        captured_epoch: u64,
        spa_rx: watch::Receiver<bool>,
        spa_enabled: Arc<AtomicBool>,
        spa_epoch: Arc<AtomicU64>,
        shutdown: watch::Receiver<bool>,
        session_ticket: Arc<SessionRevocationTicket>,
    ) -> Self {
        let guard: PreSendGuard = Arc::new(move || {
            session_ticket.is_live()
                && !*shutdown.borrow()
                && !*spa_rx.borrow()
                && spa_enabled.load(Ordering::Acquire)
                && spa_epoch.load(Ordering::Acquire) == captured_epoch
        });
        Self {
            queue,
            binding: QueueDownlinkBinding::Generation {
                captured_epoch,
                guard,
            },
        }
    }

    fn dynamic(
        queue: Arc<SpaDownlinkQueue>,
        spa_enabled: Arc<AtomicBool>,
        spa_epoch: Arc<AtomicU64>,
        spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
        shutdown: watch::Receiver<bool>,
        session_ticket: Arc<SessionRevocationTicket>,
    ) -> Self {
        Self {
            queue,
            binding: QueueDownlinkBinding::Dynamic {
                spa_enabled,
                spa_epoch,
                spa_shutdown,
                shutdown,
                session_ticket,
            },
        }
    }
}

impl RemoteDownlink for QueueDownlink {
    fn send_frame(&self, payload: serde_json::Value) {
        let (captured_epoch, guard): (u64, PreSendGuard) = match &self.binding {
            QueueDownlinkBinding::Generation {
                captured_epoch,
                guard,
            } => {
                if !guard() {
                    return;
                }
                (*captured_epoch, guard.clone())
            }
            QueueDownlinkBinding::Dynamic {
                spa_enabled,
                spa_epoch,
                spa_shutdown,
                shutdown,
                session_ticket,
            } => {
                if *shutdown.borrow() || !session_ticket.is_live() {
                    return;
                }
                let (epoch, spa_rx) = {
                    let tx = spa_shutdown.lock();
                    if !session_ticket.is_live() || !spa_enabled.load(Ordering::Acquire) {
                        return;
                    }
                    let epoch = spa_epoch.load(Ordering::Acquire);
                    let rx = tx.subscribe();
                    if *rx.borrow() {
                        return;
                    }
                    (epoch, rx)
                };
                let shutdown_g = shutdown.clone();
                let spa_enabled_g = spa_enabled.clone();
                let spa_epoch_g = spa_epoch.clone();
                let ticket_g = session_ticket.clone();
                let guard: PreSendGuard = Arc::new(move || {
                    ticket_g.is_live()
                        && !*shutdown_g.borrow()
                        && !*spa_rx.borrow()
                        && spa_enabled_g.load(Ordering::Acquire)
                        && spa_epoch_g.load(Ordering::Acquire) == epoch
                });
                (epoch, guard)
            }
        };
        // device → relay 的 app 帧不带路由字段(规格 §6.1:relay 广播给
        // 房间内全部 client);from_* 由 relay 回补,kaya 侧恒 None。
        let frame = AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload,
        };
        let _ = self.queue.push(frame, captured_epoch, guard);
    }
}

const MAX_FINISHED_TURN_IDS: usize = 512;

#[derive(Default)]
struct MultiplexActiveState {
    untagged: HashMap<String, u64>,
    by_turn_id: HashMap<(String, String), u64>,
    finished_turns: HashSet<(String, String)>,
    finished_order: VecDeque<(String, String)>,
}

impl MultiplexActiveState {
    fn mark_finished(&mut self, key: (String, String)) {
        if self.finished_turns.insert(key.clone()) {
            self.finished_order.push_back(key);
            while self.finished_order.len() > MAX_FINISHED_TURN_IDS {
                if let Some(evicted) = self.finished_order.pop_front() {
                    self.finished_turns.remove(&evicted);
                }
            }
        }
    }

    fn clear(&mut self) {
        self.untagged.clear();
        self.by_turn_id.clear();
        self.finished_turns.clear();
        self.finished_order.clear();
    }
}

struct ScopedTurnState {
    generation: Option<(String, u64)>,
    finished: bool,
}

/// 单回合不可变代次 sink（#13 / P1 #2 / #10）：
/// 每个 `RemoteInbound::run_chat` 回合由 `RemoteTurnMultiplexSink::for_turn`
/// 分配独立实例，将本回合永久钉死在 `UserMessageCommitted` 分配的 `(conv, gen)`
/// 上，且持 `state` 锁跨越同步入队 `SpaDownlinkQueue`，杜绝同回合 `ChatFinished`
/// 反超先发出的 `TextDelta` / `ToolCallCompleted`。
struct ScopedRemoteTurnSink {
    parent: Arc<RemoteTurnMultiplexSink>,
    state: FastMutex<ScopedTurnState>,
    #[cfg(test)]
    before_enqueue_hook: Option<Arc<dyn Fn(&LlmEvent) + Send + Sync>>,
}

impl LlmEventSink for ScopedRemoteTurnSink {
    fn emit(&self, event: LlmEvent) {
        if !self.parent.is_live() {
            let mut state = self.state.lock();
            state.finished = true;
            state.generation = None;
            return;
        }
        let conv = event_conversation_id(&event).to_string();
        // #10 严格锁序（无环、零 .await）：state -> GenerationRegistry -> SpaDownlinkQueue。
        // 锁必须覆盖到同步入队完成后才释放，确保终局事件绝不可反超早先解析代次的正文/工具事件。
        let mut state = self.state.lock();
        if !self.parent.is_live() {
            state.finished = true;
            state.generation = None;
            return;
        }
        if state.finished {
            return;
        }
        let generation = match &event {
            LlmEvent::UserMessageCommitted { .. } => match &state.generation {
                None => {
                    let g = self.parent.generations.begin_turn(&conv);
                    state.generation = Some((conv.clone(), g));
                    Some(g)
                }
                Some((pinned_conv, g)) if pinned_conv == &conv => Some(*g),
                Some(_) => return,
            },
            LlmEvent::ChatFinished { .. } => {
                state.finished = true;
                match state.generation.take() {
                    Some((pinned_conv, g)) if pinned_conv == conv => Some(g),
                    _ => None,
                }
            }
            _ => match &state.generation {
                Some((pinned_conv, g)) if pinned_conv == &conv => Some(*g),
                _ => None,
            },
        };
        #[cfg(test)]
        if let Some(ref hook) = self.before_enqueue_hook {
            hook(&event);
        }
        self.parent
            .emit_with_generation_locked(conv, generation, event);
        drop(state);
    }
}

/// 远程入站 turn 的事件多路复用 sink(1-D, #13b / #9 / #10 / C2)。
///
/// 每个 SPA 代次在 `DynamicRemoteInbound::ensure_inbound_inner` 构造独立实例，
/// 永久钉死 `(captured_epoch, spa_rx, session_ticket)`；同时共享进程级 `GenerationRegistry`
/// 以维持 per-conv `generation` 全局单调。旧代次或旧会话停用后永久失效。
struct RemoteTurnMultiplexSink {
    queue: Arc<SpaDownlinkQueue>,
    generations: Arc<GenerationRegistry>,
    captured_epoch: u64,
    spa_rx: watch::Receiver<bool>,
    spa_enabled: Arc<AtomicBool>,
    spa_epoch: Arc<AtomicU64>,
    shutdown: watch::Receiver<bool>,
    session_ticket: Arc<SessionRevocationTicket>,
    guard: PreSendGuard,
    active: FastMutex<MultiplexActiveState>,
    gen0_skipped_logged: AtomicBool,
}

impl RemoteTurnMultiplexSink {
    #[allow(clippy::too_many_arguments)]
    fn new(
        queue: Arc<SpaDownlinkQueue>,
        generations: Arc<GenerationRegistry>,
        captured_epoch: u64,
        spa_rx: watch::Receiver<bool>,
        spa_enabled: Arc<AtomicBool>,
        spa_epoch: Arc<AtomicU64>,
        shutdown: watch::Receiver<bool>,
        session_ticket: Arc<SessionRevocationTicket>,
    ) -> Arc<Self> {
        let guard: PreSendGuard = {
            let shutdown_g = shutdown.clone();
            let spa_rx_g = spa_rx.clone();
            let spa_enabled_g = spa_enabled.clone();
            let spa_epoch_g = spa_epoch.clone();
            let ticket_g = session_ticket.clone();
            Arc::new(move || {
                ticket_g.is_live()
                    && !*shutdown_g.borrow()
                    && !*spa_rx_g.borrow()
                    && spa_enabled_g.load(Ordering::Acquire)
                    && spa_epoch_g.load(Ordering::Acquire) == captured_epoch
            })
        };
        Arc::new(Self {
            queue,
            generations,
            captured_epoch,
            spa_rx,
            spa_enabled,
            spa_epoch,
            shutdown,
            session_ticket,
            guard,
            active: FastMutex::new(MultiplexActiveState::default()),
            gen0_skipped_logged: AtomicBool::new(false),
        })
    }

    fn for_turn(self: &Arc<Self>) -> Arc<dyn LlmEventSink> {
        Arc::new(ScopedRemoteTurnSink {
            parent: Arc::clone(self),
            state: FastMutex::new(ScopedTurnState {
                generation: None,
                finished: false,
            }),
            #[cfg(test)]
            before_enqueue_hook: None,
        })
    }

    #[cfg(test)]
    fn for_turn_with_hook(
        self: &Arc<Self>,
        hook: Arc<dyn Fn(&LlmEvent) + Send + Sync>,
    ) -> Arc<ScopedRemoteTurnSink> {
        Arc::new(ScopedRemoteTurnSink {
            parent: Arc::clone(self),
            state: FastMutex::new(ScopedTurnState {
                generation: None,
                finished: false,
            }),
            before_enqueue_hook: Some(hook),
        })
    }

    fn is_live(&self) -> bool {
        self.session_ticket.is_live()
            && !*self.shutdown.borrow()
            && !*self.spa_rx.borrow()
            && self.spa_enabled.load(Ordering::Acquire)
            && self.spa_epoch.load(Ordering::Acquire) == self.captured_epoch
    }

    fn emit_with_generation_locked(&self, conv: String, generation: Option<u64>, event: LlmEvent) {
        if !self.is_live() || matches!(event, LlmEvent::CodexTurnPhase { .. }) {
            return;
        }
        // generation=0 是保留初始态(协议注释即契约):未登记过 turn 的
        // 事件帧 SPA 无法做代次归属,丢帧 + 一次性留痕,绝不回退发
        // gen-0(2026-09-15 review I3)。
        let Some(generation) = generation else {
            note_remote_warn_once(
                &self.gen0_skipped_logged,
                "multiplex 事件无有效代次(尚无 turn),帧已丢弃",
                "multiplex_gen0_frame_skipped",
                format!("conversation {conv} 尚无登记 turn,事件帧被丢弃"),
            );
            return;
        };
        let payload = DownPayload::Event(EventPayload {
            conversation_id: conv,
            generation,
            event,
        });
        // 结构性不可达(LlmEvent 全字段可序列化);防御:静默丢帧,
        // 绝不在 agent loop 同步路径 panic(sink 纪律)。
        let Ok(value) = serde_json::to_value(&payload) else {
            return;
        };
        if !self.is_live() {
            return;
        }
        let frame = AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload: value,
        };
        let _ = self
            .queue
            .push(frame, self.captured_epoch, self.guard.clone());
    }
}

impl LlmEventSink for RemoteTurnMultiplexSink {
    fn emit(&self, event: LlmEvent) {
        if !self.is_live() {
            self.active.lock().clear();
            return;
        }
        let conv = event_conversation_id(&event).to_string();
        let turn_id = event_turn_id(&event).map(str::to_owned);
        // #10：持 `active` 锁跨越同步入队 `SpaDownlinkQueue`，严格保序（active -> GenerationRegistry -> SpaDownlinkQueue）。
        let mut active = self.active.lock();
        if !self.is_live() {
            active.clear();
            return;
        }
        let generation = if let Some(tid) = turn_id {
            let key = (conv.clone(), tid);
            match &event {
                LlmEvent::UserMessageCommitted { .. } => {
                    if active.finished_turns.contains(&key) {
                        None
                    } else if let Some(&g) = active.by_turn_id.get(&key) {
                        Some(g)
                    } else {
                        let g = self.generations.begin_turn(&conv);
                        active.by_turn_id.insert(key, g);
                        Some(g)
                    }
                }
                LlmEvent::ChatFinished { .. } => {
                    active.mark_finished(key.clone());
                    active.by_turn_id.remove(&key)
                }
                _ => active.by_turn_id.get(&key).copied(),
            }
        } else {
            match &event {
                LlmEvent::UserMessageCommitted { .. } => {
                    let g = self.generations.begin_turn(&conv);
                    active.untagged.insert(conv.clone(), g);
                    Some(g)
                }
                LlmEvent::ChatFinished { .. } => active.untagged.remove(&conv),
                _ => active.untagged.get(&conv).copied(),
            }
        };
        self.emit_with_generation_locked(conv, generation, event);
        drop(active);
    }
}

/// LlmEvent 携带 turn_id 变体的回合身份提取。
fn event_turn_id(event: &LlmEvent) -> Option<&str> {
    match event {
        LlmEvent::UserMessageCommitted { turn_id, .. }
        | LlmEvent::TextDelta { turn_id, .. }
        | LlmEvent::ReasoningDelta { turn_id, .. }
        | LlmEvent::ToolCallStarted { turn_id, .. }
        | LlmEvent::ToolCallOutputDelta { turn_id, .. }
        | LlmEvent::ToolCallCompleted { turn_id, .. }
        | LlmEvent::AssistantFinished { turn_id, .. }
        | LlmEvent::ChatFinished { turn_id, .. }
        | LlmEvent::CodexTurnPhase { turn_id, .. }
        | LlmEvent::AgentConfigOptimizeProposed { turn_id, .. } => turn_id.as_deref(),
        LlmEvent::TuiControlGrantRequested { .. }
        | LlmEvent::AgentConfigEditRequested { .. }
        | LlmEvent::AgentConfigOptimizeConfirmed { .. }
        | LlmEvent::ScheduleChangeRequested { .. }
        | LlmEvent::QueueMutationRequested { .. }
        | LlmEvent::TaskMutationRequested { .. } => None,
    }
}

/// LlmEvent 全变体的 conversation_id 提取(全部变体都带该字段)。
fn event_conversation_id(event: &LlmEvent) -> &str {
    match event {
        LlmEvent::UserMessageCommitted {
            conversation_id, ..
        }
        | LlmEvent::TextDelta {
            conversation_id, ..
        }
        | LlmEvent::ReasoningDelta {
            conversation_id, ..
        }
        | LlmEvent::ToolCallStarted {
            conversation_id, ..
        }
        | LlmEvent::ToolCallOutputDelta {
            conversation_id, ..
        }
        | LlmEvent::ToolCallCompleted {
            conversation_id, ..
        }
        | LlmEvent::AssistantFinished {
            conversation_id, ..
        }
        | LlmEvent::CodexTurnPhase {
            conversation_id, ..
        }
        | LlmEvent::ChatFinished {
            conversation_id, ..
        }
        | LlmEvent::TuiControlGrantRequested {
            conversation_id, ..
        }
        | LlmEvent::AgentConfigEditRequested {
            conversation_id, ..
        }
        | LlmEvent::AgentConfigOptimizeProposed {
            conversation_id, ..
        }
        | LlmEvent::AgentConfigOptimizeConfirmed {
            conversation_id, ..
        }
        | LlmEvent::ScheduleChangeRequested {
            conversation_id, ..
        }
        | LlmEvent::QueueMutationRequested {
            conversation_id, ..
        }
        | LlmEvent::TaskMutationRequested {
            conversation_id, ..
        } => conversation_id,
    }
}

// ─── 注入端口实现(1-C RemoteInboundDeps 的三个端口)────────────────────────

/// agent 控制端口(agent_command / interaction_answer):复用 watcher
/// glue 的同一份复验 + 原子写入(interaction_watch_tauri 的
/// run_agent_command_validated_with_fence / run_interaction_answer_committed_with_fence)。
/// 实际 PTY 写入全程由 `spa_shutdown` 叶锁写栅栏包裹（锁序 `pane_domain -> writer -> spa_shutdown`），
/// 彻底闭合 `revoke_spa_components` 与实际 PTY `write_all` 之间的 TOCTOU 窗口（#10a）。
struct WatcherAgentControl {
    history: TerminalHistoryStore,
    writers: TerminalWriterStore,
    spa_enabled: Arc<AtomicBool>,
    spa_epoch: Arc<AtomicU64>,
    spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
    shutdown: watch::Receiver<bool>,
    session_ticket: Arc<SessionRevocationTicket>,
    /// 绑定到特定 SPA 代次（`DynamicRemoteInbound::ensure_inbound_inner` 注入）；
    /// 未绑定时在每次调用入口原子捕获当前代次（兼容单测直接构造）。
    bound_generation: Option<(u64, watch::Receiver<bool>)>,
    #[cfg(test)]
    before_write_fence_lock_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    // 2026-10-08(P7):不再有 scrub 字段 —— 屏幕内容出口(菜单 label 等)
    // 恒 Strict,不读用户档位(见 interaction_watch_tauri::_scrub 注释)。
}

impl WatcherAgentControl {
    #[allow(clippy::too_many_arguments)]
    fn for_generation(
        history: TerminalHistoryStore,
        writers: TerminalWriterStore,
        spa_enabled: Arc<AtomicBool>,
        spa_epoch: Arc<AtomicU64>,
        spa_shutdown: Arc<FastMutex<watch::Sender<bool>>>,
        shutdown: watch::Receiver<bool>,
        session_ticket: Arc<SessionRevocationTicket>,
        captured_epoch: u64,
        spa_rx: watch::Receiver<bool>,
    ) -> Self {
        Self {
            history,
            writers,
            spa_enabled,
            spa_epoch,
            spa_shutdown,
            shutdown,
            session_ticket,
            bound_generation: Some((captured_epoch, spa_rx)),
            #[cfg(test)]
            before_write_fence_lock_hook: None,
        }
    }

    fn resolve_generation(&self) -> Result<(u64, watch::Receiver<bool>), String> {
        if *self.shutdown.borrow() || !self.session_ticket.is_live() {
            return Err("远程访问已停用".into());
        }
        if let Some((epoch, ref rx)) = self.bound_generation {
            if !self.session_ticket.is_live()
                || *rx.borrow()
                || !self.spa_enabled.load(Ordering::Acquire)
                || self.spa_epoch.load(Ordering::Acquire) != epoch
            {
                return Err("远程访问已停用".into());
            }
            return Ok((epoch, rx.clone()));
        }
        let tx = self.spa_shutdown.lock();
        if !self.session_ticket.is_live() || !self.spa_enabled.load(Ordering::Acquire) {
            return Err("远程访问已停用".into());
        }
        let epoch = self.spa_epoch.load(Ordering::Acquire);
        let rx = tx.subscribe();
        if *rx.borrow() {
            return Err("远程访问已停用".into());
        }
        Ok((epoch, rx))
    }

    fn make_validator_for_generation(
        &self,
        captured_epoch: u64,
        spa_rx: watch::Receiver<bool>,
        outer: Option<AgentCommandValidator>,
    ) -> impl Fn() -> Result<(), String> + Send + Sync + 'static {
        let spa_enabled = self.spa_enabled.clone();
        let spa_epoch = self.spa_epoch.clone();
        let shutdown = self.shutdown.clone();
        let session_ticket = self.session_ticket.clone();
        move || {
            if let Some(ref check) = outer {
                check()?;
            }
            if !session_ticket.is_live()
                || *shutdown.borrow()
                || *spa_rx.borrow()
                || !spa_enabled.load(Ordering::Acquire)
                || spa_epoch.load(Ordering::Acquire) != captured_epoch
            {
                return Err("远程访问已停用".into());
            }
            Ok(())
        }
    }

    async fn run_agent_command_inner(
        &self,
        tab_id: &str,
        text: &str,
        agent_id: &str,
        generation: Option<&str>,
        outer: Option<AgentCommandValidator>,
    ) -> Result<(), String> {
        validate_agent_command_text(text)?;
        if let Some(ref check) = outer {
            check()?;
        }
        let (captured_epoch, spa_rx) = self.resolve_generation()?;
        let check_spa_active =
            self.make_validator_for_generation(captured_epoch, spa_rx.clone(), outer.clone());
        let history = self.history.clone();
        let writers = self.writers.clone();
        let spa_shutdown = self.spa_shutdown.clone();
        let spa_enabled = self.spa_enabled.clone();
        let spa_epoch = self.spa_epoch.clone();
        let shutdown = self.shutdown.clone();
        let session_ticket = self.session_ticket.clone();
        #[cfg(test)]
        let before_write_fence_lock_hook = self.before_write_fence_lock_hook.clone();
        let tab_id = tab_id.to_string();
        let text = text.to_string();
        let agent_id = agent_id.to_string();
        let generation = generation.map(str::to_string);
        // 复验含 ps 子进程(阻塞活)→ spawn_blocking(与桌面命令同 pattern)。
        tokio::task::spawn_blocking(move || {
            let fence_fn = move |op: &mut dyn FnMut() -> Result<(), String>| -> Result<(), String> {
                #[cfg(test)]
                if let Some(ref hook) = before_write_fence_lock_hook {
                    hook();
                }
                let _gate = spa_shutdown.lock();
                if let Some(ref check) = outer {
                    check()?;
                }
                if !session_ticket.is_live()
                    || *shutdown.borrow()
                    || *spa_rx.borrow()
                    || !spa_enabled.load(Ordering::Acquire)
                    || spa_epoch.load(Ordering::Acquire) != captured_epoch
                {
                    return Err("远程访问已停用".into());
                }
                op()
            };
            let write_fence: WriteFence<'_> = &fence_fn;
            run_agent_command_validated_with_fence(
                &history,
                &writers,
                &tab_id,
                &text,
                &agent_id,
                generation.as_deref(),
                Some(&check_spa_active),
                None,
                Some(write_fence),
            )
        })
        .await
        .map_err(|e| format!("agent_command join error: {e}"))?
    }

    async fn run_interaction_answer_inner(
        &self,
        tab_id: &str,
        key: &str,
        outer: Option<AgentCommandValidator>,
    ) -> Result<(), String> {
        if let Some(ref check) = outer {
            check()?;
        }
        let (captured_epoch, spa_rx) = self.resolve_generation()?;
        let check_spa_active =
            self.make_validator_for_generation(captured_epoch, spa_rx.clone(), outer.clone());
        // P7:恒 Strict(屏幕内容经中继离机,不受用户档位降级)。
        let level = ScrubLevel::Strict;
        let history = self.history.clone();
        let writers = self.writers.clone();
        let spa_shutdown = self.spa_shutdown.clone();
        let spa_enabled = self.spa_enabled.clone();
        let spa_epoch = self.spa_epoch.clone();
        let shutdown = self.shutdown.clone();
        let session_ticket = self.session_ticket.clone();
        #[cfg(test)]
        let before_write_fence_lock_hook = self.before_write_fence_lock_hook.clone();
        let tab_id = tab_id.to_string();
        let key = key.to_string();
        // 菜单 label 桌面命令用于展示,远程 ack 即可(丢弃返回值)。
        tokio::task::spawn_blocking(move || {
            check_spa_active()?;
            let catalog = kaya_core::agents::catalog::load_catalog();
            let tab_id_commit = tab_id.clone();
            let pre_verify =
                |_obs: &kaya_core::pty::interaction_watch::TabObservation| check_spa_active();
            // pre_write_commit 在 write_fence 已持有 spa_shutdown.lock() 并复核活体之后运行，
            // 不再重复取 spa_shutdown 锁（避免非重入锁自死锁）。
            let pre_write_commit = |obs: &kaya_core::pty::interaction_watch::TabObservation| {
                kaya_core::remote::peer_agent_access::waiting_tickets()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retire_for_input(&tab_id_commit, obs.instance_generation.as_deref());
                Ok(())
            };
            let fence_fn = move |op: &mut dyn FnMut() -> Result<(), String>| -> Result<(), String> {
                #[cfg(test)]
                if let Some(ref hook) = before_write_fence_lock_hook {
                    hook();
                }
                let _gate = spa_shutdown.lock();
                if let Some(ref check) = outer {
                    check()?;
                }
                if !session_ticket.is_live()
                    || *shutdown.borrow()
                    || *spa_rx.borrow()
                    || !spa_enabled.load(Ordering::Acquire)
                    || spa_epoch.load(Ordering::Acquire) != captured_epoch
                {
                    return Err("远程访问已停用".into());
                }
                op()
            };
            let write_fence: WriteFence<'_> = &fence_fn;
            run_interaction_answer_committed_with_fence(
                &history,
                &writers,
                &tab_id,
                &key,
                level,
                WRITE_DOMAIN_WAIT,
                Some(&pre_verify),
                Some(&pre_write_commit),
                Some(write_fence),
                &catalog,
            )
            .map(|_| ())
        })
        .await
        .map_err(|e| format!("interaction_answer join error: {e}"))?
    }
}

#[async_trait]
impl RemoteAgentControl for WatcherAgentControl {
    async fn agent_command(&self, tab_id: &str, text: &str, agent_id: &str) -> Result<(), String> {
        self.run_agent_command_inner(tab_id, text, agent_id, None, None)
            .await
    }

    async fn agent_command_validated(
        &self,
        tab_id: &str,
        text: &str,
        agent_id: &str,
        generation: Option<&str>,
        validate: AgentCommandValidator,
    ) -> Result<(), String> {
        self.run_agent_command_inner(tab_id, text, agent_id, generation, Some(validate))
            .await
    }

    async fn interaction_answer(&self, tab_id: &str, key: &str) -> Result<(), String> {
        self.run_interaction_answer_inner(tab_id, key, None).await
    }

    async fn interaction_answer_validated(
        &self,
        tab_id: &str,
        key: &str,
        validate: AgentCommandValidator,
    ) -> Result<(), String> {
        self.run_interaction_answer_inner(tab_id, key, Some(validate))
            .await
    }
}

/// 快照端口:agent_status 走 watcher 注册表链路(等价桌面
/// agent_status_snapshot);snapshot_data 走会话投影(ConversationStore
/// list_meta)+ shared_tasks + coding 总闸。
struct DesktopSnapshotSource {
    history: TerminalHistoryStore,
    writers: TerminalWriterStore,
    idle: InteractionIdleStore,
    /// 运行中 agent 状态注册表(读「已验证的运行时状态」覆盖)。
    state_registry: kaya_core::agents::state_registry::AgentStateRegistry,
    // P7:scrub 字段已移除 —— agent_status 快照出口恒 Strict。
    shared_tasks: Arc<std::sync::RwLock<Vec<TaskItem>>>,
    coding_mode: Arc<AtomicBool>,
    conversations: kaya_core::llm::conversation::ConversationStore,
}

#[async_trait]
impl RemoteSnapshotSource for DesktopSnapshotSource {
    async fn agent_status(&self) -> Result<Vec<RemoteAgentStatusEntry>, String> {
        let idle_map = self.idle.lock().map(|g| g.clone()).unwrap_or_default();
        // P7:恒 Strict(快照经中继离机,不受用户档位降级)。
        let level = ScrubLevel::Strict;
        let history = self.history.clone();
        let writers = self.writers.clone();
        let state_registry = self.state_registry.clone();
        let entries = tokio::task::spawn_blocking(move || {
            agent_status_entries_blocking(&history, &writers, &idle_map, &state_registry, level)
        })
        .await
        .map_err(|e| format!("agent_status join error: {e}"))?;
        Ok(entries
            .into_iter()
            .filter_map(|e| remote_status_entry(e, &self.state_registry))
            .collect())
    }

    async fn snapshot_data(&self) -> Result<RemoteSnapshotData, String> {
        let conversations = self
            .conversations
            .list_meta()
            .await
            .into_iter()
            .map(|e| ConversationMeta {
                id: e.id,
                title: e.title,
                updated_at: e.updated_at,
            })
            .collect();
        // TaskItem 只有 Deserialize(前端 → Rust 单向投影),下行帧逐条
        // 手工投影(snake_case 键,与前端 store 形状一致)。
        let tasks = self
            .shared_tasks
            .read()
            .map(|tasks| tasks.iter().map(task_to_value).collect())
            .unwrap_or_default();
        Ok(RemoteSnapshotData {
            conversations,
            tasks,
            coding_mode: self.coding_mode.load(Ordering::Relaxed),
        })
    }
}

/// 桌面 AgentStatusEntry(state 是 &'static str)→ 远程快照条目
/// (AgentEventState 枚举)。快照只用前三态(协议注释语义)。
/// 只附带与本次快照身份一致的已核验目录。
fn remote_status_entry(
    e: AgentStatusEntry,
    registry: &AgentStateRegistry,
) -> Option<RemoteAgentStatusEntry> {
    if e.agent_id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID {
        return None;
    }
    let state = match e.state {
        "waiting" => AgentEventState::Waiting,
        "idle" => AgentEventState::Idle,
        "running" => AgentEventState::Running,
        _ => return None,
    };
    let raw_cwd = e.instance_generation.as_deref().and_then(|generation| {
        registry
            .lock()
            .get(&e.tab_id)
            .filter(|entry| entry.matches_cwd_owner(&e.agent_id, generation))
            .and_then(|entry| entry.cwd.clone())
    });
    let cwd = raw_cwd
        .as_deref()
        .and_then(kaya_core::remote::agent_sink::sanitize_spa_cwd);
    Some(RemoteAgentStatusEntry {
        tab_id: e.tab_id,
        agent_id: e.agent_id,
        display_name: e.display_name,
        state,
        excerpt: e.excerpt,
        options: e.options,
        status: e.status,
        cwd,
    })
}

fn task_to_value(t: &TaskItem) -> serde_json::Value {
    serde_json::json!({
        "title": t.title,
        "completed": t.completed,
        "in_progress": t.in_progress,
        // 2026-09-21 跨 Agent ToDoList 重设计:folder 随 tasks 还原恢复
        // (task_list.rs 的 TaskItem.folder 已回到 wire),下行帧同口径
        // 携带;无分组恒带 `"folder": null` —— 桌面 taskSnapshotItems
        // 是「不带键」,字面形态不同但消费端 None≈缺键语义一致
        // (2026-09-21 发版 R5 N4 注释精确化)。
        "folder": t.folder,
    })
}

/// 历史会话端口(sessions_list / session_read):audit io 的
/// list_sessions_in / read_session_in(行式流读,与桌面 /sessions
/// 视图同一数据源)。`current_session_id` 传 "" —— is_open 是桌面
/// 「当前打开会话」标记,Rust 侧不持有前端 session 状态,远程视角
/// 恒 false(投影语义无损,只是少一个可选标记)。
/// Remote SPA 读取历史审计会话时剥离纯桌面本机 AGY 汇报回合及命中本机 AGY 的工具事件；
/// 桌面本地 `kaya_core::audit::io::read_session_in` 不受影响。
fn filter_remote_audit_session_events(events: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    use serde_json::Value;
    use std::collections::HashSet;

    fn collect_tool_call_id(ev: &Value, blocked: &mut HashSet<String>) {
        if let Some(id) = ev.get("toolCallId").and_then(Value::as_str) {
            if !id.is_empty() {
                blocked.insert(id.to_string());
            }
        }
    }

    let mut in_agy_report_turn = false;
    let mut excluded: HashSet<usize> = HashSet::new();
    let mut blocked_tool_call_ids: HashSet<String> = HashSet::new();

    for (idx, ev) in events.iter().enumerate() {
        let kind = ev.get("kind").and_then(Value::as_str);
        if ev.get("desktopOnlyLocalAgy").and_then(Value::as_bool) == Some(true) {
            excluded.insert(idx);
            match kind {
                Some("tool-call-completed") | Some("tool-call-decided") => {
                    collect_tool_call_id(ev, &mut blocked_tool_call_ids);
                }
                Some("user-input") => {
                    in_agy_report_turn = true;
                }
                Some("assistant-turn") => {
                    in_agy_report_turn = false;
                }
                _ => {}
            }
            continue;
        }

        match kind {
            Some("user-input") => {
                let mentions_agy_report =
                    ev.get("text").and_then(Value::as_str).is_some_and(|text| {
                        let lower = text.to_lowercase();
                        lower.contains("\"agent_id\":\"antigravity-cli\"")
                            || lower.contains("\"agent_id\": \"antigravity-cli\"")
                            || lower.contains("\"agy_status\"")
                            || lower.contains("\"read_only\":true")
                            || lower.contains("\"read_only\": true")
                            || lower.contains("[host] 本机只读 agy 态势")
                            || lower.contains("[host] local read-only agy status")
                    });
                if mentions_agy_report {
                    in_agy_report_turn = true;
                    excluded.insert(idx);
                } else {
                    in_agy_report_turn = false;
                }
            }
            Some("tool-call-completed") => {
                let has_local_agy_meta = ev
                    .get("metadata")
                    .and_then(|meta| meta.get("localAgy"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let is_agy_tool_output =
                    matches!(
                        ev.get("name").and_then(Value::as_str),
                        Some("terminal_read" | "agent_state" | "agent_report")
                    ) && ev.get("output").and_then(Value::as_str).is_some_and(|out| {
                        let lower = out.to_lowercase();
                        lower.contains("antigravity-cli")
                            || lower.contains("agy_status")
                            || lower.contains("local_read_only")
                            || lower.contains("(read_only)")
                            || lower.contains("[host] 本机只读 agy 态势")
                            || lower.contains("[host] local read-only agy status")
                    });
                if in_agy_report_turn || has_local_agy_meta || is_agy_tool_output {
                    excluded.insert(idx);
                    collect_tool_call_id(ev, &mut blocked_tool_call_ids);
                }
            }
            Some("tool-call-decided") | Some("reasoning-chunk") => {
                if in_agy_report_turn {
                    excluded.insert(idx);
                    if kind == Some("tool-call-decided") {
                        collect_tool_call_id(ev, &mut blocked_tool_call_ids);
                    }
                }
            }
            Some("assistant-turn") => {
                if in_agy_report_turn {
                    excluded.insert(idx);
                    in_agy_report_turn = false;
                }
            }
            _ => {}
        }
    }

    events
        .into_iter()
        .enumerate()
        .filter(|(idx, ev)| {
            if excluded.contains(idx) {
                return false;
            }
            match ev.get("kind").and_then(Value::as_str) {
                Some("tool-call-decided") | Some("tool-call-completed") => ev
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !blocked_tool_call_ids.contains(id)),
                Some("assistant-turn") => !ev
                    .get("toolCallIds")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .any(|id| blocked_tool_call_ids.contains(id))
                    }),
                _ => true,
            }
        })
        .map(|(_, ev)| ev)
        .collect()
}

struct AuditSessionsSource {
    base_dir: PathBuf,
}

#[async_trait]
impl RemoteSessionsSource for AuditSessionsSource {
    async fn list_sessions(&self) -> Result<Vec<serde_json::Value>, String> {
        let base = self.base_dir.clone();
        tokio::task::spawn_blocking(move || {
            let metas = kaya_core::audit::io::list_sessions_in(&base, "")?;
            metas
                .iter()
                .map(|m| serde_json::to_value(m).map_err(|e| e.to_string()))
                .collect()
        })
        .await
        .map_err(|e| format!("list_sessions join error: {e}"))?
    }

    async fn read_session(&self, session_id: &str) -> Result<Vec<serde_json::Value>, String> {
        let base = self.base_dir.clone();
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            kaya_core::audit::io::read_session_in(&base, &session_id)
                .map(filter_remote_audit_session_events)
        })
        .await
        .map_err(|e| format!("read_session join error: {e}"))?
    }
}

// ─── boot 自动拉起 + 登录态自愈(Rust 侧等价 watchChannelAuthRecovery)──────

/// 「启用意图未落地」的重试兜底节拍(不是 entitlement 轮询 —— 运行期
/// 付费收敛走 relay ticket 续期,见模块头「选型」注释)。未启用 /
/// 已在跑时每拍是纯内存读。
const AUTH_WATCH_RETRY: Duration = Duration::from_secs(300);

/// boot 自动拉起 + 登录态自愈 + 登出立即停机清态。
pub fn spawn_remote_auth_watch<R: Runtime>(app: AppHandle<R>) {
    let notify = Arc::new(tokio::sync::Notify::new());
    let logout_kick = Arc::new(AtomicBool::new(false));
    for event in ["auth:logged-in", "auth:entitlement-updated", "billing:paid"] {
        let n = notify.clone();
        app.listen(event, move |_| {
            n.notify_one();
        });
    }
    {
        let n = notify.clone();
        let kick = logout_kick.clone();
        app.listen("auth:logged-out", move |_| {
            kick.store(true, Ordering::SeqCst);
            n.notify_one();
        });
    }
    tauri::async_runtime::spawn(async move {
        loop {
            if logout_kick.swap(false, Ordering::SeqCst) {
                if let Some(remote) = app.try_state::<RemoteState>() {
                    remote.stop_and_clear_if_logged_out(&app).await;
                }
            }
            remote_auth_tick(&app, EnableOverrides::default()).await;
            #[cfg(test)]
            if let Some(remote) = app.try_state::<RemoteState>() {
                remote.inner.auth_watch_ticks.fetch_add(1, Ordering::SeqCst);
                remote.inner.auth_watch_tick_notify.notify_waiters();
            }
            tokio::select! {
                _ = notify.notified() => {}
                _ = tokio::time::sleep(AUTH_WATCH_RETRY) => {}
            }
        }
    });
}

async fn remote_auth_tick<R: Runtime>(app: &AppHandle<R>, overrides: EnableOverrides) {
    let Some(remote) = app.try_state::<RemoteState>() else {
        return;
    };
    let Some(llm) = app.try_state::<LLMState>() else {
        return;
    };
    let dev_path = device_path_for(&llm.home);
    let access_dir = crate::peer_tauri::peer_access_dir_for(&llm.home);
    let (dev_res, peer_enabled) = tokio::task::spawn_blocking(move || {
        (
            load_device(&dev_path),
            load_peer_access(&access_dir).enabled,
        )
    })
    .await
    .map_err(|e| format!("auth_tick disk read join error: {e}"))
    .unwrap_or_else(|e| (Err(e), false));
    let spa_enabled = match dev_res {
        Ok(Some(d)) => {
            d.spa_enabled
                && !remote
                    .inner
                    .spa_persist_failed_revoked
                    .load(Ordering::Acquire)
        }
        Ok(None) => false,
        Err(e) => {
            *remote.inner.last_error.lock() = Some(e);
            return;
        }
    };
    if !spa_enabled && !peer_enabled {
        return;
    }
    let auth = app.state::<AuthState>();
    // 付费门必须在 `rt.is_some()` 提前返回之前校验：同用户订阅到期时不留存活中继/PeerBridge。
    if require_paid_access(&auth, "remote").await.is_err() {
        let has_active_runtime = remote.inner.runtime.lock().await.is_some()
            || remote.inner.active_bridge.read().is_some();
        if has_active_runtime {
            let _start_guard = remote.inner.starting.lock().await;
            if let Err(e) = require_paid_access(&auth, "remote").await {
                stop_inner(&remote.inner, app).await;
                close_and_clear_peer_display(app, &remote.inner.peer, "");
                *remote.inner.last_error.lock() = Some(e);
                emit_remote_status(app, &remote.inner, &llm.home).await;
                return;
            }
        } else {
            return;
        }
    }
    wait_for_in_flight_teardowns(&remote.inner).await;
    {
        let rt = remote.inner.runtime.lock().await;
        if let Some(h) = rt.as_ref() {
            if !matches!(*h.status_rx.borrow(), TransportStatus::AuthFailed { .. }) {
                return;
            }
        }
    }
    if let Err(e) = reconcile_relay_internal(app, &remote.inner, overrides, false, false).await {
        eprintln!("[remote] auth watch reconcile failed: {e}");
        let _ = kaya_core::app_log::io::append_line(
            "remote",
            "warn",
            serde_json::json!({ "event": "auth_watch_enable_failed", "error": e }),
        )
        .await;
    }
}

// ─── Tauri 命令 ────────────────────────────────────────────────────────────

/// `remote_status` 出参（与 `src/lib/remote.ts::RemoteStatus` 逐字段对齐）。
#[derive(Clone, Serialize)]
pub struct RemoteStatusPayload {
    pub running: bool,
    pub connected: bool,
    pub status: Option<String>,
    pub spa_enabled: bool,
    pub peer_enabled: bool,
    pub enabled: bool,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub transport: Option<String>,
    pub incompatible_peers: Vec<PeerInfo>,
    pub last_error: Option<String>,
    pub last_frame_at: Option<i64>,
    pub last_inbound_at: Option<i64>,
}

fn transport_status_str(status: &TransportStatus) -> &'static str {
    match status {
        TransportStatus::Connecting => "connecting",
        TransportStatus::Online => "online",
        TransportStatus::Offline { .. } => "offline",
        TransportStatus::AuthFailed { .. } => "auth_failed",
    }
}

async fn build_status_payload(inner: &Arc<Inner>, home: &str) -> RemoteStatusPayload {
    let dev_path = device_path_for(home);
    let access_dir = crate::peer_tauri::peer_access_dir_for(home);
    let (dev, dev_err, peer_enabled) = tokio::task::spawn_blocking(move || {
        let (dev, dev_err) = match load_device(&dev_path) {
            Ok(d) => (d, None),
            Err(e) => (None, Some(e)),
        };
        let peer_enabled = load_peer_access(&access_dir).enabled;
        (dev, dev_err, peer_enabled)
    })
    .await
    .unwrap_or_else(|e| {
        (
            None,
            Some(format!("status disk read join error: {e}")),
            false,
        )
    });
    let incompatible_peers = inner.peer.registry.incompatible_peers();
    let rt = inner.runtime.lock().await;
    let (status, last_error, last_frame_at, last_inbound_at) = match rt.as_ref() {
        Some(h) => {
            let liveness = h.relay.liveness().snapshot();
            (
                Some(transport_status_str(&h.status_rx.borrow()).to_string()),
                h.relay
                    .last_error()
                    .or_else(|| inner.last_error.lock().clone())
                    .or(dev_err),
                (liveness.last_frame_at > 0).then_some(liveness.last_frame_at),
                (liveness.last_inbound_at > 0).then_some(liveness.last_inbound_at),
            )
        }
        None => (
            None,
            inner.last_error.lock().clone().or(dev_err),
            None,
            None,
        ),
    };
    let spa_enabled = dev.as_ref().map(|d| d.spa_enabled).unwrap_or(false)
        && !inner.spa_persist_failed_revoked.load(Ordering::Acquire)
        && rt
            .as_ref()
            .is_none_or(|h| h.spa_enabled.load(Ordering::Acquire));
    let connected = status.as_deref() == Some("online");
    RemoteStatusPayload {
        running: rt.is_some(),
        connected,
        status: status.clone(),
        spa_enabled,
        peer_enabled,
        enabled: spa_enabled,
        device_id: dev.as_ref().map(|d| d.device_id.clone()),
        device_name: dev.as_ref().map(|d| d.device_name.clone()),
        transport: status,
        incompatible_peers,
        last_error,
        last_frame_at,
        last_inbound_at,
    }
}

async fn emit_remote_status<R: Runtime>(app: &AppHandle<R>, inner: &Arc<Inner>, home: &str) {
    let payload = build_status_payload(inner, home).await;
    let _ = app.emit(REMOTE_STATUS_EVENT, payload);
}

#[tauri::command]
pub async fn remote_enable(state: State<'_, RemoteState>, app: AppHandle) -> Result<(), String> {
    require_paid_access(&app.state::<AuthState>(), "remote").await?;
    enable_inner(&app, &state.inner, EnableOverrides::default()).await
}

/// 停用 SPA 远程访问（永远放行，fail-safe；若 `peers.enabled == true` 则保持 RelayChannel 为 peer 服务）。
#[tauri::command]
pub async fn remote_disable(state: State<'_, RemoteState>, app: AppHandle) -> Result<(), String> {
    remote_disable_inner(&state, &app).await
}

async fn revoke_mounted_spa_runtime(inner: &Inner) {
    // 优先走叶锁 active_revoker 同步快路径吊销（#8）：不阻塞在 inner.starting 或 inner.runtime 上。
    let active_revoker = inner.active_revoker.lock().clone();
    if let Some(revoker) = active_revoker {
        let revoked = revoke_spa_components(
            &revoker.spa_epoch,
            &revoker.spa_enabled,
            &revoker.spa_shutdown,
            &revoker.spa_cached,
            Some(&revoker.spa_downlink_queue),
        );
        revoker
            .transport
            .purge_spa_queued(Some(revoked.revoked_epoch));
        revoker.sink_registry.unregister_sink(&revoker.agent_sink);
        abort_remote_channel_turns(&revoker.sessions, &revoker.abort_flags).await;
        return;
    }
    // 兜底：若测试手动写入 inner.runtime 而未登记 active_revoker，仍可无阻塞检查。
    let rt_revoke = match inner.runtime.try_lock() {
        Ok(rt) => rt.as_ref().map(|h| {
            let revoked = revoke_spa_components(
                &h.spa_epoch,
                &h.spa_enabled,
                &h.spa_shutdown,
                &h.spa_cached,
                Some(&h.spa_downlink_queue),
            );
            (
                revoked.revoked_epoch,
                h.transport.clone(),
                h.sink_registry.clone(),
                h.agent_sink.clone(),
                h.sessions.clone(),
                h.abort_flags.clone(),
            )
        }),
        Err(_) => None,
    };
    if let Some((revoked_epoch, transport, sink_registry, agent_sink, sessions, abort_flags)) =
        rt_revoke
    {
        transport.purge_spa_queued(Some(revoked_epoch));
        sink_registry.unregister_sink(&agent_sink);
        abort_remote_channel_turns(&sessions, &abort_flags).await;
    }
}

pub(crate) async fn remote_disable_inner<R: Runtime>(
    state: &RemoteState,
    app: &AppHandle<R>,
) -> Result<(), String> {
    // 1. 锁外立即快路径吊销：不等 starting 锁即阻断当前挂载的 SPA 入站、清理出站队列并 abort 在途回合，
    //    同时推进 spa_disable_epoch / reconcile_seq 使在途 enable 在装入前即感知撤销。
    state.inner.spa_disable_epoch.fetch_add(1, Ordering::SeqCst);
    state.inner.reconcile_seq.fetch_add(1, Ordering::SeqCst);
    state
        .inner
        .spa_persist_failed_revoked
        .store(true, Ordering::SeqCst);
    revoke_mounted_spa_runtime(&state.inner).await;

    // 2. 与 enable_inner / reconcile_relay_internal 共享同一串行事务域（#11b）：
    //    先等在途登出 teardown 排空，再获取 starting 锁完成落盘与运行时收尾，
    //    杜绝与并发 enable 交错导致跳过写入 spa_enabled=false 或返回 Ok(()) 但 SPA 仍启用。
    wait_for_in_flight_teardowns(&state.inner).await;
    let _start_guard = state.inner.starting.lock().await;

    state.inner.spa_disable_epoch.fetch_add(1, Ordering::SeqCst);
    state.inner.reconcile_seq.fetch_add(1, Ordering::SeqCst);
    state
        .inner
        .spa_persist_failed_revoked
        .store(true, Ordering::SeqCst);
    revoke_mounted_spa_runtime(&state.inner).await;

    let home_opt = app.try_state::<LLMState>().map(|llm| llm.home.clone());
    let peer_enabled = match home_opt.as_deref() {
        Some(h) => {
            let access_dir = crate::peer_tauri::peer_access_dir_for(h);
            tokio::task::spawn_blocking(move || load_peer_access(&access_dir).enabled)
                .await
                .unwrap_or(false)
        }
        None => false,
    };

    // 3. 在 starting 锁内原子落盘 `spa_enabled = false`（仅更新已存在文件，绝不创建 device.json，
    //    且绝不基于锁外陈旧读跳过写入）；失败时保留强制吊销位、按 peer_enabled 决定是否停机并返回 Err。
    if let Some(home) = home_opt.as_deref() {
        let path = device_path_for(home);
        let persist_res = update_device_if_exists_at(&path, |d| d.spa_enabled = false).await;
        if let Err(e) = persist_res {
            eprintln!("[remote] disable 落盘失败(内存停用仍生效): {e}");
            let _ = kaya_core::app_log::io::append_line(
                "remote",
                "warn",
                serde_json::json!({ "event": "disable_persist_failed", "error": e }),
            )
            .await;
            *state.inner.last_error.lock() = Some(e.clone());
            if !peer_enabled {
                state.inner.pending_stop.store(false, Ordering::SeqCst);
                stop_inner(&state.inner, app).await;
            }
            emit_remote_status(app, &state.inner, home).await;
            return Err(e);
        }
        state
            .inner
            .spa_persist_failed_revoked
            .store(false, Ordering::SeqCst);
    } else {
        state
            .inner
            .spa_persist_failed_revoked
            .store(false, Ordering::SeqCst);
    }

    if peer_enabled {
        // 仅摘除 SPA，保留底层 RelayChannel 供 cross-device peer 使用。
        if let Err(e) = reconcile_relay_locked(
            app,
            &state.inner,
            &_start_guard,
            EnableOverrides::default(),
            false,
            false,
        )
        .await
        {
            *state.inner.last_error.lock() = Some(e.clone());
            eprintln!("[remote] disable reconcile for peer failed: {e}");
            if let Some(home) = home_opt.as_deref() {
                emit_remote_status(app, &state.inner, home).await;
            }
        }
    } else {
        state.inner.pending_stop.store(false, Ordering::SeqCst);
        stop_inner(&state.inner, app).await;
        if let Some(home) = home_opt.as_deref() {
            emit_remote_status(app, &state.inner, home).await;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn remote_status(
    state: State<'_, RemoteState>,
    llm: State<'_, LLMState>,
) -> Result<RemoteStatusPayload, String> {
    Ok(build_status_payload(&state.inner, &llm.home).await)
}

#[tauri::command]
pub async fn remote_set_device_name(
    app: AppHandle,
    state: State<'_, RemoteState>,
    llm: State<'_, LLMState>,
    device_name: String,
) -> Result<(), String> {
    let name = validate_device_name(&device_name)?;
    let path = device_path_for(&llm.home);
    update_device_at(&path, move |d| d.device_name = name).await?;
    let is_running = state.inner.runtime.lock().await.is_some();
    if is_running {
        reconcile_relay_with_overrides(&app, &state.inner, EnableOverrides::default(), true).await;
    } else {
        emit_remote_status(&app, &state.inner, &llm.home).await;
    }
    Ok(())
}

#[cfg(test)]
mod proxy_replay_tests {
    use super::*;
    #[tokio::test]
    async fn relay_ticket_401_replay_uses_proxy_after_refresh() {
        let guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let a = crate::test_support::spawn_recording_http_proxy_with_status("{}".into(), 401).await;
        let b = crate::test_support::spawn_recording_http_proxy(
            r#"{"code":0,"data":{"ticket":"ticket","ws_url":"ws://relay.invalid"},"message":"ok"}"#
                .into(),
        )
        .await;
        let config = |port| {
            kaya_core::net::proxy::ResolvedProxyConfig::new(
                kaya_core::net::proxy::AppProxyConfig {
                    enabled: true,
                    host: "127.0.0.1".into(),
                    port,
                    ..Default::default()
                },
                None,
            )
            .unwrap()
        };
        guard.install(config(a.addr.port()));
        let port = b.addr.port();
        let result = fetch_relay_ticket_with_replay("http://ticket.invalid", move |force| {
            Box::pin(async move {
                if force {
                    kaya_core::net::proxy::install(
                        kaya_core::net::proxy::ResolvedProxyConfig::new(
                            kaya_core::net::proxy::AppProxyConfig {
                                enabled: true,
                                host: "127.0.0.1".into(),
                                port,
                                ..Default::default()
                            },
                            None,
                        )
                        .unwrap(),
                    );
                }
                Ok("token".into())
            })
        })
        .await;
        assert_eq!(result.unwrap().0, "ticket");
        assert_eq!(a.hits(), 1);
        assert_eq!(b.hits(), 1);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod gateway_tests {
    use super::*;
    use futures::StreamExt;
    use kaya_core::gateway::config::{self, GatewayConfig};
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
    use kaya_core::llm::client::{ChatRequest, LlmError};
    use kaya_core::llm::types::StreamEvent;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{header, method as wm_method, path as wm_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn round1_spa_guarded_client_keeps_resolved_route_history_identity() {
        use kaya_core::channels::{
            dedup::MsgIdDedup,
            inbound::handle_inbound,
            outbound::{ChannelTransport, OutboundUpdate, TaggedUpdate},
            session_map::SessionMap,
            ChannelKind, InboundMessage,
        };
        use kaya_core::llm::types::FinishReason;
        #[derive(Default)]
        struct RouteClient(parking_lot::Mutex<Vec<ChatRequest>>);
        #[async_trait]
        impl LLMClient for RouteClient {
            fn model_history_key(&self) -> Option<&str> {
                Some("resolved-spa-provider/model")
            }
            async fn stream_chat(
                &self,
                request: ChatRequest,
                _: watch::Receiver<bool>,
            ) -> Result<
                std::pin::Pin<
                    Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                >,
                LlmError,
            > {
                self.0.lock().push(request);
                Ok(Box::pin(futures::stream::iter([
                    Ok(StreamEvent::TextDelta {
                        message_id: "fixture-answer".into(),
                        delta: "answer for SPA".into(),
                    }),
                    Ok(StreamEvent::Finish {
                        message_id: "fixture-answer".into(),
                        finish_reason: FinishReason::Stop,
                        usage: None,
                    }),
                ])))
            }
        }
        #[derive(Default)]
        struct Transport(tokio::sync::Notify);
        #[async_trait]
        impl ChannelTransport for Transport {
            async fn send_update(&self, _: &str, update: &TaggedUpdate) -> Result<(), String> {
                if matches!(&update.update, OutboundUpdate::Finish(_)) {
                    self.0.notify_one();
                }
                Ok(())
            }
            async fn push_text(&self, _: &str, _: &str) -> Result<(), String> {
                Ok(())
            }
        }
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        let app = gateway_test_app(tmp.path());
        let llm = app.state::<LLMState>();
        let auth = app.state::<AuthState>();
        let client = Arc::new(RouteClient::default());
        let guarded: Arc<dyn LLMClient> = Arc::new(SpaGuardedClient {
            inner: client.clone(),
            spa_guard: None,
            session_ticket: Arc::new(SessionRevocationTicket::always_live()),
            before_first_request_hook: None,
        });
        let (cfg, clients) = build_turn_deps_with_seams(
            app.handle(),
            &llm,
            &app.state::<ChannelState>(),
            &auth,
            None,
            Some(Arc::new(move |_: &TurnConfig| guarded.clone())),
            ByokRevalidateContext::default(),
            None,
            None,
        )
        .await
        .unwrap();
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(tmp.path().join("sessions.json")).await,
        ));
        let dedup = Arc::new(Mutex::new(MsgIdDedup::new(8)));
        let transport = Arc::new(Transport::default());
        for (msg_id, prompt) in [("one", "SPA first user question"), ("two", "SPA follow-up")] {
            handle_inbound(
                InboundMessage {
                    kind: ChannelKind::Remote,
                    chat_id: "spa-session".into(),
                    msg_id: msg_id.into(),
                    text: prompt.into(),
                    sender: "fixture".into(),
                },
                sessions.clone(),
                llm.conversations.clone(),
                dedup.clone(),
                llm.abort_flags.clone(),
                cfg.clone(),
                clients.clone(),
                transport.clone(),
                None,
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), transport.0.notified())
                .await
                .unwrap();
        }
        let requests = client.0.lock();
        assert_eq!(requests.len(), 2);
        assert!(requests[1]
            .messages
            .iter()
            .any(|m| m.content == "SPA first user question"));
        assert!(requests[1]
            .messages
            .iter()
            .any(|m| m.content == "answer for SPA"));
    }

    fn gateway_test_app(home: &Path) -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        let home_str = home.to_string_lossy().into_owned();
        let kaya = home.join(".kaya").to_string_lossy().into_owned();
        let llm = LLMState::new(
            kaya_core::llm::conversation::ConversationStore::new(),
            kaya_core::llm::tool_registry::ToolRegistry::new(),
            Arc::new(Mutex::new(ScrubLevel::Balanced)),
            kaya.clone(),
            home_str.clone(),
            Arc::new(parking_lot::RwLock::new(
                kaya_core::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            kaya_core::llm::policy::PolicyContext {
                home: home_str,
                cwd: kaya.clone(),
                trusted_root: kaya.clone(),
                restrict_sensitive_reads: false,
            },
            kaya,
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(HashMap::new()),
            TerminalHistoryStore::default(),
            TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        );
        app.manage(llm);
        app.manage(ChannelState::new());
        let auth = AuthState::new(false);
        *auth.snapshot.try_write().expect("fresh auth state") =
            Some(crate::auth_state::EntitlementSnapshot {
                user_id: "test-remote".into(),
                provider: "wechat".into(),
                nickname: None,
                email: None,
                plan: crate::auth_state::Plan::Monthly,
                status: crate::auth_state::Status::Active,
                has_access: true,
                trial_started_at: None,
                trial_expires_at: None,
                subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
                verified_at: chrono::Utc::now(),
            });
        app.manage(auth);
        app
    }

    fn sse_response(text: &str) -> ResponseTemplate {
        let body = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }

    #[tokio::test]
    async fn build_turn_deps_gateway_off_or_missing_fails_closed_zero_upstream() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .respond_with(move |_: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    sse_response("never")
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            let app = gateway_test_app(tmp.path());
            let llm = app.state::<LLMState>();
            let channel = app.state::<ChannelState>();
            let auth = app.state::<AuthState>();

            // 1. GatewayTauriState 未管理时 fail-closed，但 clients_override 仍放行。
            let err = match build_turn_deps(
                &app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::Byok {
                    provider_id: "p_remote".into(),
                    api_key: "sk-rem".into(),
                    base_url: format!("{}/v1", upstream.uri()),
                    model: "m1".into(),
                }),
                None,
                ByokRevalidateContext::default(),
            )
            .await
            {
                Ok(_) => panic!("未管理 GatewayTauriState 时必须 fail-closed"),
                Err(e) => e,
            };
            assert_eq!(err, "gateway_unavailable");

            // 2. 管理无法自愈启动的 GatewayTauriState（签名钥损坏）：三种路由全 fail-closed。
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw_dir = tmp.path().join(".kaya/gateway");
            std::fs::create_dir_all(&gw_dir).unwrap();
            std::fs::write(gw_dir.join("token.key"), b"corrupt-signing-key").unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.rem.off".into(),
            );
            app.manage(gw);

            for cfg in [
                RemoteChatConfig::Byok {
                    provider_id: "p_remote".into(),
                    api_key: "sk-rem".into(),
                    base_url: format!("{}/v1", upstream.uri()),
                    model: "m1".into(),
                },
                RemoteChatConfig::Builtin {
                    model: "deepseek-v4-flash".into(),
                },
                RemoteChatConfig::LibraryProvider {
                    provider_id: "p_rem".into(),
                    model: "m_rem".into(),
                },
            ] {
                let err = match build_turn_deps(
                    app.handle(),
                    &llm,
                    &channel,
                    &auth,
                    Some(cfg),
                    None,
                    ByokRevalidateContext::default(),
                )
                .await
                {
                    Ok(_) => panic!("网关关闭时必须 fail-closed"),
                    Err(e) => e,
                };
                assert_eq!(err, "gateway_unavailable");
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn build_turn_deps_routes_via_gateway_and_fails_closed_on_stop() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .and(header("authorization", "Bearer sk-rem-real"))
                .respond_with(move |req: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    if body["model"] == "m_byok" {
                        sse_response("remote-byok-ok")
                    } else {
                        sse_response("remote-lib-ok")
                    }
                })
                .mount(&upstream)
                .await;

            let home_dir = PathBuf::from(std::env::var("HOME").unwrap());
            config::save_config(
                &home_dir,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                home_dir.clone(),
                "com.kaya.test.rem.on".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            // 为 LibraryProvider 落盘最小 v2 模型库（在 HomeGuard 下）并同步 gateway snapshot。
            let lib_dir = home_dir.join(".kaya");
            std::fs::create_dir_all(&lib_dir).unwrap();
            let lib_json = serde_json::json!({
                "version": 2,
                "providers": [{
                    "id": "p_rem",
                    "name": "RemoteTest",
                    "chat": { "base_url": format!("{}/v1", upstream.uri()), "thinking": "auto", "enabled": true },
                    "models": [{ "id": "m_lib", "enabled": true }]
                }]
            });
            std::fs::write(
                lib_dir.join("model-library.json"),
                serde_json::to_vec(&lib_json).unwrap(),
            )
            .unwrap();

            let route = EntryRoute {
                base_url: format!("{}/v1", upstream.uri()),
                model: "m_lib".into(),
                api_key: Some("sk-rem-real".into()),
                auth: RouteAuth::Bearer,
                provider_id: "p_rem".into(),
                protocol: Some(Protocol::OpenAiChat),
                route_id: "p_rem:m_lib".into(),
                alias: "m_lib".into(),
                ..EntryRoute::default()
            };
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_rem:m_lib".into(),
                CatalogEntry {
                    provider_id: "p_rem".into(),
                    model_id: "m_lib".into(),
                    slug: Some("m_lib".into()),
                    routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                    ..CatalogEntry::default()
                },
            );
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));

            let app = gateway_test_app(&home_dir);
            app.manage(gw);
            let llm = app.state::<LLMState>();
            let channel = app.state::<ChannelState>();
            let auth = app.state::<AuthState>();
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();

            // 1. 保留 LibraryProvider 精确哨兵。
            let missing_provider = match build_turn_deps(
                &app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "missing_p".into(),
                    model: "m_lib".into(),
                }),
                None,
                ByokRevalidateContext::default(),
            )
            .await
            {
                Ok(_) => panic!("缺失 provider 必须返回精确哨兵"),
                Err(e) => e,
            };
            assert_eq!(missing_provider, "model_provider_not_found:missing_p");

            // 2. Byok 经本地网关转发。
            let (byok_cfg, byok_clients) = build_turn_deps(
                &app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::Byok {
                    provider_id: "p_remote".into(),
                    api_key: "sk-rem-real".into(),
                    base_url: format!("{}/v1", upstream.uri()),
                    model: "m_byok".into(),
                }),
                None,
                ByokRevalidateContext::default(),
            )
            .await
            .unwrap();
            let (_tx, rx) = watch::channel(false);
            let mut s_byok = byok_clients(&byok_cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_byok".into(), "hi".into(), Vec::new()),
                    rx.clone(),
                )
                .await
                .unwrap();
            let mut txt_byok = String::new();
            while let Some(ev) = s_byok.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    txt_byok.push_str(&delta);
                }
            }
            drop(s_byok);
            assert_eq!(txt_byok, "remote-byok-ok");

            // 3. LibraryProvider 经本地网关转发。
            let (lib_cfg, lib_clients) = build_turn_deps(
                &app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "p_rem".into(),
                    model: "m_lib".into(),
                }),
                None,
                ByokRevalidateContext::default(),
            )
            .await
            .unwrap();
            let mut s_lib = lib_clients(&lib_cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_lib".into(), "hi".into(), Vec::new()),
                    rx.clone(),
                )
                .await
                .unwrap();
            let mut txt_lib = String::new();
            while let Some(ev) = s_lib.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    txt_lib.push_str(&delta);
                }
            }
            drop(s_lib);
            assert_eq!(txt_lib, "remote-lib-ok");
            assert_eq!(hits.load(Ordering::SeqCst), 2);

            // 4. Builtin 预置内存 JWT 缓存时可解析，且停网关后三者下一跳全 fail-closed。
            auth.replace_snapshot(Some(crate::auth_state::EntitlementSnapshot {
                user_id: "test-remote".into(), provider: "wechat".into(), nickname: None, email: None,
                plan: crate::auth_state::Plan::Monthly, status: crate::auth_state::Status::Active,
                has_access: true, trial_started_at: None, trial_expires_at: None,
                subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
                verified_at: chrono::Utc::now(),
            })).await;
            *auth.chat_token_cache.lock() = Some((
                Instant::now(),
                "jwt-cached-remote".into(),
                auth.region(),
                auth.staging.load(Ordering::Relaxed),
            ));
            let (builtin_cfg, builtin_clients) = build_turn_deps(
                &app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::Builtin {
                    model: "deepseek-v4-flash".into(),
                }),
                None,
                ByokRevalidateContext::default(),
            )
            .await
            .unwrap();

            gw_state.stop_live_listener_for_test().await;
            for (label, factory, cfg_ref, model_name) in [
                ("byok", &byok_clients, &byok_cfg, "m_byok"),
                ("library", &lib_clients, &lib_cfg, "m_lib"),
                (
                    "builtin",
                    &builtin_clients,
                    &builtin_cfg,
                    "deepseek-v4-flash",
                ),
            ] {
                let err = match factory(cfg_ref)
                    .stream_chat(
                        ChatRequest::one_shot(model_name.into(), "hi".into(), Vec::new()),
                        rx.clone(),
                    )
                    .await
                {
                    Ok(_) => panic!("{label}: 停网关后下一跳必须 fail-closed"),
                    Err(e) => e,
                };
                assert!(
                    matches!(err, LlmError::Api(ref m) if m == "gateway_unavailable"),
                    "{label}: unexpected err: {err:?}"
                );
            }
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        })
        .await
        .expect("test timed out");
    }

    struct EmptyBearerSeams;

    impl crate::provider_auth::BearerSeams for EmptyBearerSeams {
        fn now_epoch_secs(&self) -> i64 {
            0
        }
        fn oauth_get<'a>(
            &'a self,
            _provider_id: &'a str,
        ) -> futures::future::BoxFuture<
            'a,
            Result<Option<kaya_core::oauth::OAuthTokenBundle>, String>,
        > {
            Box::pin(async { Ok(None) })
        }
        fn oauth_set<'a>(
            &'a self,
            _provider_id: &'a str,
            _bundle: &'a kaya_core::oauth::OAuthTokenBundle,
        ) -> futures::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn api_key_get<'a>(
            &'a self,
            _provider_id: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<Option<String>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn refresh<'a>(
            &'a self,
            _proxy_scope: kaya_core::net::proxy::ProxyScope,
            _preset_id: &'a str,
            _meta: &'a kaya_core::oauth::DeviceMeta,
            _previous: &'a kaya_core::oauth::OAuthTokenBundle,
        ) -> futures::future::BoxFuture<'a, Result<kaya_core::oauth::OAuthTokenBundle, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn build_turn_deps_library_refreshes_cold_snapshot_once_and_maps_missing_credential() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let upstream = MockServer::start().await;
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .and(header("authorization", "Bearer sk-rem-cold"))
                .respond_with(sse_response("cold-refreshed-ok"))
                .mount(&upstream)
                .await;

            let home_dir = PathBuf::from(std::env::var("HOME").unwrap());
            config::save_config(
                &home_dir,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                home_dir.clone(),
                "com.kaya.test.rem.cold".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let lib_dir = home_dir.join(".kaya");
            std::fs::create_dir_all(&lib_dir).unwrap();
            let lib_json = serde_json::json!({
                "version": 2,
                "providers": [
                    {
                        "id": "p_cold",
                        "name": "ColdTest",
                        "chat": { "base_url": format!("{}/v1", upstream.uri()), "thinking": "auto", "enabled": true },
                        "models": [{ "id": "m_cold", "enabled": true }]
                    },
                    {
                        "id": "p_nokey",
                        "name": "NoKeyTest",
                        "chat": { "base_url": "https://api.deepseek.com/v1", "thinking": "auto", "enabled": true },
                        "models": [{ "id": "m_nokey", "enabled": true }]
                    }
                ]
            });
            std::fs::write(
                lib_dir.join("model-library.json"),
                serde_json::to_vec(&lib_json).unwrap(),
            )
            .unwrap();

            let app = gateway_test_app(&home_dir);
            app.manage(gw);
            let llm = app.state::<LLMState>();
            let channel = app.state::<ChannelState>();
            let auth = app.state::<AuthState>();
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();

            // 1. 冷/陈旧快照：第一次 resolve 失败后调用 snapshot_push 一次并重试成功。
            let push_calls = Arc::new(AtomicUsize::new(0));
            let push_calls_c = push_calls.clone();
            let gw_core = gw_state.core.clone();
            let upstream_v1 = format!("{}/v1", upstream.uri());
            let hook: SnapshotPushHook = Arc::new(move || {
                let push_calls = push_calls_c.clone();
                let gw_core = gw_core.clone();
                let upstream_v1 = upstream_v1.clone();
                Box::pin(async move {
                    push_calls.fetch_add(1, Ordering::SeqCst);
                    let route_cold = EntryRoute {
                        base_url: upstream_v1,
                        model: "m_cold".into(),
                        api_key: Some("sk-rem-cold".into()),
                        auth: RouteAuth::Bearer,
                        provider_id: "p_cold".into(),
                        protocol: Some(Protocol::OpenAiChat),
                        route_id: "p_cold:m_cold".into(),
                        alias: "m_cold".into(),
                        ..EntryRoute::default()
                    };
                    let route_nokey = EntryRoute {
                        base_url: "https://api.deepseek.com/v1".into(),
                        model: "m_nokey".into(),
                        api_key: None,
                        auth: RouteAuth::Bearer,
                        provider_id: "p_nokey".into(),
                        protocol: Some(Protocol::OpenAiChat),
                        route_id: "p_nokey:m_nokey".into(),
                        alias: "m_nokey".into(),
                        ..EntryRoute::default()
                    };
                    let mut catalog = HashMap::new();
                    catalog.insert(
                        "p_cold:m_cold".into(),
                        CatalogEntry {
                            provider_id: "p_cold".into(),
                            model_id: "m_cold".into(),
                            slug: Some("m_cold".into()),
                            routes: [(Protocol::OpenAiChat, route_cold)].into_iter().collect(),
                            ..CatalogEntry::default()
                        },
                    );
                    catalog.insert(
                        "p_nokey:m_nokey".into(),
                        CatalogEntry {
                            provider_id: "p_nokey".into(),
                            model_id: "m_nokey".into(),
                            slug: Some("m_nokey".into()),
                            routes: [(Protocol::OpenAiChat, route_nokey)].into_iter().collect(),
                            ..CatalogEntry::default()
                        },
                    );
                    gw_core.swap_snapshot(RouteSnapshot::assemble(
                        HashMap::new(),
                        HashMap::new(),
                        catalog,
                        ScrubLevel::Minimal,
                        false,
                        config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
                    ));
                    Ok(())
                })
            });

            let (cfg, clients) = build_turn_deps_with_seams(
                app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "p_cold".into(),
                    model: "m_cold".into(),
                }),
                None,
                ByokRevalidateContext::default(),
                Some(hook.clone()),
                None,
            )
            .await
            .expect("compensating snapshot_push must populate snapshot and succeed");
            assert_eq!(push_calls.load(Ordering::SeqCst), 1);

            let (_tx, rx) = watch::channel(false);
            let mut stream = clients(&cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_cold".into(), "hi".into(), Vec::new()),
                    rx,
                )
                .await
                .unwrap();
            let mut txt = String::new();
            while let Some(ev) = stream.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    txt.push_str(&delta);
                }
            }
            drop(stream);
            assert_eq!(txt, "cold-refreshed-ok");

            // 2. 缺失凭据时不得透出裸 "credential_missing"，必须映射为精确哨兵 model_provider_no_api_key:<id>。
            let cred_hook: CredentialSentinelHook = Arc::new(|_, _, provider_id, model, scope| {
                assert_eq!(scope, kaya_core::net::proxy::ProxyScope::Models);
                Box::pin(async move {
                    let providers = crate::model_library::read_providers_async().await?;
                    crate::provider_chat::resolve_provider_chat_for_scope_with(
                        &providers,
                        &provider_id,
                        &model,
                        EmptyBearerSeams,
                        None,
                        None,
                        scope,
                    )
                    .await
                    .map(|_| ())
                })
            });
            let err = match build_turn_deps_with_seams(
                app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "p_nokey".into(),
                    model: "m_nokey".into(),
                }),
                None,
                ByokRevalidateContext::default(),
                Some(hook),
                Some(cred_hook),
            )
            .await
            {
                Ok(_) => panic!("missing credential must fail closed"),
                Err(e) => e,
            };
            assert_eq!(err, "model_provider_no_api_key:p_nokey");
            assert_eq!(push_calls.load(Ordering::SeqCst), 2);

            gw_state.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn build_turn_deps_library_handles_model_unsupported_recovery_and_push_errors() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let home_dir = PathBuf::from(std::env::var("HOME").unwrap());
            config::save_config(
                &home_dir,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                home_dir.clone(),
                "com.kaya.test.rem.rec".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let lib_dir = home_dir.join(".kaya");
            std::fs::create_dir_all(&lib_dir).unwrap();
            let lib_json = serde_json::json!({
                "version": 2,
                "providers": [
                    {
                        "id": "p_rec",
                        "name": "RecTest",
                        "chat": { "base_url": "https://api.deepseek.com/v1", "thinking": "auto", "enabled": true },
                        "models": [{ "id": "m_rec", "enabled": true }]
                    }
                ]
            });
            std::fs::write(
                lib_dir.join("model-library.json"),
                serde_json::to_vec(&lib_json).unwrap(),
            )
            .unwrap();

            let app = gateway_test_app(&home_dir);
            app.manage(gw);
            let llm = app.state::<LLMState>();
            let channel = app.state::<ChannelState>();
            let auth = app.state::<AuthState>();
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();

            // 1. model_unsupported（catalog_key_skipped）必须调用 ProxyScope::Models 哨兵诊断。
            let noop_push: SnapshotPushHook = Arc::new(|| Box::pin(async { Ok(()) }));
            let sentinel_hook: CredentialSentinelHook = Arc::new(|_, _, _, _, scope| {
                assert_eq!(scope, kaya_core::net::proxy::ProxyScope::Models);
                Box::pin(async { Err("oauth_expired".to_string()) })
            });
            let err = match build_turn_deps_with_seams(
                app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "p_rec".into(),
                    model: "m_rec".into(),
                }),
                None,
                ByokRevalidateContext::default(),
                Some(noop_push),
                Some(sentinel_hook),
            )
            .await
            {
                Ok(_) => panic!("model_unsupported + sentinel Err 必须返回哨兵"),
                Err(e) => e,
            };
            assert_eq!(err, "oauth_expired");

            // 2. check 返回 Ok(()) 但仍未就绪且曾发生非丢弃 push 错误时，必须透出该 push 错误。
            let failing_push_calls = Arc::new(AtomicUsize::new(0));
            let failing_push_calls_c = failing_push_calls.clone();
            let failing_push: SnapshotPushHook = Arc::new(move || {
                let n = failing_push_calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    if n == 1 {
                        Err("snapshot_push_io_failed".to_string())
                    } else {
                        Err(crate::gateway_tauri::SNAPSHOT_DISCARDED.to_string())
                    }
                })
            });
            let ok_hook: CredentialSentinelHook = Arc::new(|_, _, _, _, scope| {
                assert_eq!(scope, kaya_core::net::proxy::ProxyScope::Models);
                Box::pin(async { Ok(()) })
            });
            let err = match build_turn_deps_with_seams(
                app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "p_rec".into(),
                    model: "m_rec".into(),
                }),
                None,
                ByokRevalidateContext::default(),
                Some(failing_push),
                Some(ok_hook.clone()),
            )
            .await
            {
                Ok(_) => panic!("real push failure must propagate"),
                Err(e) => e,
            };
            assert_eq!(err, "snapshot_push_io_failed");
            assert_eq!(failing_push_calls.load(Ordering::SeqCst), 2);

            // 3. 首次 push 被 SNAPSHOT_DISCARDED，check Ok(()) 触发第二次 push 并成功恢复。
            let recover_calls = Arc::new(AtomicUsize::new(0));
            let recover_calls_c = recover_calls.clone();
            let gw_core = gw_state.core.clone();
            let recover_push: SnapshotPushHook = Arc::new(move || {
                let n = recover_calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                let gw_core = gw_core.clone();
                Box::pin(async move {
                    if n == 1 {
                        return Err(crate::gateway_tauri::SNAPSHOT_DISCARDED.to_string());
                    }
                    let route = EntryRoute {
                        base_url: "https://api.deepseek.com/v1".into(),
                        model: "m_rec".into(),
                        api_key: Some("sk-recovered".into()),
                        auth: RouteAuth::Bearer,
                        provider_id: "p_rec".into(),
                        protocol: Some(Protocol::OpenAiChat),
                        route_id: "p_rec:m_rec".into(),
                        alias: "m_rec".into(),
                        ..EntryRoute::default()
                    };
                    let mut catalog = HashMap::new();
                    catalog.insert(
                        "p_rec:m_rec".into(),
                        CatalogEntry {
                            provider_id: "p_rec".into(),
                            model_id: "m_rec".into(),
                            slug: Some("m_rec".into()),
                            routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                            ..CatalogEntry::default()
                        },
                    );
                    gw_core.swap_snapshot(RouteSnapshot::assemble(
                        HashMap::new(),
                        HashMap::new(),
                        catalog,
                        ScrubLevel::Minimal,
                        false,
                        config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
                    ));
                    Ok(())
                })
            });
            let _deps = build_turn_deps_with_seams(
                app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::LibraryProvider {
                    provider_id: "p_rec".into(),
                    model: "m_rec".into(),
                }),
                None,
                ByokRevalidateContext::default(),
                Some(recover_push),
                Some(ok_hook),
            )
            .await
            .expect("second snapshot_push after Ok check must recover route");
            assert_eq!(recover_calls.load(Ordering::SeqCst), 2);

            gw_state.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn remote_spa_send_authority_linearizes_commit_and_blocks_upstream_on_disable_logout_and_aba(
    ) {
        use kaya_core::gateway::state::{RefreshedBearer, RouteAuthHook};
        use kaya_core::net::proxy::{ProxyScope, SendGate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        let mk_snap = |user_id: &str| crate::auth_state::EntitlementSnapshot {
            user_id: user_id.into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: crate::auth_state::Plan::Monthly,
            status: crate::auth_state::Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
            verified_at: chrono::Utc::now(),
        };

        #[derive(Clone, Copy)]
        enum RevokeKind {
            RemoteDisable,
            Logout,
            AccountSwitchAba,
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            let model_hits = Arc::new(AtomicUsize::new(0));
            let model_hits_c = model_hits.clone();
            let return_401 = Arc::new(AtomicBool::new(false));
            let return_401_c = return_401.clone();
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .respond_with(move |_: &wiremock::Request| {
                    model_hits_c.fetch_add(1, Ordering::SeqCst);
                    if return_401_c.load(Ordering::SeqCst) {
                        ResponseTemplate::new(401)
                            .set_body_json(serde_json::json!({"error":{"message":"expired"}}))
                    } else {
                        sse_response("spa-ok")
                    }
                })
                .mount(&upstream)
                .await;

            let home_dir = PathBuf::from(std::env::var("HOME").unwrap());
            config::save_config(
                &home_dir,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                home_dir.clone(),
                "com.kaya.test.rem.auth".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let lib_dir = home_dir.join(".kaya");
            std::fs::create_dir_all(&lib_dir).unwrap();
            let store_path = lib_dir.join("model-library.json");
            let lib_json = serde_json::json!({
                "version": 2,
                "providers": [
                    {
                        "id": "p_oauth",
                        "name": "OAuthTest",
                        "preset_id": "kimi-code-plan-cn",
                        "auth_kind": "oauth",
                        "chat": { "base_url": "https://api.kimi.com/coding/v1", "thinking": "auto", "enabled": true },
                        "models": [{ "id": "m_oauth", "enabled": true }]
                    },
                    {
                        "id": "p_byok",
                        "name": "ByokTest",
                        "chat": { "base_url": format!("{}/v1", upstream.uri()), "thinking": "auto", "enabled": true },
                        "models": [{ "id": "m_byok", "enabled": true }]
                    }
                ]
            });
            std::fs::write(&store_path, serde_json::to_vec(&lib_json).unwrap()).unwrap();
            let oauth_provider = crate::model_library::read_providers(&store_path)
                .unwrap()
                .into_iter()
                .find(|p| p.id == "p_oauth")
                .unwrap();
            let oauth_extra_headers = crate::gateway_tauri::provider_extra_headers(&oauth_provider);

            let install_oauth_snapshot = |gw_core: &kaya_core::gateway::state::GatewayState, base_url: String| {
                let route_oauth = EntryRoute {
                    base_url,
                    model: "m_oauth".into(),
                    api_key: Some("tok-oauth-1".into()),
                    auth: RouteAuth::Bearer,
                    oauth_bearer: true,
                    oauth_preset_id: Some("kimi-code-plan-cn".into()),
                    provider_id: "p_oauth".into(),
                    protocol: Some(Protocol::OpenAiChat),
                    route_id: "p_oauth:m_oauth".into(),
                    alias: "m_oauth".into(),
                    extra_headers: oauth_extra_headers.clone(),
                    ..EntryRoute::default()
                };
                let mut catalog = HashMap::new();
                catalog.insert(
                    "p_oauth:m_oauth".into(),
                    CatalogEntry {
                        provider_id: "p_oauth".into(),
                        model_id: "m_oauth".into(),
                        slug: Some("m_oauth".into()),
                        routes: [(Protocol::OpenAiChat, route_oauth)].into_iter().collect(),
                        ..CatalogEntry::default()
                    },
                );
                gw_core.swap_snapshot(RouteSnapshot::assemble(
                    HashMap::new(),
                    HashMap::new(),
                    catalog,
                    ScrubLevel::Minimal,
                    false,
                    config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
                ));
            };
            install_oauth_snapshot(&gw.core, "https://api.kimi.com/coding/v1".into());

            let app = gateway_test_app(&home_dir);
            app.manage(gw);
            let llm = app.state::<LLMState>();
            let channel = app.state::<ChannelState>();
            let auth = app.state::<AuthState>();
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();

            let ok_sentinel: CredentialSentinelHook =
                Arc::new(|_, _, _, _, _| Box::pin(async { Ok(()) }));
            let noop_push: SnapshotPushHook = Arc::new(|| Box::pin(async { Ok(()) }));

            struct StaticKeyStore(HashMap<String, String>);
            impl crate::model_library::KeyStore for StaticKeyStore {
                fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
                    self.0.insert(key.to_string(), value.to_string());
                    Ok(())
                }
                fn delete(&mut self, key: &str) -> Result<(), String> {
                    self.0.remove(key);
                    Ok(())
                }
                fn get(&self, key: &str) -> Result<Option<String>, String> {
                    Ok(self.0.get(key).cloned())
                }
            }
            let key_store_factory: TestKeyStoreFactory = Arc::new(|| {
                let mut map = HashMap::new();
                map.insert("llm_api_key_p_byok".to_string(), "sk-byok-1".to_string());
                Box::new(StaticKeyStore(map))
            });
            let oauth_lookup: TestOAuthLookup = Arc::new(|_, _, _| {
                Ok(Some(kaya_core::oauth::OAuthTokenBundle {
                    access_token: "tok-oauth-1".to_string(),
                    refresh_token: "rt-oauth-1".to_string(),
                    expires_at: chrono::Utc::now().timestamp() + 3600,
                    device_id: "dev-test-1".to_string(),
                    account_id: None,
                }))
            });

            // 1. before_upstream_poll：Byok / LibraryProvider / Builtin 在
            //    remote_disable、登出与 A->B->A 切号时均被持锁权威拦截，模型与 OAuth 上游均为零请求。
            for kind in [
                RevokeKind::RemoteDisable,
                RevokeKind::Logout,
                RevokeKind::AccountSwitchAba,
            ] {
                for mode in ["byok", "library", "builtin"] {
                    model_hits.store(0, Ordering::SeqCst);
                    return_401.store(false, Ordering::SeqCst);
                    auth.replace_snapshot(Some(mk_snap("user-A"))).await;
                    *auth.chat_token_cache.lock() = Some((
                        Instant::now(),
                        "jwt-cached-user-A".into(),
                        auth.region(),
                        auth.staging.load(Ordering::Relaxed),
                    ));

                    let spa_epoch = Arc::new(AtomicU64::new(1));
                    let spa_enabled = Arc::new(AtomicBool::new(true));
                    let (spa_tx, spa_rx) = watch::channel(false);
                    let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
                    let cached: Arc<FastMutex<Option<CachedDynamicInbound>>> =
                        Arc::new(FastMutex::new(None));
                    let session_ticket = Arc::new(SessionRevocationTicket::always_live());

                    let spa_guard: Arc<dyn Fn() -> bool + Send + Sync> = {
                        let spa_enabled = spa_enabled.clone();
                        let spa_epoch = spa_epoch.clone();
                        let spa_rx = spa_rx.clone();
                        let session_ticket = session_ticket.clone();
                        Arc::new(move || {
                            session_ticket.is_live()
                                && !*spa_rx.borrow()
                                && spa_enabled.load(Ordering::Acquire)
                                && spa_epoch.load(Ordering::Acquire) == 1
                        })
                    };
                    let spa_authority: SendGate = {
                        let spa_shutdown = spa_shutdown.clone();
                        let spa_enabled = spa_enabled.clone();
                        let spa_epoch = spa_epoch.clone();
                        let spa_rx = spa_rx.clone();
                        let session_ticket = session_ticket.clone();
                        Arc::new(move |send| {
                            let _gate = spa_shutdown.lock();
                            if !session_ticket.is_live()
                                || *spa_rx.borrow()
                                || !spa_enabled.load(Ordering::Acquire)
                                || spa_epoch.load(Ordering::Acquire) != 1
                            {
                                return false;
                            }
                            send();
                            true
                        })
                    };

                    let chat_cfg = match mode {
                        "byok" => RemoteChatConfig::Byok {
                            provider_id: "p_byok".into(),
                            api_key: "sk-byok-1".into(),
                            base_url: format!("{}/v1", upstream.uri()),
                            model: "m_byok".into(),
                        },
                        "library" => RemoteChatConfig::LibraryProvider {
                            provider_id: "p_oauth".into(),
                            model: "m_oauth".into(),
                        },
                        _ => RemoteChatConfig::Builtin {
                            model: "deepseek-v4-flash".into(),
                        },
                    };
                    let byok_ctx = ByokRevalidateContext {
                        store_path: Some(store_path.clone()),
                        cached: cached.clone(),
                        spa_guard: Some(spa_guard),
                        spa_authority: Some(spa_authority),
                        session_ticket,
                        key_store_factory: Some(key_store_factory.clone()),
                        oauth_lookup: Some(oauth_lookup.clone()),
                        before_first_request_hook: None,
                        pre_send_hook: None,
                    };
                    let (cfg, clients) = build_turn_deps_with_seams(
                        app.handle(),
                        &llm,
                        &channel,
                        &auth,
                        Some(chat_cfg),
                        None,
                        byok_ctx,
                        Some(noop_push.clone()),
                        Some(ok_sentinel.clone()),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("mode={mode} build_turn_deps failed: {e}"));

                    // 在网关 before_upstream_poll 处触发撤销/登出/A->B->A 切号。
                    let hook_app = app.handle().clone();
                    let spa_epoch_h = spa_epoch.clone();
                    let spa_enabled_h = spa_enabled.clone();
                    let spa_shutdown_h = spa_shutdown.clone();
                    let cached_h = cached.clone();
                    gw_state
                        .core
                        .set_before_upstream_poll_hook(Some(Arc::new(move || match kind {
                            RevokeKind::RemoteDisable => {
                                revoke_spa_components(
                                    &spa_epoch_h,
                                    &spa_enabled_h,
                                    &spa_shutdown_h,
                                    &cached_h,
                                    None,
                                );
                            }
                            RevokeKind::Logout => {
                                let auth_s = hook_app.state::<AuthState>();
                                let mut snap = auth_s.snapshot.try_write().expect("auth write");
                                *snap = None;
                                auth_s.account_epoch.fetch_add(1, Ordering::SeqCst);
                                auth_s.login_generation.fetch_add(1, Ordering::SeqCst);
                            }
                            RevokeKind::AccountSwitchAba => {
                                let auth_s = hook_app.state::<AuthState>();
                                let mut snap = auth_s.snapshot.try_write().expect("auth write");
                                *snap = Some(mk_snap("user-B"));
                                auth_s.account_epoch.fetch_add(1, Ordering::SeqCst);
                                auth_s.login_generation.fetch_add(1, Ordering::SeqCst);
                                *snap = Some(mk_snap("user-A"));
                                auth_s.account_epoch.fetch_add(1, Ordering::SeqCst);
                                auth_s.login_generation.fetch_add(1, Ordering::SeqCst);
                            }
                        })));

                    let model_name = match mode {
                        "byok" => "m_byok",
                        "library" => "m_oauth",
                        _ => "deepseek-v4-flash",
                    };
                    let (_tx, rx) = watch::channel(false);
                    let failed = match clients(&cfg)
                        .stream_chat(
                            ChatRequest::one_shot(model_name.into(), "hi".into(), Vec::new()),
                            rx,
                        )
                        .await
                    {
                        Err(_) => true,
                        Ok(mut s) => {
                            let mut saw_err = false;
                            while let Some(ev) = s.next().await {
                                if ev.is_err() {
                                    saw_err = true;
                                    break;
                                }
                            }
                            saw_err
                        }
                    };
                    gw_state.core.set_before_upstream_poll_hook(None);
                    assert!(failed, "mode={mode} must fail closed after revocation");
                    assert_eq!(
                        model_hits.load(Ordering::SeqCst),
                        0,
                        "mode={mode} must send ZERO upstream model requests"
                    );
                }
            }

            // 2. before_transport_commit 锁线性化验证：提交点同时持有 spa_shutdown.lock() 与
            //    AuthState::builtin_auth_lock（与 revoke_spa_components / 登出 / 切号严格互斥）。
            model_hits.store(0, Ordering::SeqCst);
            return_401.store(false, Ordering::SeqCst);
            auth.replace_snapshot(Some(mk_snap("user-A"))).await;
            let spa_epoch = Arc::new(AtomicU64::new(1));
            let spa_enabled = Arc::new(AtomicBool::new(true));
            let (spa_tx, spa_rx) = watch::channel(false);
            let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
            let cached: Arc<FastMutex<Option<CachedDynamicInbound>>> =
                Arc::new(FastMutex::new(None));
            let session_ticket = Arc::new(SessionRevocationTicket::always_live());
            let spa_guard: Arc<dyn Fn() -> bool + Send + Sync> = {
                let spa_enabled = spa_enabled.clone();
                let spa_epoch = spa_epoch.clone();
                let spa_rx = spa_rx.clone();
                let session_ticket = session_ticket.clone();
                Arc::new(move || {
                    session_ticket.is_live()
                        && !*spa_rx.borrow()
                        && spa_enabled.load(Ordering::Acquire)
                        && spa_epoch.load(Ordering::Acquire) == 1
                })
            };
            let spa_authority: SendGate = {
                let spa_shutdown = spa_shutdown.clone();
                let spa_enabled = spa_enabled.clone();
                let spa_epoch = spa_epoch.clone();
                let spa_rx = spa_rx.clone();
                let session_ticket = session_ticket.clone();
                Arc::new(move |send| {
                    let _gate = spa_shutdown.lock();
                    if !session_ticket.is_live()
                        || *spa_rx.borrow()
                        || !spa_enabled.load(Ordering::Acquire)
                        || spa_epoch.load(Ordering::Acquire) != 1
                    {
                        return false;
                    }
                    send();
                    true
                })
            };

            let commit_saw_locks = Arc::new(AtomicBool::new(false));
            let commit_saw_locks_c = commit_saw_locks.clone();
            let spa_shutdown_c = spa_shutdown.clone();
            let app_c = app.handle().clone();
            gw_state
                .core
                .set_before_transport_commit_hook(Some(Arc::new(move || {
                    let spa_held = spa_shutdown_c.try_lock().is_none();
                    let auth_held = app_c.state::<AuthState>().snapshot.try_write().is_err();
                    if spa_held && auth_held {
                        commit_saw_locks_c.store(true, Ordering::SeqCst);
                    }
                })));
            let (cfg_commit, clients_commit) = build_turn_deps_with_seams(
                app.handle(),
                &llm,
                &channel,
                &auth,
                Some(RemoteChatConfig::Byok {
                    provider_id: "p_byok".into(),
                    api_key: "sk-byok-1".into(),
                    base_url: format!("{}/v1", upstream.uri()),
                    model: "m_byok".into(),
                }),
                None,
                ByokRevalidateContext {
                    store_path: Some(store_path.clone()),
                    cached: cached.clone(),
                    spa_guard: Some(spa_guard.clone()),
                    spa_authority: Some(spa_authority.clone()),
                    session_ticket: session_ticket.clone(),
                    key_store_factory: Some(key_store_factory.clone()),
                    oauth_lookup: Some(oauth_lookup.clone()),
                    before_first_request_hook: None,
                    pre_send_hook: None,
                },
                Some(noop_push.clone()),
                Some(ok_sentinel.clone()),
            )
            .await
            .unwrap();
            let (_tx, rx) = watch::channel(false);
            let mut s_ok = clients_commit(&cfg_commit)
                .stream_chat(
                    ChatRequest::one_shot("m_byok".into(), "hi".into(), Vec::new()),
                    rx,
                )
                .await
                .unwrap();
            while s_ok.next().await.is_some() {}
            gw_state.core.set_before_transport_commit_hook(None);
            assert!(
                commit_saw_locks.load(Ordering::SeqCst),
                "before_transport_commit must hold both spa_shutdown.lock() and ChatPrincipal auth lock"
            );

            // 3. LibraryProvider 401 OAuth 刷新路径：在 401 刷新权威进入前触发 remote_disable / 切号，
            //    SendGate 必须拒绝，OAuth 上游刷新与 401 重放均为零请求。
            struct GuardedOAuthHook {
                hook_called: Arc<AtomicUsize>,
                oauth_hits: Arc<AtomicUsize>,
                on_before_authority: Arc<dyn Fn() + Send + Sync>,
            }
            impl RouteAuthHook for GuardedOAuthHook {
                fn force_refresh_for_scope<'a>(
                    &'a self,
                    _route: &'a EntryRoute,
                    _rejected_token: &'a str,
                    _scope: ProxyScope,
                    authority: SendGate,
                ) -> futures::future::BoxFuture<'a, Result<RefreshedBearer, String>> {
                    Box::pin(async move {
                        self.hook_called.fetch_add(1, Ordering::SeqCst);
                        (self.on_before_authority)();
                        let allowed = authority(&mut || {
                            self.oauth_hits.fetch_add(1, Ordering::SeqCst);
                        });
                        if !allowed {
                            return Err("remote_spa_revoked".into());
                        }
                        Ok(RefreshedBearer {
                            token: "tok-oauth-2".into(),
                            account_id: None,
                        })
                    })
                }
                fn mark_expired<'a>(
                    &'a self,
                    _route: &'a EntryRoute,
                    _rejected_token: &'a str,
                ) -> futures::future::BoxFuture<'a, ()> {
                    Box::pin(async {})
                }
            }

            let local_v1 = format!("{}/v1", upstream.uri());
            let mut lib_local = lib_json.clone();
            lib_local["providers"][0]["chat"]["base_url"] = serde_json::json!(local_v1.clone());
            std::fs::write(&store_path, serde_json::to_vec(&lib_local).unwrap()).unwrap();
            install_oauth_snapshot(&gw_state.core, local_v1);
            for kind in [RevokeKind::RemoteDisable, RevokeKind::AccountSwitchAba] {
                model_hits.store(0, Ordering::SeqCst);
                return_401.store(true, Ordering::SeqCst);
                let hook_called = Arc::new(AtomicUsize::new(0));
                let oauth_hits = Arc::new(AtomicUsize::new(0));
                auth.replace_snapshot(Some(mk_snap("user-A"))).await;

                let spa_epoch = Arc::new(AtomicU64::new(1));
                let spa_enabled = Arc::new(AtomicBool::new(true));
                let (spa_tx, spa_rx) = watch::channel(false);
                let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
                let cached: Arc<FastMutex<Option<CachedDynamicInbound>>> =
                    Arc::new(FastMutex::new(None));
                let session_ticket = Arc::new(SessionRevocationTicket::always_live());
                let spa_authority: SendGate = {
                    let spa_shutdown = spa_shutdown.clone();
                    let spa_enabled = spa_enabled.clone();
                    let spa_epoch = spa_epoch.clone();
                    let spa_rx = spa_rx.clone();
                    let session_ticket = session_ticket.clone();
                    Arc::new(move |send| {
                        let _gate = spa_shutdown.lock();
                        if !session_ticket.is_live()
                            || *spa_rx.borrow()
                            || !spa_enabled.load(Ordering::Acquire)
                            || spa_epoch.load(Ordering::Acquire) != 1
                        {
                            return false;
                        }
                        send();
                        true
                    })
                };
                let hook_app = app.handle().clone();
                let spa_epoch_h = spa_epoch.clone();
                let spa_enabled_h = spa_enabled.clone();
                let spa_shutdown_h = spa_shutdown.clone();
                let cached_h = cached.clone();
                gw_state.core.set_auth_hook(Arc::new(GuardedOAuthHook {
                    hook_called: hook_called.clone(),
                    oauth_hits: oauth_hits.clone(),
                    on_before_authority: Arc::new(move || match kind {
                        RevokeKind::RemoteDisable => {
                            revoke_spa_components(
                                &spa_epoch_h,
                                &spa_enabled_h,
                                &spa_shutdown_h,
                                &cached_h,
                                None,
                            );
                        }
                        RevokeKind::AccountSwitchAba => {
                            let auth_s = hook_app.state::<AuthState>();
                            let mut snap = auth_s.snapshot.try_write().expect("auth write");
                            *snap = Some(mk_snap("user-B"));
                            auth_s.account_epoch.fetch_add(1, Ordering::SeqCst);
                            auth_s.login_generation.fetch_add(1, Ordering::SeqCst);
                            *snap = Some(mk_snap("user-A"));
                            auth_s.account_epoch.fetch_add(1, Ordering::SeqCst);
                            auth_s.login_generation.fetch_add(1, Ordering::SeqCst);
                        }
                        RevokeKind::Logout => unreachable!(),
                    }),
                }));

                // 本地 mock 上游返回 401 以验证 gateway 401 刷新路径收到的 SendGate 含完整 SPA + ChatPrincipal 权威。
                let (cfg_401, clients_401) = build_turn_deps_with_seams(
                    app.handle(),
                    &llm,
                    &channel,
                    &auth,
                    Some(RemoteChatConfig::LibraryProvider {
                        provider_id: "p_oauth".into(),
                        model: "m_oauth".into(),
                    }),
                    None,
                    ByokRevalidateContext {
                        store_path: None,
                        cached: cached.clone(),
                        spa_guard: None,
                        spa_authority: Some(spa_authority),
                        session_ticket,
                        key_store_factory: Some(key_store_factory.clone()),
                        oauth_lookup: Some(oauth_lookup.clone()),
                        before_first_request_hook: None,
                        pre_send_hook: None,
                    },
                    Some(noop_push.clone()),
                    Some(ok_sentinel.clone()),
                )
                .await
                .unwrap();
                let (_tx, rx) = watch::channel(false);
                if let Ok(mut s) = clients_401(&cfg_401)
                    .stream_chat(
                        ChatRequest::one_shot("m_oauth".into(), "hi".into(), Vec::new()),
                        rx,
                    )
                    .await
                {
                    while s.next().await.is_some() {}
                }
                assert_eq!(
                    hook_called.load(Ordering::SeqCst),
                    1,
                    "401 path must invoke RouteAuthHook::force_refresh_for_scope once"
                );
                assert_eq!(
                    oauth_hits.load(Ordering::SeqCst),
                    0,
                    "401 OAuth refresh must send ZERO upstream OAuth requests after SPA revoke/ABA"
                );
                assert_eq!(
                    model_hits.load(Ordering::SeqCst),
                    1,
                    "must NOT replay model request after 401 refresh authority rejected"
                );
            }

            gw_state.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[test]
    fn resolve_remote_gateway_client_recovers_stopped_gateway_and_preserves_owner_blocked() {
        use kaya_core::gateway::config::OwnerClaim;

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let home_dir = PathBuf::from(std::env::var("HOME").unwrap());
            config::save_config(
                &home_dir,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                home_dir.clone(),
                "com.kaya.test.remote_recover".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());

            let app = gateway_test_app(&home_dir);
            app.manage(gw);
            let auth = app.state::<AuthState>();
            auth.replace_snapshot(Some(crate::auth_state::EntitlementSnapshot {
                user_id: "usr_remote_recover".into(),
                provider: "wechat".into(),
                nickname: None,
                email: None,
                plan: crate::auth_state::Plan::Monthly,
                status: crate::auth_state::Status::Active,
                has_access: true,
                trial_started_at: None,
                trial_expires_at: None,
                subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
                verified_at: chrono::Utc::now(),
            }))
            .await;

            let mk_ctx = || ByokRevalidateContext {
                store_path: None,
                cached: Arc::new(FastMutex::new(None)),
                spa_guard: None,
                spa_authority: None,
                session_ticket: Arc::new(SessionRevocationTicket::always_live()),
                key_store_factory: None,
                oauth_lookup: None,
                before_first_request_hook: None,
                pre_send_hook: None,
            };
            let mk_cfg = || RemoteChatConfig::Byok {
                provider_id: "p_byok".into(),
                model: "m_byok".into(),
                base_url: "https://api.example.com/v1".into(),
                api_key: "sk-test-remote".into(),
            };

            let _client =
                resolve_remote_gateway_client(app.handle(), &auth, mk_cfg(), mk_ctx(), None, None)
                    .await
                    .expect("resolve_remote_gateway_client must recover stopped listener");
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();
            assert!(gw_state.live_endpoint().is_some());

            gw_state.stop_live_listener_for_test().await;
            match config::claim_owner(&home_dir, "com.kaya.other", 19744) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let err = match resolve_remote_gateway_client(
                app.handle(),
                &auth,
                mk_cfg(),
                mk_ctx(),
                None,
                None,
            )
            .await
            {
                Ok(_) => panic!("foreign owner must fail closed"),
                Err(err) => err,
            };
            assert_eq!(err, "gateway_owner_blocked:com.kaya.other");
            assert!(gw_state.live_endpoint().is_none());
        });
    }

    #[test]
    fn resolve_remote_gateway_client_binds_pre_recovery_principal_across_recovery_wait() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let home_dir = PathBuf::from(std::env::var("HOME").unwrap());
            config::save_config(
                &home_dir,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                home_dir.clone(),
                "com.kaya.test.remote_principal_recover".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());

            let app = gateway_test_app(&home_dir);
            app.manage(gw);
            let auth = app.state::<AuthState>();
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();

            let mk_snap = |user_id: &str, active: bool| crate::auth_state::EntitlementSnapshot {
                user_id: user_id.into(),
                provider: "wechat".into(),
                nickname: None,
                email: None,
                plan: crate::auth_state::Plan::Monthly,
                status: if active {
                    crate::auth_state::Status::Active
                } else {
                    crate::auth_state::Status::Expired
                },
                has_access: active,
                trial_started_at: None,
                trial_expires_at: None,
                subscription_expires_at: Some(
                    chrono::Utc::now()
                        + if active {
                            chrono::Duration::days(1)
                        } else {
                            chrono::Duration::days(-1)
                        },
                ),
                verified_at: chrono::Utc::now(),
            };
            let mk_ctx = || ByokRevalidateContext {
                store_path: None,
                cached: Arc::new(FastMutex::new(None)),
                spa_guard: None,
                spa_authority: None,
                session_ticket: Arc::new(SessionRevocationTicket::always_live()),
                key_store_factory: None,
                oauth_lookup: None,
                before_first_request_hook: None,
                pre_send_hook: None,
            };
            let builtin_cfg = || RemoteChatConfig::Builtin {
                model: "deepseek-v4-flash".into(),
            };

            // (a) 恢复前已失权：不得拉起已停止的网关监听。
            auth.replace_snapshot(Some(mk_snap("usr_remote_a", false)))
                .await;
            let pre_err = match resolve_remote_gateway_client(
                app.handle(),
                &auth,
                builtin_cfg(),
                mk_ctx(),
                None,
                None,
            )
            .await
            {
                Ok(_) => panic!("expired builtin remote request must fail closed"),
                Err(err) => err,
            };
            assert!(
                pre_err.starts_with("entitlement:"),
                "unexpected err: {pre_err}"
            );
            assert!(
                gw_state.live_endpoint().is_none(),
                "expired builtin remote request must not start stopped gateway listener"
            );

            // (b) 恢复等待期间同账号失权并恢复（builtin_paid_epoch 推进）、登录代际推进、环境代际切换与回绕、A->B->A 切号均必须拒绝。
            for mutation in [
                "paid_epoch_roundtrip",
                "login_gen_bump",
                "staging_flip",
                "staging_epoch_roundtrip",
                "account_aba",
            ] {
                gw_state.stop_live_listener_for_test().await;
                auth.staging.store(false, Ordering::Relaxed);
                auth.replace_snapshot(Some(mk_snap("usr_remote_a", true)))
                    .await;
                *auth.chat_token_cache.lock() = Some((
                    Instant::now(),
                    "jwt-remote-valid".into(),
                    auth.region(),
                    false,
                ));
                gw_state.set_boot_settled_for_test(false);

                let (res, ()) = tokio::join!(
                    resolve_remote_gateway_client(
                        app.handle(),
                        &auth,
                        builtin_cfg(),
                        mk_ctx(),
                        None,
                        None,
                    ),
                    async {
                        tokio::task::yield_now().await;
                        tokio::task::yield_now().await;
                        match mutation {
                            "paid_epoch_roundtrip" => {
                                auth.replace_snapshot(Some(mk_snap("usr_remote_a", false)))
                                    .await;
                                auth.replace_snapshot(Some(mk_snap("usr_remote_a", true)))
                                    .await;
                            }
                            "login_gen_bump" => {
                                auth.bump_login_generation();
                            }
                            "staging_flip" => {
                                auth.change_staging_for_test(true);
                                *auth.chat_token_cache.lock() = Some((
                                    Instant::now(),
                                    "jwt-remote-staging".into(),
                                    auth.region(),
                                    true,
                                ));
                            }
                            "staging_epoch_roundtrip" => {
                                auth.change_staging_for_test(true);
                                auth.change_staging_for_test(false);
                            }
                            "account_aba" => {
                                auth.replace_snapshot(Some(mk_snap("usr_remote_b", true)))
                                    .await;
                                auth.replace_snapshot(Some(mk_snap("usr_remote_a", true)))
                                    .await;
                                *auth.chat_token_cache.lock() = Some((
                                    Instant::now(),
                                    "jwt-remote-valid".into(),
                                    auth.region(),
                                    false,
                                ));
                            }
                            _ => unreachable!(),
                        }
                        gw_state.set_boot_settled_for_test(true);
                    }
                );
                let err = match res {
                    Ok(_) => {
                        panic!("mutation `{mutation}` during gateway recovery must fail closed")
                    }
                    Err(err) => err,
                };
                assert_eq!(err, "remote_spa_revoked", "mutation={mutation}");
            }


            // (b2) LibraryProvider 补偿重推（冷快照 push #1 与诊断后 push #2）前后必须复核入口 authenticated_authority（V3-A）。
            {
                let lib_dir = tempfile::tempdir().unwrap();
                let store_path = lib_dir.path().join("model-library.json");
                let lib_json = serde_json::json!({
                    "version": 2,
                    "providers": [
                        {
                            "id": "prov_remote_v3a",
                            "name": "Remote V3A",
                            "chat": { "base_url": "https://api.example.com/v1", "thinking": "auto", "enabled": true },
                            "models": [{ "id": "m-v3a", "enabled": true }]
                        }
                    ]
                });
                std::fs::write(&store_path, serde_json::to_vec(&lib_json).unwrap()).unwrap();

                auth.staging.store(false, Ordering::Relaxed);
                auth.replace_snapshot(Some(mk_snap("usr_remote_a", true)))
                    .await;
                if gw_state.live_endpoint().is_none() {
                    let _ = gw_state.start_live_listener_for_test().await.unwrap();
                }
                gw_state
                    .core
                    .swap_snapshot(kaya_core::gateway::state::RouteSnapshot::default());

                // Case 1: 入口与网关恢复通过后，在冷快照 push_snapshot #1 前失权 -> snapshot_push 与 credential_sentinel 均必须 0 次调用。
                let push_calls_1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let sentinel_calls_1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let gate_checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let gate_checks_c = gate_checks.clone();
                let spa_gate_1: kaya_core::net::proxy::SendGate = Arc::new(move |step| {
                    let n = gate_checks_c.fetch_add(1, Ordering::SeqCst);
                    if n < 3 {
                        step();
                        true
                    } else {
                        false
                    }
                });
                let mut ctx1 = mk_ctx();
                ctx1.store_path = Some(store_path.clone());
                ctx1.spa_authority = Some(spa_gate_1);
                let push_c1 = push_calls_1.clone();
                let sent_c1 = sentinel_calls_1.clone();
                let err1 = match resolve_remote_gateway_client(
                    app.handle(),
                    &auth,
                    RemoteChatConfig::LibraryProvider {
                        provider_id: "prov_remote_v3a".into(),
                        model: "m-v3a".into(),
                    },
                    ctx1,
                    Some(Arc::new(move || {
                        let push_c1 = push_c1.clone();
                        Box::pin(async move {
                            push_c1.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                    })),
                    Some(Arc::new(move |_, _, _, _, _| {
                        let sent_c1 = sent_c1.clone();
                        Box::pin(async move {
                            sent_c1.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                    })),
                )
                .await
                {
                    Ok(_) => panic!("revoked authority before push_snapshot #1 must fail closed"),
                    Err(e) => e,
                };
                assert_eq!(err1, "remote_spa_revoked");
                assert_eq!(
                    push_calls_1.load(Ordering::SeqCst),
                    0,
                    "revoked authority before cold-snapshot recovery must not invoke push_snapshot #1"
                );
                assert_eq!(
                    sentinel_calls_1.load(Ordering::SeqCst),
                    0,
                    "revoked authority before push_snapshot #1 must not invoke credential diagnostic"
                );

                // Case 2: push_snapshot #1 通过，但在异步 credential_sentinel 诊断期间 login_generation 推进 -> push_snapshot #2 必须被阻断（push_calls == 1）。
                let push_calls_2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut ctx2 = mk_ctx();
                ctx2.store_path = Some(store_path.clone());
                let push_c2 = push_calls_2.clone();
                let app_for_sentinel = app.handle().clone();
                let err2 = match resolve_remote_gateway_client(
                    app.handle(),
                    &auth,
                    RemoteChatConfig::LibraryProvider {
                        provider_id: "prov_remote_v3a".into(),
                        model: "m-v3a".into(),
                    },
                    ctx2,
                    Some(Arc::new(move || {
                        let push_c2 = push_c2.clone();
                        Box::pin(async move {
                            push_c2.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                    })),
                    Some(Arc::new(move |_, _, _, _, _| {
                        let app_s = app_for_sentinel.clone();
                        Box::pin(async move {
                            app_s.state::<AuthState>().bump_login_generation();
                            Ok(())
                        })
                    })),
                )
                .await
                {
                    Ok(_) => panic!("login generation bump during credential diagnostic must fail closed"),
                    Err(e) => e,
                };
                assert_eq!(err2, "remote_spa_revoked");
                assert_eq!(
                    push_calls_2.load(Ordering::SeqCst),
                    1,
                    "revoked authority during credential diagnostic must not invoke compensatory push_snapshot #2"
                );
            }

            // (c) 身份与环境全程不变时，停机恢复并成功构造客户端。
            gw_state.stop_live_listener_for_test().await;
            auth.staging.store(false, Ordering::Relaxed);
            auth.replace_snapshot(Some(mk_snap("usr_remote_a", true)))
                .await;
            *auth.chat_token_cache.lock() = Some((
                Instant::now(),
                "jwt-remote-valid".into(),
                auth.region(),
                false,
            ));
            let _ok_client = resolve_remote_gateway_client(
                app.handle(),
                &auth,
                builtin_cfg(),
                mk_ctx(),
                None,
                None,
            )
            .await
            .expect("unchanged paid identity must recover stopped gateway and resolve client");
            assert!(gw_state.live_endpoint().is_some());
            gw_state.stop_live_listener_for_test().await;
        });
    }
}
