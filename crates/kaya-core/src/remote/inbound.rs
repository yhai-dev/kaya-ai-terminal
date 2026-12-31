//! 远程上行命令帧分发器(Phase 1 任务 1-C,设计 §4.4 / §3.3)。
//!
//! `RemoteInbound` 把 SPA 经 relay 透传上来的 app 帧(`UpPayload::Cmd`)
//! 分发到本机既有管线与状态:
//!
//! - `chat_send` → 构造 `InboundMessage { kind: ChannelKind::Remote, … }`
//!   走 `channels::handle_inbound`(dedup / user_input_guard / 会话映射 /
//!   abort 注册 / 共享 TurnConfig 全量状态自动获得,0-A 已验证管线对
//!   kind=Remote 天然通用)。
//! - `grant_respond` → 写共享 control_grants / config_edit_grants
//!   (与桌面 `control_grant_respond` / `agent_config_edit_respond`
//!   同一份 store、同一套校验),再按 CardGrantResume 语义合成
//!   [host] 消息补一轮 turn(见「补回合」小节)。
//! - `agent_command` / `interaction_answer` → [`RemoteAgentControl`]
//!   端口(1-D 由 interaction_watch_tauri 的 watcher glue 实现;
//!   锁内复验 / 前台身份比对在实现侧,本层只做形状校验 fail-closed)。
//! - `agents_snapshot` / `snapshot_req` / `sessions_list` /
//!   `session_read` → [`RemoteSnapshotSource`] / [`RemoteSessionsSource`]
//!   端口取数组下行帧(snapshot 分页口径见 [`paginate_conversations`])。
//! - `chat_abort` / `chat_new` → 共享 abort 表 / ConversationStore。
//!
//! ## chat_id 语义(本任务拍板,注释即契约)
//!
//! IM 的 chat_id 是平台会话标识;远程没有平台会话,**chat_id =
//! conversation_id**:SPA 在 `chat_send.args.conversation_id` 里给出的
//! 会话 id 直接作为 `InboundMessage.chat_id`,会话映射即
//! `session_key("remote", conv_id) → conv_id` 的恒等映射(分发层在
//! 首次见到某 conv_id 时预置,见 [`RemoteInbound::ensure_identity_mapping`])。
//! 选它的理由:
//!
//! - 多端同看:两台 SPA 对同一 conversation_id 发言天然落到同一 conv
//!   (设计 §11.4 的 signal-prev 后到者赢由 handle_inbound 的 abort
//!   注册免费获得);若改用「每 client 一个 remote session id」,多端的
//!   同一对话会裂成多个 conv,违背设计 §2 的「多端同看一个 turn」。
//! - `conversation_id` 为空 = 新会话(协议注释语义):此时 chat_id 取
//!   `remote-new-<uuid>`(一次性占位,handle_inbound 建映射即开新
//!   conv);SPA 从下行 event 帧读到真实 conv id 后,后续发言应携带
//!   conversation_id 续上。
//!
//! ## agent_target 的落地方式(任务二选一拍板)
//!
//! `handle_inbound` 目前不接受结构化 agent_target(渠道侧 0-C 未动,
//! 本任务边界也不许碰 channels/),故绑定前缀在**分发层**用 0-C 下沉的
//! `llm::agent_binding::apply_agent_target_prefix` 拼到用户文本之前,
//! 再整体交给 handle_inbound。与桌面路径的差异:桌面前缀在 Rust 侧
//! scrub 之后拼接,这里前缀随文本一起过 guard —— 与 0-C 之前的桌面
//! 旧行为一致(前缀是机器生成的可信快照,guard 对它有理论误伤面但
//! 实践中不存在;协议 `AgentTargetRef` 的 label / recent_activity 均为
//! 可选:label 缺省时用 display_name 充当(2026-09-20 起 SPA 可携带
//! 桌面实例标签如 "Kimi Code #2"),recent_activity 缺省不附)。
//!
//! ## 补回合(grant_respond 批准后)
//!
//! 对齐 src-tauri channel_tauri.rs 的 CardGrantResume 语义(只读参照,
//! 这里是 kaya-core 内的远程版重写,差异见下):
//!
//! - grant 先写共享 store(批准/拒绝都清待决去重标记)→ 立即 ack;
//!   补回合是 fire-and-forget 的后台 task。
//! - 目标 conv 有在途 turn(共享 abort 表可查)→ 轮询等其结束再补
//!   (上限 [`REMOTE_RESUME_MAX_WAIT`] = 120s);等待期间远程被
//!   disable(shutdown 触发)→ 放弃;在途 turn 已自行消费授权
//!   (tui_control 专属:决议时刻后该 tab 有成功写入,
//!   `writer_store::has_write_since`)→ 不补。
//! - 去重按 (chat, tab) 粒度(tui_control;config_edit 无 tab 维度
//!   退化为 chat 级);Fire 出口按 chat 串行化(per-chat 锁 + 锁内
//!   复查在途),防同 chat 两张授权卡的补回合经 signal-prev 互踢。
//! - **与 CardGrantResume 的差异**:(1) 无渠道 stop/restart 的
//!   transport 生命周期,shutdown 来自 1-D 注入的 remote 实例开关;
//!   (2) tui_control 的补回合目标 chat 取 args.conversation_id
//!   (协议里它只对该类可选 —— 缺省时回退「唯一 remote 会话」启发式,
//!   照 mirror_target.rs 的 sole_key 先例;解析不到就不补,grant 已
//!   在共享 store,下一条用户消息自然吃到,语义安全);(3) 无 IM
//!   allowlist 复验(远程准入在 relay 鉴权层)。
//!
//! ## 带数据的响应帧(cmd 回执类)
//!
//! 0-B 初版 `DownPayload` 只有 event / agent_status / agent_event /
//! snapshot / ack / error 六种(设计 §3.3 下行帧清单),装不下
//! sessions_list / session_read / chat_new 的**带数据响应**与回合内
//! 提示;1-C 在分发层临时定形了四种扩展帧,2026-09-15 已吸收为
//! `DownPayload` 正式变体(protocol.rs,wire tripwire 锁形,本文件
//! 组帧全部走 typed 入口):
//!
//! - `DownPayload::SessionsList` — sessions_list 响应
//! - `DownPayload::SessionRead` — session_read 响应
//! - `DownPayload::ChatNew` — chat_new 响应(新会话 id)
//! - `DownPayload::Notice` — 回合内提示(截断提示 / 空文本引导等,
//!   由 [`RemoteNoticeTransport`] 转发)
//!
//! 约定(协议注释即契约):cmd 回执类响应帧的 **kind 与原 cmd 同名 +
//! 带 cmd_id 对账**(此约定下这几条命令不再另发 ack);notice 非命令
//! 响应,无 cmd_id。四帧语义上都是响应类,出站缓冲分级丢弃一律
//! 不丢(protocol.rs `is_droppable` 判别与测试覆盖)。
//!
//! ## 与 1-B 的协调
//!
//! event 帧的 generation(代次防护)由 1-B 的 event_sink / registry
//! 负责,本文件不产生 event 帧、不碰代次;下行出口只经
//! [`RemoteDownlink`](super::agent_sink::RemoteDownlink) 抽象
//! (agent_sink.rs),不依赖 1-B 的具体类型。远程 turn 的原始
//! LlmEvent 经 `handle_inbound` 的 `mirror_ui` 参数接出(构造时注入,
//! 1-D 装配 = 1-B 的 RemoteEventSink),**不过 IM 的有损渲染层**
//! (设计 §2)。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex as FastMutex;
use tokio::sync::{watch, Mutex};
use uuid::Uuid;

use crate::channels::dedup::MsgIdDedup;
use crate::channels::outbound::{ChannelTransport, TaggedUpdate};
use crate::channels::{handle_inbound, session_key, ChannelKind, ClientFactory, InboundMessage};
use crate::channels::{SessionMap, TurnConfig};
use crate::llm::agent_binding::{apply_agent_target_prefix, AgentTargetBinding};
use crate::llm::agent_events::LlmEventSink;
use crate::llm::conversation::ConversationStore;
use crate::llm::{config_edit_grants, control_grants};
use crate::pty::writer_store;

use super::agent_sink::{agent_status_frame, RemoteDownlink};
use super::protocol::{
    AckPayload, AgentCommandArgs, ChatAbortArgs, ChatNewPayload, ChatSendArgs, CmdFrame,
    ConversationMeta, DeviceInfo, DownPayload, ErrorPayload, GrantKind, GrantRespondArgs,
    InteractionAnswerArgs, NoticePayload, RemoteAgentStatusEntry, RemoteCmd, RemoteErrorCode,
    SessionReadArgs, SessionReadPayload, SessionsListPayload, SnapshotPayload, SnapshotReqArgs,
    UpPayload, MAX_FRAME_BYTES,
};

/// 共享 abort 表类型(handle_inbound 参数形态;1-D 与桌面/IM 共享同一份)。
pub type RemoteAbortFlags = Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>;

/// 补回合等待在途 turn 结束的上限(对齐 channel_tauri
/// DEFERRED_RESUME_MAX_WAIT):超时放弃 —— grant 已在共享 store,用户
/// 下一条消息自然吃到。
pub const REMOTE_RESUME_MAX_WAIT: Duration = Duration::from_secs(120);
/// 在途 turn 是否结束的轮询间隔(对齐 DEFERRED_RESUME_POLL)。
pub const REMOTE_RESUME_POLL: Duration = Duration::from_millis(500);

/// snapshot 单页 conversations 元信息的序列化预算:MAX_FRAME_BYTES
/// (256 KiB,协议 §8 帧上限)减去信封与帧内其它字段(tasks / device /
/// page 字段)的余量 16 KiB。逐条按序列化长度贪心打包,保证单帧
/// conversations 段不超预算(单条元信息约百字节,实际远低于上限)。
const SNAPSHOT_PAGE_BUDGET: usize = MAX_FRAME_BYTES - 16 * 1024;

/// snapshot 单帧 tasks 段的序列化预算(2026-09-15 review I4:tasks 此前
/// 无界,巨型任务清单会把整帧顶破 256 KiB → relay closed protocol)。
/// 取 SNAPSHOT_PAGE_BUDGET 预留的 16 KiB 余量中的 8 KiB(余下装
/// device / page 字段与信封框架,实际只用几百字节)。tasks 不分页
/// (低频小数据),超预算截断 + `tasks_truncated` 标记。
const SNAPSHOT_TASKS_BUDGET: usize = 8 * 1024;

/// session_read 单帧 events 段的序列化预算(2026-09-15 review I1:
/// events 此前无预算,长会话的 session_read 响应帧超 256 KiB → relay
/// closed protocol → SPA 重试同一命令再顶破,livelock)。与
/// SNAPSHOT_PAGE_BUDGET 同口径:MAX_FRAME_BYTES 减 16 KiB 余量。
const SESSION_READ_BUDGET: usize = MAX_FRAME_BYTES - 16 * 1024;

/// sessions_list 单帧 sessions 段的序列化预算(2026-09-15 review R2:
/// 重度用户会话清单无限增长,~150 B/条 × ~1700 条即顶破 256 KiB →
/// 超帧在出站队列入队处被拒(FrameTooLarge)→ 静默丢帧、SPA 无响应
/// 超时。同口径:MAX_FRAME_BYTES 减 16 KiB 余量,截断 +
/// `truncated` / `total_sessions` 标记)。
const SESSIONS_LIST_BUDGET: usize = MAX_FRAME_BYTES - 16 * 1024;

/// 值列表按序列化长度贪心装进预算,返回 (装下的前缀, 是否截断)。
/// 装不下的第一条即截断(其后的不再尝试 —— 保持顺序前缀语义);
/// 单条自身超预算时同样截断(不拆单条 Value),空前缀 + truncated=true
/// 是合法结果。
fn fit_values_within_budget(
    values: Vec<serde_json::Value>,
    budget: usize,
) -> (Vec<serde_json::Value>, bool) {
    let mut used = 2usize; // "[]" 的起括号
    let mut out = Vec::new();
    for v in values {
        let entry_len = serde_json::to_string(&v)
            .map(|s| s.len())
            .unwrap_or(usize::MAX)
            + 1;
        if used + entry_len > budget {
            return (out, true);
        }
        used += entry_len;
        out.push(v);
    }
    (out, false)
}

// ─── 注入端口(1-D 实现)────────────────────────────────────────────────────

/// 受控写入的最终准入复验；生产端须在写域与 writer 锁内，正文和提交前调用。
pub type AgentCommandValidator = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// agent 控制端口(`agent_command` / `interaction_answer`)。
/// 1-D 由 interaction_watch_tauri 的 watcher glue 实现:写前复验
/// (tab 存活 / 前台白名单 agent / 绑定 agentId 身份比对 / 菜单仍在
/// 画面)与原子写入在实现侧;本层只做形状校验,fail-closed。
#[async_trait]
pub trait RemoteAgentControl: Send + Sync + 'static {
    /// 等价桌面 `agent_command`:把 text 写入目标 tab 的 agent 输入行
    /// 并回车(agent_id 做前台身份比对,不一致必须 Err)。
    async fn agent_command(&self, tab_id: &str, text: &str, agent_id: &str) -> Result<(), String>;
    /// 未实现验证口的装配不得降级为普通写入；原 agent_command 调用语义不变。
    async fn agent_command_validated(
        &self,
        _tab_id: &str,
        _text: &str,
        _agent_id: &str,
        _generation: Option<&str>,
        _validate: AgentCommandValidator,
    ) -> Result<(), String> {
        Err("peer_agent_send_failed".into())
    }
    /// 等价桌面 `interaction_answer`:把菜单数字键写回 TUI
    /// (key 的合法性已在分发层校验过 1-9 单字符;菜单复验在实现侧)。
    async fn interaction_answer(&self, tab_id: &str, key: &str) -> Result<(), String>;
    /// 未实现验证口的装配不得降级为普通写入；原 interaction_answer 调用语义不变。
    async fn interaction_answer_validated(
        &self,
        _tab_id: &str,
        _key: &str,
        _validate: AgentCommandValidator,
    ) -> Result<(), String> {
        Err("peer_agent_send_failed".into())
    }
}

/// snapshot 帧的数据投影(conversations 只含元信息,设计 §3.3 分页口径)。
#[derive(Clone, Debug, Default)]
pub struct RemoteSnapshotData {
    pub conversations: Vec<ConversationMeta>,
    /// 任务清单只读投影(v1 只读,形状随前端 store 投影)。
    pub tasks: Vec<serde_json::Value>,
    pub coding_mode: bool,
}

/// 视图快照端口(`agents_snapshot` / `snapshot_req`)。1-D 实现:
/// agent_status 来自 watcher / running-agents 注册表(等价桌面
/// `agent_status_snapshot`),snapshot_data 来自会话列表投影 +
/// shared_tasks + coding 总闸。
#[async_trait]
pub trait RemoteSnapshotSource: Send + Sync + 'static {
    async fn agent_status(&self) -> Result<Vec<RemoteAgentStatusEntry>, String>;
    async fn snapshot_data(&self) -> Result<RemoteSnapshotData, String>;
}

/// 历史会话端口(`sessions_list` / `session_read`)。1-D 用 audit io
/// (`list_sessions_in` / `read_session_in`)实现;返回值是已序列化的
/// 投影(SessionMeta / 事件 JSON),本层原样组帧。
#[async_trait]
pub trait RemoteSessionsSource: Send + Sync + 'static {
    async fn list_sessions(&self) -> Result<Vec<serde_json::Value>, String>;
    async fn read_session(&self, session_id: &str) -> Result<Vec<serde_json::Value>, String>;
}

// ─── 分发器 ────────────────────────────────────────────────────────────────

/// `RemoteInbound::new` 的依赖包(1-D 装配;与 channel_tauri 装配
/// TurnConfig + 共享句柄的方式同构)。
pub struct RemoteInboundDeps {
    /// 会话映射(与 IM 同一张 sessions.json;remote: 前缀天然隔离)。
    pub sessions: Arc<Mutex<SessionMap>>,
    pub conversations: ConversationStore,
    pub dedup: Arc<Mutex<MsgIdDedup>>,
    /// 在途 turn abort 表(与桌面/IM 共享,signal-prev 与「查在途」同源)。
    pub abort_flags: RemoteAbortFlags,
    /// 一轮远程 turn 的 LLM 配置快照(0-E resolve_remote_chat_config
    /// 的产物;control_grants / config_edit_grants / terminal_writers
    /// 等共享 store 随它进入)。
    pub cfg: TurnConfig,
    pub clients: ClientFactory,
    /// 下行帧出口(1-D 用 relay_client 出站缓冲实现)。
    pub downlink: Arc<dyn RemoteDownlink>,
    /// 远程 turn 的原始 LlmEvent 出口(1-D 装配 = 1-B 的
    /// RemoteEventSink;经 handle_inbound mirror_ui 接入)。
    pub event_sink: Arc<dyn LlmEventSink>,
    /// snapshot 帧的设备自描述(1-D 从 device_path_for(home) 注入)。
    pub device: DeviceInfo,
    /// 端口:None = 未接线,对应命令回 error internal(fail closed)。
    pub agent_control: Option<Arc<dyn RemoteAgentControl>>,
    pub snapshot_source: Option<Arc<dyn RemoteSnapshotSource>>,
    pub sessions_source: Option<Arc<dyn RemoteSessionsSource>>,
    /// remote 业务关闭信号(disable / 应用退出):停止接收新命令并放弃补回合。
    /// 与 transport 的关闭分离,等终止帧 ACK 期间也不得继续受理业务。
    pub shutdown: watch::Receiver<bool>,
    /// 补回合等待参数(生产用 REMOTE_RESUME_* 常量;测试注入小值,
    /// 延迟等待不做绝对墙钟断言)。
    pub resume_max_wait: Duration,
    pub resume_poll: Duration,
}

const REJECT_LOG_COOLDOWN: Duration = Duration::from_secs(30);
const REJECT_LOG_MAX_KEYS: usize = 64;

/// 拒收帧的闭集分类器：只输出编译期静态已知命令名、`"peer"` 或 `"unknown"`，
/// 杜绝攻击者可控的未校验字符串落入本地日志或借不同随机键撑爆限流缓存。
fn classify_rejected_frame_kind(frame: &super::protocol::AppFrame) -> &'static str {
    match frame.payload.get("cmd").and_then(|v| v.as_str()) {
        Some("chat_send") => "chat_send",
        Some("chat_abort") => "chat_abort",
        Some("chat_new") => "chat_new",
        Some("agents_snapshot") => "agents_snapshot",
        Some("grant_respond") => "grant_respond",
        Some("agent_command") => "agent_command",
        Some("interaction_answer") => "interaction_answer",
        Some("sessions_list") => "sessions_list",
        Some("session_read") => "session_read",
        Some("snapshot_req") => "snapshot_req",
        Some("ping") => "ping",
        _ if frame.payload.get("kind").and_then(|v| v.as_str()) == Some("peer") => "peer",
        _ => "unknown",
    }
}

#[derive(Default)]
struct RejectLogThrottle {
    seen: HashMap<(&'static str, &'static str), Instant>,
}

impl RejectLogThrottle {
    fn should_log(&mut self, event: &'static str, kind: &'static str) -> bool {
        let now = Instant::now();
        if self.seen.len() >= REJECT_LOG_MAX_KEYS {
            self.seen
                .retain(|_, ts| now.saturating_duration_since(*ts) < REJECT_LOG_COOLDOWN);
            if self.seen.len() >= REJECT_LOG_MAX_KEYS {
                self.seen.clear();
            }
        }
        let key = (event, kind);
        if let Some(prev) = self.seen.get(&key) {
            if now.saturating_duration_since(*prev) < REJECT_LOG_COOLDOWN {
                return false;
            }
        }
        self.seen.insert(key, now);
        true
    }
}

struct DeferredKeyGuard {
    keys: Arc<StdMutex<HashSet<String>>>,
    key: String,
}

impl Drop for DeferredKeyGuard {
    fn drop(&mut self) {
        let mut guard = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.key);
    }
}

#[cfg(test)]
type BeforeGrantCommitHook =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// 逐回合创建独立 `LlmEventSink` 的工厂：每次 `RemoteInbound::run_chat` 启动新 turn 时调用，
/// 使同 SPA 代次内先后重叠的 turn 绑定各自的不可变事件下沉身份。
pub type TurnEventSinkFactory = Arc<dyn Fn() -> Arc<dyn LlmEventSink> + Send + Sync>;

/// 远程上行命令分发器。全部状态经 Arc 共享,Clone 廉价(补回合 task
/// 持有克隆句柄)。
#[derive(Clone)]
pub struct RemoteInbound {
    sessions: Arc<Mutex<SessionMap>>,
    conversations: ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: RemoteAbortFlags,
    cfg: TurnConfig,
    clients: ClientFactory,
    downlink: Arc<dyn RemoteDownlink>,
    event_sink: Arc<dyn LlmEventSink>,
    turn_event_sink_factory: Option<TurnEventSinkFactory>,
    device: DeviceInfo,
    agent_control: Option<Arc<dyn RemoteAgentControl>>,
    snapshot_source: Option<Arc<dyn RemoteSnapshotSource>>,
    sessions_source: Option<Arc<dyn RemoteSessionsSource>>,
    shutdown: watch::Receiver<bool>,
    /// 与 `remote_tauri::revoke_spa_components` 共享的可选同步关停门锁。
    shutdown_gate: Option<Arc<FastMutex<watch::Sender<bool>>>>,
    /// 可选实时 SPA 活性检查（如 `spa_enabled && spa_epoch == expected`）。
    spa_is_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    resume_max_wait: Duration,
    resume_poll: Duration,
    /// 等待中的补回合去重表((chat, tab) 粒度;RAII Drop guard 退出时移除)。
    deferred_keys: Arc<StdMutex<HashSet<String>>>,
    /// per-chat 补回合串行锁表(对齐 channel_tauri ConvSerialize;
    /// 条目只增不删,单实例生命周期内 chat 数有界)。
    serializer: Arc<ConvSerialize>,
    /// 拒收日志去重限流（防重放/伪造帧刷爆本地日志）。
    reject_log: Arc<FastMutex<RejectLogThrottle>>,
    #[cfg(test)]
    before_grant_commit_hook: Option<BeforeGrantCommitHook>,
}

impl RemoteInbound {
    pub fn new(mut deps: RemoteInboundDeps) -> Self {
        // SPA 接入本机时保持单跳约定：SPA 可直连同房间任意设备，不做本机→远端两跳代理。
        deps.cfg.remote_bridge = None;
        Self {
            sessions: deps.sessions,
            conversations: deps.conversations,
            dedup: deps.dedup,
            abort_flags: deps.abort_flags,
            cfg: deps.cfg,
            clients: deps.clients,
            downlink: deps.downlink,
            event_sink: deps.event_sink,
            turn_event_sink_factory: None,
            device: deps.device,
            agent_control: deps.agent_control,
            snapshot_source: deps.snapshot_source,
            sessions_source: deps.sessions_source,
            shutdown: deps.shutdown,
            shutdown_gate: None,
            spa_is_live: None,
            resume_max_wait: deps.resume_max_wait,
            resume_poll: deps.resume_poll,
            deferred_keys: Arc::new(StdMutex::new(HashSet::new())),
            serializer: Arc::new(ConvSerialize::default()),
            reject_log: Arc::new(FastMutex::new(RejectLogThrottle::default())),
            #[cfg(test)]
            before_grant_commit_hook: None,
        }
    }

    /// 注入与 `remote_tauri::revoke_spa_components` 共享的同步关停门锁，
    /// 保证授权落盘与 SPA 撤销之间原子互斥，消除 TOCTOU 竞态窗口。
    pub fn with_shutdown_gate(mut self, gate: Arc<FastMutex<watch::Sender<bool>>>) -> Self {
        self.shutdown_gate = Some(gate);
        self
    }

    /// 注入实时 SPA 活性检查谓词，在 `shutdown_gate` 锁内与 `shutdown` 联合复验。
    pub fn with_spa_live_check(mut self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.spa_is_live = Some(check);
        self
    }

    /// 注入逐回合事件出口工厂：每次 `run_chat` 分配独立的 `LlmEventSink`（未设置时回退共享 `event_sink`）。
    pub fn with_turn_event_sink_factory(mut self, factory: TurnEventSinkFactory) -> Self {
        self.turn_event_sink_factory = Some(factory);
        self
    }

    #[cfg(test)]
    fn with_before_grant_commit_hook(mut self, hook: BeforeGrantCommitHook) -> Self {
        self.before_grant_commit_hook = Some(hook);
        self
    }

    fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow() || self.spa_is_live.as_ref().is_some_and(|g| !g())
    }

    fn inbound_gate(&self) -> crate::channels::inbound::InboundRevocationGate {
        crate::channels::inbound::InboundRevocationGate::new(
            self.shutdown.clone(),
            self.shutdown_gate.clone(),
            self.spa_is_live.clone(),
        )
    }

    /// 获取同步关停闸门互斥守卫：仅在未停机且 SPA 存活时返回 `Some(guard)`，
    /// 供跨多表提交（如 `ConversationStore::create_with_guard`）在同步临界区内持续持锁。
    fn lock_if_not_shutdown(&self) -> Option<crate::channels::inbound::RevocationCommitGuard<'_>> {
        if let Some(ref gate) = self.shutdown_gate {
            let guard = gate.lock();
            if *self.shutdown.borrow() || self.spa_is_live.as_ref().is_some_and(|g| !g()) {
                return None;
            }
            Some(crate::channels::inbound::RevocationCommitGuard::from_guard(
                guard,
            ))
        } else {
            if self.is_shutdown() {
                return None;
            }
            Some(crate::channels::inbound::RevocationCommitGuard::unlocked())
        }
    }

    /// 在同步关停闸门保护下原子复查并提交状态；若已停机或 SPA 失活则不执行 `f` 并返回 `None`。
    fn commit_if_not_shutdown<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.lock_if_not_shutdown()?;
        Some(f())
    }

    fn send_downlink(&self, payload: &DownPayload) {
        if self.is_shutdown() {
            return;
        }
        self.downlink.send_payload(payload);
    }

    async fn log_rejected(&self, event: &'static str, frame: &super::protocol::AppFrame) {
        let kind = classify_rejected_frame_kind(frame);
        if self.reject_log.lock().should_log(event, kind) {
            let _ = crate::app_log::io::append_line(
                "remote",
                "warn",
                serde_json::json!({ "event": event, "kind": kind }),
            )
            .await;
        }
    }

    /// 分发一条上行 app 帧。任何失败都收敛为 error 帧 —
    /// **fail closed,绝不 panic**(未知 cmd / 缺字段 / 类型错误 /
    /// 端口缺席一律 error,不猜、不崩)。
    pub async fn dispatch(&self, frame: &super::protocol::AppFrame) {
        if self.is_shutdown() {
            return;
        }
        // P0 正白名单隔离：SPA 上行必须同时满足 `from_device_id.is_none()` 与
        // `from_client_id.is_some()`（非空白）；否则静默拒收且不广播任何回复帧。
        if frame.from_device_id.is_some() {
            self.log_rejected("remote_device_frame_rejected", frame)
                .await;
            return;
        }
        let has_valid_client = frame
            .from_client_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if !has_valid_client {
            self.log_rejected("remote_missing_client_id_rejected", frame)
                .await;
            return;
        }
        if self.is_shutdown() {
            return;
        }
        let raw_cmd_id = frame
            .payload
            .get("cmd_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let parsed: Result<UpPayload, _> = serde_json::from_value(frame.payload.clone());
        match parsed {
            Ok(UpPayload::Cmd(CmdFrame { cmd_id, cmd })) => {
                self.dispatch_cmd(&cmd_id, cmd, frame).await;
            }
            Err(e) => {
                self.error(
                    &raw_cmd_id,
                    RemoteErrorCode::Invalid,
                    format!("无法解析的命令帧: {e}"),
                );
            }
        }
    }

    async fn dispatch_cmd(&self, cmd_id: &str, cmd: RemoteCmd, frame: &super::protocol::AppFrame) {
        if self.is_shutdown() {
            return;
        }
        let sender = frame
            .from_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("remote")
            .to_string();
        match cmd {
            RemoteCmd::Ping => self.ack(cmd_id),
            RemoteCmd::ChatSend(args) => self.chat_send(cmd_id, args, sender).await,
            RemoteCmd::ChatAbort(args) => self.chat_abort(cmd_id, args).await,
            RemoteCmd::ChatNew => self.chat_new(cmd_id).await,
            RemoteCmd::AgentsSnapshot => self.agents_snapshot(cmd_id).await,
            RemoteCmd::SnapshotReq(args) => self.snapshot_req(cmd_id, args).await,
            RemoteCmd::SessionsList => self.sessions_list(cmd_id).await,
            RemoteCmd::SessionRead(args) => self.session_read(cmd_id, args).await,
            RemoteCmd::GrantRespond(args) => self.grant_respond(cmd_id, args, sender).await,
            RemoteCmd::AgentCommand(args) => self.agent_command(cmd_id, args).await,
            RemoteCmd::InteractionAnswer(args) => self.interaction_answer(cmd_id, args).await,
        }
    }

    // ─── chat_send / chat_abort / chat_new ───

    async fn chat_send(&self, cmd_id: &str, args: ChatSendArgs, sender: String) {
        if self.is_shutdown() {
            return;
        }
        if args.user_text.trim().is_empty() {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "chat_send: user_text 为空",
            );
        }
        // 绑定前缀在分发层拼接(handle_inbound 不接受结构化
        // agent_target,见模块头「agent_target 的落地方式」)。
        let binding = args.agent_target.map(|t| {
            // label 是可选增量字段(2026-09-20):旧 SPA 不带(或带了
            // 空白串)时回退 display_name 充当(与此前行为一致)。
            let label = t
                .label
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| t.display_name.clone());
            // v2.4.0(2026-09-23,Task 8):recent_activity 从统一注册表
            // 回填(此前硬编码 None)。终审 M2(同日)起远程侧 TurnConfig
            // 的 agent_registry 已接线为桌面共享实例,回填随接线激活。
            let recent_activity = crate::llm::agent_situation::recent_activity_from_registry(
                self.cfg.agent_registry.as_ref(),
                &t.tab_id,
            );
            AgentTargetBinding {
                tab_id: t.tab_id,
                agent_id: t.agent_id,
                label,
                display_name: t.display_name,
                recent_activity,
                device_id: None,
                device_name: None,
                generation: None,
            }
        });
        let text = apply_agent_target_prefix(
            &args.user_text,
            binding.as_ref(),
            chrono::Utc::now().timestamp_millis(),
            self.cfg.locale,
        );
        let chat_id = match args.conversation_id {
            Some(conv) if !conv.trim().is_empty() => {
                if conv != conv.trim() {
                    return self.error(
                        cmd_id,
                        RemoteErrorCode::Invalid,
                        "chat_send: conversation_id 含前后空白",
                    );
                }
                if let Err(e) = crate::audit::io::validate_session_id(&conv) {
                    return self.error(cmd_id, RemoteErrorCode::Invalid, e);
                }
                if !self.ensure_identity_mapping(&conv).await {
                    return;
                }
                conv
            }
            _ => format!("remote-new-{}", Uuid::new_v4().simple()),
        };
        if self.is_shutdown() {
            return;
        }
        match self.run_chat(cmd_id, chat_id, text, sender).await {
            Ok(()) => self.ack(cmd_id),
            Err(e) => {
                if e != "remote_shutdown" && !self.is_shutdown() {
                    self.error(cmd_id, RemoteErrorCode::Internal, e);
                }
            }
        }
    }

    async fn chat_abort(&self, cmd_id: &str, args: ChatAbortArgs) {
        if self.is_shutdown() {
            return;
        }
        let conv = args.conversation_id.trim();
        if conv.is_empty() {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "chat_abort: conversation_id 为空",
            );
        }
        if args.conversation_id != conv {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "chat_abort: conversation_id 含前后空白",
            );
        }
        if let Err(e) = crate::audit::io::validate_session_id(conv) {
            return self.error(cmd_id, RemoteErrorCode::Invalid, e);
        }
        if self.is_shutdown() {
            return;
        }
        // 幂等(对齐桌面 llm_abort):没有在途 turn 也 ack;写入受同步关停门控保护。
        let flags = self.abort_flags.lock().await;
        let Some(()) = self.commit_if_not_shutdown(|| {
            if let Some(sender) = flags.get(conv) {
                let _ = sender.send_replace(true);
            }
        }) else {
            return;
        };
        drop(flags);
        self.ack(cmd_id);
    }

    async fn chat_new(&self, cmd_id: &str) {
        if self.is_shutdown() {
            return;
        }
        // 原子配对建会话与恒等映射：持续持 shutdown_gate 覆盖 sessions.put 与 ConversationStore 插入，
        // 关停/撤销瞬间既不留孤儿会话也不写映射。
        let conv_id = {
            let mut sessions = self.sessions.lock().await;
            self.conversations
                .create_with_guard(|id| {
                    let guard = self.lock_if_not_shutdown()?;
                    let key = session_key(ChannelKind::Remote, id);
                    if sessions.get(&key).is_none() {
                        sessions.put(&key, id.to_string());
                    }
                    Some(guard)
                })
                .await
        };
        let Some(conv_id) = conv_id else {
            return;
        };
        if self.is_shutdown() {
            return;
        }
        self.spawn_sessions_flush();
        // 响应帧(kind 与 cmd 同名 + cmd_id 对账,不再另发 ack;
        // 见模块头「带数据的响应帧」)。
        self.send_downlink(&DownPayload::ChatNew(ChatNewPayload {
            cmd_id: cmd_id.to_string(),
            conversation_id: conv_id,
        }));
    }

    /// 走 `handle_inbound` 起一轮远程 turn:msg_id = cmd_id(dedup
    /// 拒重断线重投);mirror_ui 接原始 LlmEvent(不过 IM 有损渲染);
    /// ChannelTransport 侧是 [`RemoteNoticeTransport`](有损更新丢弃,
    /// 提示类文本转 notice 帧)。
    async fn run_chat(
        &self,
        msg_id: &str,
        chat_id: String,
        text: String,
        sender: String,
    ) -> Result<(), String> {
        if self.is_shutdown() {
            return Err("remote_shutdown".into());
        }
        let msg = InboundMessage {
            kind: ChannelKind::Remote,
            chat_id,
            msg_id: msg_id.to_string(),
            text,
            sender,
        };
        let mut cfg = self.cfg.clone();
        cfg.remote_bridge = None;
        cfg.inbound_gate = Some(self.inbound_gate());
        let transport: Arc<dyn ChannelTransport> = Arc::new(RemoteNoticeTransport {
            downlink: self.downlink.clone(),
            shutdown: self.shutdown.clone(),
            spa_is_live: self.spa_is_live.clone(),
        });
        if self.is_shutdown() {
            return Err("remote_shutdown".into());
        }
        let turn_sink = self
            .turn_event_sink_factory
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(|| self.event_sink.clone());
        handle_inbound(
            msg,
            self.sessions.clone(),
            self.conversations.clone(),
            self.dedup.clone(),
            self.abort_flags.clone(),
            cfg,
            self.clients.clone(),
            transport,
            Some(turn_sink),
        )
        .await
    }

    fn spawn_sessions_flush(&self) {
        let sessions = self.sessions.clone();
        let shutdown = self.shutdown.clone();
        let spa_is_live = self.spa_is_live.clone();
        tokio::spawn(async move {
            if *shutdown.borrow() || spa_is_live.as_ref().is_some_and(|g| !g()) {
                return;
            }
            if let Err(e) = sessions.lock().await.flush().await {
                // 与 handle_inbound 的 sessions_flush_failed 同口径
                // 留痕(此前 `let _ =` 静默吞掉,flush 失败零观测)。
                let _ = crate::app_log::io::append_line(
                    "remote",
                    "warn",
                    serde_json::json!({ "event": "sessions_flush_failed", "error": e }),
                )
                .await;
            }
        });
    }

    /// 预置 `remote:<conv_id> → conv_id` 恒等映射(chat_id =
    /// conversation_id 语义,见模块头)。已有映射不动(哪怕是别的
    /// 值 —— 按构造不会发生,fail-safe 不覆盖)。新建即触发 flush
    /// (照 handle_inbound 的「建映射即 flush」先例,崩溃窗口压到最小)。
    async fn ensure_identity_mapping(&self, conv_id: &str) -> bool {
        if self.is_shutdown() {
            return false;
        }
        let key = session_key(ChannelKind::Remote, conv_id);
        let created = {
            let mut sessions = self.sessions.lock().await;
            let Some(created) = self.commit_if_not_shutdown(|| {
                if sessions.get(&key).is_none() {
                    sessions.put(&key, conv_id.to_string());
                    true
                } else {
                    false
                }
            }) else {
                return false;
            };
            created
        };
        if self.is_shutdown() {
            return false;
        }
        if created {
            self.spawn_sessions_flush();
        }
        true
    }

    // ─── agents_snapshot / snapshot_req / sessions ───

    async fn agents_snapshot(&self, cmd_id: &str) {
        if self.is_shutdown() {
            return;
        }
        let Some(source) = &self.snapshot_source else {
            return self.port_absent(cmd_id, "snapshot");
        };
        match source.agent_status().await {
            Ok(agents) => {
                if self.is_shutdown() {
                    return;
                }
                self.send_downlink(&agent_status_frame(agents));
                self.ack(cmd_id);
            }
            Err(e) => self.error(cmd_id, RemoteErrorCode::Internal, e),
        }
    }

    /// snapshot_req 处理:conversations 分页(SNAPSHOT_PAGE_BUDGET)+
    /// tasks 截断(SNAPSHOT_TASKS_BUDGET)。注意:分页期间快照可能被并发
    /// 写入,SPA 拼回的相邻两页可能来自不同时刻的快照(条目跨页漂移 /
    /// 重复)—— SPA 的 reconcile(按会话 id 重建视图)覆盖这种不一致。
    async fn snapshot_req(&self, cmd_id: &str, args: SnapshotReqArgs) {
        if self.is_shutdown() {
            return;
        }
        if args.page == 0 {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "snapshot_req: page 从 1 开始",
            );
        }
        let Some(source) = &self.snapshot_source else {
            return self.port_absent(cmd_id, "snapshot");
        };
        let data = match source.snapshot_data().await {
            Ok(d) => d,
            Err(e) => return self.error(cmd_id, RemoteErrorCode::Internal, e),
        };
        if self.is_shutdown() {
            return;
        }
        let pages = paginate_conversations(data.conversations);
        let idx = (args.page - 1) as usize;
        let conversations = pages.get(idx).cloned().unwrap_or_default();
        let has_more = idx + 1 < pages.len();
        // tasks 无界会把整帧顶破协议帧上限(I4):超预算截断 + 标记。
        let (tasks, tasks_truncated) = fit_values_within_budget(data.tasks, SNAPSHOT_TASKS_BUDGET);
        self.send_downlink(&DownPayload::Snapshot(SnapshotPayload {
            conversations,
            tasks,
            coding_mode: data.coding_mode,
            device: self.device.clone(),
            page: args.page,
            has_more,
            tasks_truncated: tasks_truncated.then_some(true),
        }));
        self.ack(cmd_id);
    }

    async fn sessions_list(&self, cmd_id: &str) {
        if self.is_shutdown() {
            return;
        }
        let Some(source) = &self.sessions_source else {
            return self.port_absent(cmd_id, "sessions");
        };
        match source.list_sessions().await {
            Ok(sessions) => {
                if self.is_shutdown() {
                    return;
                }
                // sessions 无预算会把整帧顶破协议帧上限(R2):超预算截断
                // 前缀 + truncated / total_sessions 标记(纯增量可选字段)。
                let total = sessions.len();
                let (sessions, truncated) =
                    fit_values_within_budget(sessions, SESSIONS_LIST_BUDGET);
                self.send_downlink(&DownPayload::SessionsList(SessionsListPayload {
                    cmd_id: cmd_id.to_string(),
                    sessions,
                    truncated: truncated.then_some(true),
                    total_sessions: truncated.then_some(total),
                }));
            }
            Err(e) => self.error(cmd_id, RemoteErrorCode::Internal, e),
        }
    }

    async fn session_read(&self, cmd_id: &str, args: SessionReadArgs) {
        if self.is_shutdown() {
            return;
        }
        // fail-closed:session id 合法性在分发层拦(audit 路径安全)。
        if let Err(e) = crate::audit::io::validate_session_id(&args.session_id) {
            return self.error(cmd_id, RemoteErrorCode::Invalid, e);
        }
        let Some(source) = &self.sessions_source else {
            return self.port_absent(cmd_id, "sessions");
        };
        match source.read_session(&args.session_id).await {
            Ok(events) => {
                if self.is_shutdown() {
                    return;
                }
                // events 无预算会把整帧顶破协议帧上限(I1):超预算截断
                // 前缀 + truncated / total_events 标记(纯增量可选字段)。
                let total = events.len();
                let (events, truncated) = fit_values_within_budget(events, SESSION_READ_BUDGET);
                self.send_downlink(&DownPayload::SessionRead(SessionReadPayload {
                    cmd_id: cmd_id.to_string(),
                    session_id: args.session_id,
                    events,
                    truncated: truncated.then_some(true),
                    total_events: truncated.then_some(total),
                }));
            }
            Err(e) => self.error(cmd_id, RemoteErrorCode::Internal, e),
        }
    }

    // ─── grant_respond(授权 + 补回合)───

    async fn grant_respond(&self, cmd_id: &str, args: GrantRespondArgs, sender: String) {
        if self.is_shutdown() {
            return;
        }
        match args.grant {
            GrantKind::TuiControl => self.grant_tui_control(cmd_id, args, sender).await,
            GrantKind::AgentConfigEdit => self.grant_config_edit(cmd_id, args, sender).await,
        }
    }

    /// tui_control(terminal_write 授权):校验与桌面
    /// `control_grant_respond` 同口径(pty_tauri.rs:2179)——allow 才落
    /// store,allow/deny 都清待决去重标记。批准后补回合。
    async fn grant_tui_control(&self, cmd_id: &str, args: GrantRespondArgs, sender: String) {
        if self.is_shutdown() {
            return;
        }
        // 类别专属字段 fail-closed 校验(protocol.rs 的形状约定:
        // tui_control 必填 tab_id / pid,agent_id 做身份比对)。
        let (Some(tab_id), Some(pid), Some(agent_id)) =
            (args.tab_id, args.pid, args.agent_id.clone())
        else {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "grant_respond(tui_control): 需要 tab_id / pid / agent_id",
            );
        };
        if !crate::history::io::is_valid_tab_id(&tab_id) || agent_id.trim().is_empty() {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "grant_respond(tui_control): tab_id / agent_id 非法",
            );
        }
        if let Some(ref conv) = args.conversation_id {
            if !conv.trim().is_empty() {
                if conv != conv.trim() {
                    return self.error(
                        cmd_id,
                        RemoteErrorCode::Invalid,
                        "grant_respond(tui_control): conversation_id 含前后空白",
                    );
                }
                if let Err(e) = crate::audit::io::validate_session_id(conv) {
                    return self.error(cmd_id, RemoteErrorCode::Invalid, e);
                }
            }
        }
        if self.is_shutdown() {
            return;
        }
        #[cfg(test)]
        if let Some(ref hook) = self.before_grant_commit_hook {
            hook().await;
        }
        let Some(()) = self.commit_if_not_shutdown(|| {
            if args.allow {
                control_grants::grant(&self.cfg.control_grants, &tab_id, agent_id.clone(), pid);
            }
            writer_store::clear_grant_request_pending(
                &self.cfg.terminal_writers,
                &tab_id,
                &agent_id,
                pid,
            );
        }) else {
            return;
        };
        self.ack(cmd_id);
        if !args.allow || self.is_shutdown() {
            return; // 拒绝或已停机不补回合(对齐桌面/IM:无 auto-resume)
        }
        // 补回合目标 chat:args.conversation_id(协议对该类可选)→
        // 缺省回退「唯一 remote 会话」启发式(sole_key 先例);解析不到
        // 不补 —— grant 已在共享 store,下一条消息自然吃到。
        let Some(chat_id) = self.resolve_resume_chat(args.conversation_id).await else {
            return;
        };
        if self.is_shutdown() {
            return;
        }
        let text = if self.cfg.locale.is_zh() {
            format!("[host] 用户已远程批准你向 tab「{tab_id}」({agent_id})发送输入。请重试刚才因未授权被暂停的写入;若期间画面可能已变化,先用 terminal_read 确认再继续。")
        } else {
            format!("[host] The user has just remotely approved sending input to tab \"{tab_id}\" ({agent_id}). Retry the write that was paused for authorization; if the screen may have changed since, use terminal_read to confirm before acting.")
        };
        self.spawn_resume(ResumeRequest {
            chat_id,
            text,
            // 消费检测台账:决议时刻之后该 tab 有成功写入 → 在途回合
            // 已自行吃到授权,不补(对齐 CardGrantResume.write_watch)。
            write_watch: Some((tab_id, Instant::now())),
            sender,
        });
    }

    /// agent_config_edit 授权:校验与桌面 `agent_config_edit_respond`
    /// 同口径(pty_tauri.rs:2218,逐条镜像:conversation_id 防御上限 /
    /// agent 白名单 / keys 数量与单键上限 / 执行提权类禁键)。
    async fn grant_config_edit(&self, cmd_id: &str, args: GrantRespondArgs, sender: String) {
        if self.is_shutdown() {
            return;
        }
        let (Some(conversation_id), Some(agent_id), Some(keys)) =
            (args.conversation_id, args.agent_id.clone(), args.keys)
        else {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "grant_respond(agent_config_edit): 需要 conversation_id / agent_id / keys",
            );
        };
        if conversation_id != conversation_id.trim() {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "grant_respond(agent_config_edit): conversation_id 含前后空白",
            );
        }
        if let Err(e) = crate::audit::io::validate_session_id(&conversation_id) {
            return self.error(cmd_id, RemoteErrorCode::Invalid, e);
        }
        if !crate::agents::config::SUPPORTED_CONFIG_AGENTS.contains(&agent_id.as_str()) {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                format!("grant_respond(agent_config_edit): 不支持的 agent_id {agent_id:?}"),
            );
        }
        if keys.len() > 64 {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "grant_respond(agent_config_edit): keys 过多",
            );
        }
        if let Some(k) = keys.iter().find(|k| k.trim().is_empty() || k.len() > 128) {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                format!("grant_respond(agent_config_edit): 非法键 {k:?}"),
            );
        }
        // 执行/提权类顶层键任何路径都不可经授权放行(与桌面同名单)。
        if let Some(k) = keys.iter().find(|k| {
            crate::agents::config::denied_patch_top_level_keys(&agent_id)
                .iter()
                .any(|d| k.eq_ignore_ascii_case(d))
        }) {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                format!("grant_respond(agent_config_edit): 禁批键 {k:?}"),
            );
        }
        if self.is_shutdown() {
            return;
        }
        #[cfg(test)]
        if let Some(ref hook) = self.before_grant_commit_hook {
            hook().await;
        }
        let Some(()) = self.commit_if_not_shutdown(|| {
            if args.allow {
                config_edit_grants::grant(
                    &self.cfg.config_edit_grants,
                    &conversation_id,
                    &agent_id,
                    keys.clone(),
                );
            }
            config_edit_grants::clear_edit_request_pending(
                &self.cfg.config_edit_grants,
                &conversation_id,
                &agent_id,
            );
        }) else {
            return;
        };
        self.ack(cmd_id);
        if !args.allow || self.is_shutdown() {
            return;
        }
        let text = if self.cfg.locale.is_zh() {
            format!(
                "[host] 用户已远程批准你修改 {agent_id} 的配置(键:{})。请重试刚才因未授权被暂停的修改。",
                keys.join(", ")
            )
        } else {
            format!(
                "[host] The user has just remotely approved your edit to {agent_id}'s config (keys: {}). Retry the edit that was paused for authorization.",
                keys.join(", ")
            )
        };
        self.spawn_resume(ResumeRequest {
            chat_id: conversation_id,
            text,
            // config_edit 无写入台账,恒 None(对齐 CardGrantResume:
            // 在途结束即补,重复补的代价只是 LLM 答一句「已修改过」)。
            write_watch: None,
            sender,
        });
    }

    /// 补回合目标 chat 解析:显式 conversation_id 优先;缺省时回退
    /// 「唯一 remote 会话」启发式(照 mirror_target.rs sole_key 先例
    /// —— 恰一条 remote: 映射才认,多条不猜)。
    async fn resolve_resume_chat(&self, conversation_id: Option<String>) -> Option<String> {
        if self.is_shutdown() {
            return None;
        }
        if let Some(conv) = conversation_id {
            if !conv.trim().is_empty() {
                return Some(conv);
            }
        }
        // 恰一条 remote: 映射才认(session_map::sole_key 同款口径:
        // 多条无法断定,不猜)。
        let sessions = self.sessions.lock().await;
        if self.is_shutdown() {
            return None;
        }
        let key = sessions.sole_key(ChannelKind::Remote.as_str())?;
        let prefix = format!("{}:", ChannelKind::Remote.as_str());
        key.strip_prefix(&prefix).map(str::to_string)
    }

    // ─── agent_command / interaction_answer ───

    fn shutdown_validator(&self) -> AgentCommandValidator {
        let shutdown = self.shutdown.clone();
        let spa_is_live = self.spa_is_live.clone();
        Arc::new(move || {
            if *shutdown.borrow() || spa_is_live.as_ref().is_some_and(|g| !g()) {
                Err("spa_disabled".into())
            } else {
                Ok(())
            }
        })
    }

    async fn agent_command(&self, cmd_id: &str, args: AgentCommandArgs) {
        if self.is_shutdown() {
            return;
        }
        if !crate::history::io::is_valid_tab_id(&args.tab_id)
            || args.text.trim().is_empty()
            || args.agent_id.trim().is_empty()
        {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "agent_command: tab_id / text / agent_id 非法",
            );
        }
        let Some(control) = &self.agent_control else {
            return self.port_absent(cmd_id, "agent_control");
        };
        if self.is_shutdown() {
            return;
        }
        match control
            .agent_command_validated(
                &args.tab_id,
                &args.text,
                &args.agent_id,
                None,
                self.shutdown_validator(),
            )
            .await
        {
            Ok(()) => self.ack(cmd_id),
            // 实现侧的拒绝(前台身份不一致 / tab 关闭等)是用户动作级
            // 失败,文案来自本仓固定格式串,原样回 invalid。
            Err(e) => {
                if self.is_shutdown() {
                    return;
                }
                self.error(cmd_id, RemoteErrorCode::Invalid, e);
            }
        }
    }

    async fn interaction_answer(&self, cmd_id: &str, args: InteractionAnswerArgs) {
        if self.is_shutdown() {
            return;
        }
        // key 校验在分发层(协议注释语义):只允许菜单个位数字 1-9,
        // 与桌面 interaction_answer 同口径 —— 不是任意字节写入通道。
        let key_ok = args.key.len() == 1
            && args
                .key
                .bytes()
                .next()
                .is_some_and(|b| (b'1'..=b'9').contains(&b));
        if !key_ok || !crate::history::io::is_valid_tab_id(&args.tab_id) {
            return self.error(
                cmd_id,
                RemoteErrorCode::Invalid,
                "interaction_answer: key 只允许菜单数字 1-9,tab_id 须合法",
            );
        }
        let Some(control) = &self.agent_control else {
            return self.port_absent(cmd_id, "agent_control");
        };
        if self.is_shutdown() {
            return;
        }
        match control
            .interaction_answer_validated(&args.tab_id, &args.key, self.shutdown_validator())
            .await
        {
            Ok(()) => self.ack(cmd_id),
            Err(e) => {
                if self.is_shutdown() {
                    return;
                }
                self.error(cmd_id, RemoteErrorCode::Invalid, e);
            }
        }
    }

    // ─── 补回合(批准后的 [host] 合成回合)───

    /// 登记并 spawn 补回合 task;同 key 已有等待中的 task → 不重复
    /// spawn(重复批准幂等)。RAII Drop guard 保证即便提前 cancel / panic 也清除 key。
    fn spawn_resume(&self, req: ResumeRequest) {
        if self.is_shutdown() {
            return;
        }
        let key = req.dedup_key();
        {
            let mut keys = self.deferred_keys.lock().unwrap_or_else(|e| e.into_inner());
            if !keys.insert(key.clone()) {
                return;
            }
        }
        let guard = DeferredKeyGuard {
            keys: self.deferred_keys.clone(),
            key,
        };
        let this = self.clone();
        tokio::spawn(async move {
            this.run_resume(req, guard).await;
        });
    }

    async fn run_resume(&self, req: ResumeRequest, _guard: DeferredKeyGuard) {
        let chat_key = session_key(ChannelKind::Remote, &req.chat_id);
        let lock = self.serializer.lock_for(&chat_key);
        let verdict = {
            let _lock = lock.lock().await;
            let verdict = deferred_resume_should_fire_with_live(
                &req,
                &self.sessions,
                &self.abort_flags,
                &self.cfg.terminal_writers,
                self.resume_max_wait,
                self.resume_poll,
                self.shutdown.clone(),
                self.spa_is_live.clone(),
            )
            .await;
            if verdict == ResumeVerdict::Fire {
                if self.is_shutdown()
                    || !self.ensure_identity_mapping(&req.chat_id).await
                    || self.is_shutdown()
                {
                    ResumeVerdict::Stopped
                } else {
                    let msg_id = format!("grant-resume-{}", Uuid::new_v4().simple());
                    if let Err(e) = self
                        .run_chat(
                            &msg_id,
                            req.chat_id.clone(),
                            req.text.clone(),
                            req.sender.clone(),
                        )
                        .await
                    {
                        if !self.is_shutdown() {
                            let _ = crate::app_log::io::append_line(
                                "remote",
                                "warn",
                                serde_json::json!({
                                    "event": "grant_resume_dispatch_failed",
                                    "error": e,
                                }),
                            )
                            .await;
                        }
                    }
                    ResumeVerdict::Fire
                }
            } else {
                verdict
            }
        };
        if verdict != ResumeVerdict::Fire {
            let _ = crate::app_log::io::append_line(
                "remote",
                "info",
                serde_json::json!({
                    "event": "grant_resume_dropped",
                    "reason": verdict.as_log_str(),
                }),
            )
            .await;
        }
    }

    // ─── 帧出口小工具 ───

    fn ack(&self, cmd_id: &str) {
        self.send_downlink(&DownPayload::Ack(AckPayload {
            cmd_id: cmd_id.to_string(),
        }));
    }

    fn error(&self, cmd_id: &str, code: RemoteErrorCode, message: impl Into<String>) {
        self.send_downlink(&DownPayload::Error(ErrorPayload {
            cmd_id: cmd_id.to_string(),
            code,
            message: message.into(),
        }));
    }

    /// 端口未接线的统一 error(fail closed:命令存在但后端没装,
    /// 是装配问题不是调用方错误 → internal)。
    fn port_absent(&self, cmd_id: &str, port: &str) {
        self.error(
            cmd_id,
            RemoteErrorCode::Internal,
            format!("远程端口 {port} 未接线"),
        );
    }
}

/// 一次补回合的载荷(对齐 channel_tauri CardGrantResume)。
struct ResumeRequest {
    /// 目标 chat(chat_id = conversation_id 语义,见模块头)。
    chat_id: String,
    /// [host] 合成消息文本。
    text: String,
    /// tui_control 专属消费检测:(tab_id, 决议时刻);config_edit 恒 None。
    write_watch: Option<(String, Instant)>,
    sender: String,
}

impl ResumeRequest {
    /// 去重 key:(chat, tab) 粒度(tui_control);config_edit 无 tab
    /// 维度退化为 chat 级(对齐 deferred_resume_key)。
    fn dedup_key(&self) -> String {
        match &self.write_watch {
            Some((tab_id, _)) => format!("{}#{tab_id}", self.chat_id),
            None => self.chat_id.clone(),
        }
    }
}

/// 延迟补回合判定结果(app_log 必须能区分丢弃原因,对齐
/// DeferredResumeVerdict)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeVerdict {
    Fire,
    Consumed,
    Timeout,
    Stopped,
}

impl ResumeVerdict {
    fn as_log_str(self) -> &'static str {
        match self {
            Self::Fire => "fire",
            Self::Consumed => "consumed",
            Self::Timeout => "timeout",
            Self::Stopped => "remote_stopped",
        }
    }
}

/// 补回合资格:目标 conv 无在途 turn(无会话映射 = 可补 ——
/// handle_inbound 会新建;有映射则查共享 abort 表)。
/// 对齐 channel_tauri resume_eligible。
///
/// 锁序约定:**sessions → abort_flags** 单方向持锁(本函数内两把锁按
/// 此顺序获取,不存在先持 abort_flags 再取 sessions 的反向路径;
/// stop_handle 与本文件其他双锁点同序,禁止反向,防 AB-BA 死锁)。
async fn resume_eligible(
    req: &ResumeRequest,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &RemoteAbortFlags,
) -> bool {
    let key = session_key(ChannelKind::Remote, &req.chat_id);
    match sessions.lock().await.get(&key) {
        None => true,
        Some(conv) => !abort_flags.lock().await.contains_key(&conv),
    }
}

/// 延迟补回合判定(对齐 channel_tauri deferred_resume_should_fire):
/// 每个 tick 依次判 —— 消费检查(write_watch 存在时:决议时刻后该
/// tab 已有成功写入 → 在途回合自己吃到了授权,Consumed);在途结束 →
/// Fire;超 max_wait → Timeout;等待期间 remote 被 disable → Stopped。
///
/// 已知的非原子性(照 IM 同款,确认可接受):消费检查与 eligible 检查
/// 不是原子的,在途恰在两 tick 之间结束并消费时仍可能判 Fire,代价
/// 只是多补一个回合;反向(该补不补)不存在。
#[cfg(test)]
async fn deferred_resume_should_fire(
    req: &ResumeRequest,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &RemoteAbortFlags,
    terminal_writers: &crate::pty::TerminalWriterStore,
    max_wait: Duration,
    poll: Duration,
    shutdown: watch::Receiver<bool>,
) -> ResumeVerdict {
    deferred_resume_should_fire_with_live(
        req,
        sessions,
        abort_flags,
        terminal_writers,
        max_wait,
        poll,
        shutdown,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn deferred_resume_should_fire_with_live(
    req: &ResumeRequest,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &RemoteAbortFlags,
    terminal_writers: &crate::pty::TerminalWriterStore,
    max_wait: Duration,
    poll: Duration,
    mut shutdown: watch::Receiver<bool>,
    spa_is_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> ResumeVerdict {
    let is_stopped =
        |rx: &watch::Receiver<bool>| *rx.borrow() || spa_is_live.as_ref().is_some_and(|g| !g());
    // Fast path:disable 可能发生在 spawn 与首次轮询之间;changed()
    // 只通知订阅之后的新值,先 borrow 检查一次(与 agent.rs
    // wait_for_abort 同款)。
    if is_stopped(&shutdown) {
        return ResumeVerdict::Stopped;
    }
    let deadline = Instant::now() + max_wait;
    loop {
        if is_stopped(&shutdown) {
            return ResumeVerdict::Stopped;
        }
        if let Some((tab_id, decided_at)) = &req.write_watch {
            if writer_store::has_write_since(terminal_writers, tab_id, *decided_at) {
                return ResumeVerdict::Consumed;
            }
        }
        if resume_eligible(req, sessions, abort_flags).await {
            if is_stopped(&shutdown) {
                return ResumeVerdict::Stopped;
            }
            return ResumeVerdict::Fire;
        }
        if is_stopped(&shutdown) {
            return ResumeVerdict::Stopped;
        }
        if Instant::now() >= deadline {
            return ResumeVerdict::Timeout;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                let _ = changed;
                return ResumeVerdict::Stopped;
            }
            _ = tokio::time::sleep(poll) => {}
        }
    }
}

/// per-chat 合成回合串行锁表(对齐 channel_tauri ConvSerialize;
/// 条目只增不删,chat 数有界)。
#[derive(Default)]
struct ConvSerialize {
    locks: FastMutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl ConvSerialize {
    fn lock_for(&self, chat_key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock();
        locks
            .entry(chat_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

/// handle_inbound 强制要求的 ChannelTransport 实现:远程 turn 的权威
/// 事件流走 mirror_ui(原始 LlmEvent → 1-B 的 event 帧,设计 §2
/// 「不过 IM 的有损渲染层」),IM 渲染层的 Start / Delta / Finish 等
/// 更新全部丢弃;仅 push_text(截断提示 / 空文本引导 / Start 失败
/// 兜底)转发成 notice 帧 —— 这些提示不经过 sink,不转发就会
/// 静默丢失。chat_id 即 conversation_id(chat_id 语义,见模块头)。
struct RemoteNoticeTransport {
    downlink: Arc<dyn RemoteDownlink>,
    shutdown: watch::Receiver<bool>,
    spa_is_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

#[async_trait]
impl ChannelTransport for RemoteNoticeTransport {
    async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
        Ok(()) // 有损渲染层更新丢弃(权威事件流在 mirror_ui)
    }

    async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
        if *self.shutdown.borrow() || self.spa_is_live.as_ref().is_some_and(|g| !g()) {
            return Ok(());
        }
        self.downlink
            .send_payload(&DownPayload::Notice(NoticePayload {
                conversation_id: chat_id.to_string(),
                text: text.to_string(),
            }));
        Ok(())
    }
}

/// snapshot conversations 分页(设计 §3.3 口径:只含元信息,单帧 ≤
/// 256 KiB 上限)。逐条按序列化长度贪心打包进 [`SNAPSHOT_PAGE_BUDGET`];
/// 空列表返回一页(空页,has_more=false);单条超预算也独占一页
/// (不截断 —— 截断是丢数据;实际单条约百字节,不可达)。
fn paginate_conversations(convs: Vec<ConversationMeta>) -> Vec<Vec<ConversationMeta>> {
    let mut pages: Vec<Vec<ConversationMeta>> = vec![Vec::new()];
    let mut used = 2usize; // "[]" 的起括号
    for conv in convs {
        let entry_len = serde_json::to_string(&conv).map(|s| s.len()).unwrap_or(64) + 1;
        let need_new_page = {
            let current = pages.last().expect("pages 至少一页");
            !current.is_empty() && used + entry_len > SNAPSHOT_PAGE_BUDGET
        };
        if need_new_page {
            pages.push(Vec::new());
            used = 2;
        }
        pages.last_mut().expect("pages 至少一页").push(conv);
        used += entry_len;
    }
    pages
}

#[cfg(test)]
mod tests {
    use std::time::Instant as StdInstant;

    use super::*;
    use crate::llm::agent_loop_tests::ScriptedLlmClient;
    use crate::llm::client::LLMClient;
    use crate::llm::events::LlmEvent;
    use crate::llm::locale::Locale;
    use crate::llm::scrub::ScrubLevel;
    use crate::llm::types::{FinishReason, Role, StreamEvent};
    use crate::remote::protocol::{AgentTargetRef, AppFrame};

    // ─── 测试基建 ───

    /// v2.4.0(Task 8,2026-09-23):recent_activity 从统一注册表回填
    /// (此前 chat_send 硬编码 None)。
    #[test]
    fn remote_recent_activity_backfilled_from_registry() {
        let registry = crate::agents::state_registry::new_agent_state_registry();
        crate::agents::state_registry::seed(
            &registry,
            "t9",
            "kimi-code",
            crate::agents::state_registry::AgentRunState::Idle,
            "闲着".into(),
            Vec::new(),
            None,
        );
        let ra = crate::llm::agent_situation::recent_activity_from_registry(Some(&registry), "t9")
            .unwrap();
        assert_eq!(ra.kind, "idle");
    }

    /// 测试用 HOME 重定向守卫(补回合丢弃路径会落 app_log;与
    /// channels/inbound.rs::tests 的 TestHomeGuard 同款,配套锁是
    /// 跨模块共享的 crate::history::io::HOME_ENV_LOCK)。
    struct TestHomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl TestHomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!("kaya-remote-inbound-{}", Uuid::new_v4()));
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

    /// 记录全部下行帧的 fake 出口。
    #[derive(Default)]
    struct FakeDownlink {
        frames: StdMutex<Vec<serde_json::Value>>,
    }

    impl FakeDownlink {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn snapshot(&self) -> Vec<serde_json::Value> {
            self.frames.lock().unwrap().clone()
        }

        /// 按 kind 过滤的帧快照。
        fn of_kind(&self, kind: &str) -> Vec<serde_json::Value> {
            self.snapshot()
                .into_iter()
                .filter(|f| f["kind"].as_str() == Some(kind))
                .collect()
        }
    }

    impl RemoteDownlink for FakeDownlink {
        fn send_frame(&self, payload: serde_json::Value) {
            self.frames.lock().unwrap().push(payload);
        }
    }

    /// 记录 LlmEvent kind 的捕获 sink(远程 turn 的 mirror_ui 替身)。
    #[derive(Default)]
    struct CaptureSink(StdMutex<Vec<String>>);

    impl CaptureSink {
        fn kinds(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl LlmEventSink for CaptureSink {
        fn emit(&self, event: LlmEvent) {
            let kind = serde_json::to_value(&event).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string();
            self.0.lock().unwrap().push(kind);
        }
    }

    /// 记录调用的 fake agent 控制端口。
    #[derive(Default)]
    struct FakeAgentControl {
        commands: StdMutex<Vec<(String, String, String)>>,
        answers: StdMutex<Vec<(String, String)>>,
        fail_with: StdMutex<Option<String>>,
    }

    #[async_trait]
    impl RemoteAgentControl for FakeAgentControl {
        async fn agent_command(
            &self,
            tab_id: &str,
            text: &str,
            agent_id: &str,
        ) -> Result<(), String> {
            if let Some(e) = self.fail_with.lock().unwrap().clone() {
                return Err(e);
            }
            self.commands.lock().unwrap().push((
                tab_id.to_string(),
                text.to_string(),
                agent_id.to_string(),
            ));
            Ok(())
        }

        async fn agent_command_validated(
            &self,
            tab_id: &str,
            text: &str,
            agent_id: &str,
            _generation: Option<&str>,
            validate: AgentCommandValidator,
        ) -> Result<(), String> {
            validate()?;
            self.agent_command(tab_id, text, agent_id).await
        }

        async fn interaction_answer(&self, tab_id: &str, key: &str) -> Result<(), String> {
            if let Some(e) = self.fail_with.lock().unwrap().clone() {
                return Err(e);
            }
            self.answers
                .lock()
                .unwrap()
                .push((tab_id.to_string(), key.to_string()));
            Ok(())
        }

        async fn interaction_answer_validated(
            &self,
            tab_id: &str,
            key: &str,
            validate: AgentCommandValidator,
        ) -> Result<(), String> {
            validate()?;
            self.interaction_answer(tab_id, key).await
        }
    }

    /// fake 快照端口(agents 两条;snapshot conversations / tasks 由构造注入)。
    struct FakeSnapshotSource {
        conversations: Vec<ConversationMeta>,
        tasks: Vec<serde_json::Value>,
    }

    impl FakeSnapshotSource {
        fn with_conversations(conversations: Vec<ConversationMeta>) -> Arc<Self> {
            Arc::new(Self {
                conversations,
                tasks: vec![serde_json::json!({"id": "task-1"})],
            })
        }
    }

    #[async_trait]
    impl RemoteSnapshotSource for FakeSnapshotSource {
        async fn agent_status(&self) -> Result<Vec<RemoteAgentStatusEntry>, String> {
            Ok(vec![RemoteAgentStatusEntry {
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                display_name: "Kimi Code".into(),
                state: super::super::protocol::AgentEventState::Waiting,
                excerpt: "Run?".into(),
                options: vec![],
                status: None,
                cwd: None,
            }])
        }

        async fn snapshot_data(&self) -> Result<RemoteSnapshotData, String> {
            Ok(RemoteSnapshotData {
                conversations: self.conversations.clone(),
                tasks: self.tasks.clone(),
                coding_mode: true,
            })
        }
    }

    /// fake 历史会话端口(events 由构造注入,默认一条小事件)。
    struct FakeSessionsSource {
        events: Vec<serde_json::Value>,
        sessions: Vec<serde_json::Value>,
    }

    impl Default for FakeSessionsSource {
        fn default() -> Self {
            Self {
                events: vec![serde_json::json!({"kind": "user-input", "session": "s1"})],
                sessions: vec![serde_json::json!({"session_id": "s1", "total_events": 3})],
            }
        }
    }

    #[async_trait]
    impl RemoteSessionsSource for FakeSessionsSource {
        async fn list_sessions(&self) -> Result<Vec<serde_json::Value>, String> {
            Ok(self.sessions.clone())
        }

        async fn read_session(&self, _session_id: &str) -> Result<Vec<serde_json::Value>, String> {
            Ok(self.events.clone())
        }
    }

    struct TestEnv {
        _dir: tempfile::TempDir,
        conversations: ConversationStore,
        sessions: Arc<Mutex<SessionMap>>,
        abort_flags: RemoteAbortFlags,
        downlink: Arc<FakeDownlink>,
        events: Arc<CaptureSink>,
        shutdown_tx: watch::Sender<bool>,
        inbound: RemoteInbound,
    }

    fn text(m: &str, d: &str) -> StreamEvent {
        StreamEvent::TextDelta {
            message_id: m.into(),
            delta: d.into(),
        }
    }

    fn finish(m: &str) -> StreamEvent {
        StreamEvent::Finish {
            message_id: m.into(),
            finish_reason: FinishReason::Stop,
            usage: None,
        }
    }

    fn scripted_factory(responses: Vec<Vec<StreamEvent>>) -> ClientFactory {
        let client: Arc<dyn LLMClient> = Arc::new(ScriptedLlmClient::new(responses));
        // 显式标注参数类型(HRTB 推导,channels/inbound.rs 同款)。
        Arc::new(move |_cfg: &TurnConfig| client.clone())
    }

    fn test_cfg(trusted_root: String) -> TurnConfig {
        TurnConfig {
            turn_lifecycle: Arc::new(Default::default()),
            model: "test-model".into(),
            reasoning_model: None,
            thinking_enabled: false,
            api_key: "test-key".into(),
            base_url: "http://localhost:9".into(),
            locale: Locale::ZhCn,
            scrub_level: ScrubLevel::Balanced,
            trusted_root,
            search_cfg: None,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            terminal_history: crate::pty::new_terminal_history_store(),
            terminal_writers: crate::pty::TerminalWriterStore::new(),
            control_grants: control_grants::new_control_grant_store(),
            config_edit_grants: config_edit_grants::new_config_edit_grant_store(),
            shared_tasks: Arc::new(std::sync::RwLock::new(Vec::new())),
            tab_titles: crate::channels::events_sink::new_shared_tab_titles(),
            turn_origins: None,
            env_snapshot: Arc::new(HashMap::new()),
            agent_registry: None,
            situation_fingerprints: None,
            write_dedup: None,
            shared_todos: Default::default(),
            // SPA 保持单跳：RemoteInbound 始终注入 remote_bridge: None。
            remote_bridge: None,
            coordination: None,
            inbound_gate: None,
            remote_grant_hook: None,
            expected_conversation_id: None,
        }
    }

    /// 组装测试环境:脚本化 LLM、可选端口、补回合短轮询(10ms /
    /// max_wait 2s;等待用轮询,不做绝对墙钟断言)。
    async fn setup_env(
        responses: Vec<Vec<StreamEvent>>,
        agent_control: Option<Arc<dyn RemoteAgentControl>>,
        snapshot_source: Option<Arc<dyn RemoteSnapshotSource>>,
        sessions_source: Option<Arc<dyn RemoteSessionsSource>>,
    ) -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let conversations = ConversationStore::new_persistent(dir.path().join("convs")).await;
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
        let abort_flags: RemoteAbortFlags = Arc::new(Mutex::new(HashMap::new()));
        let downlink = FakeDownlink::new();
        let events = Arc::new(CaptureSink::default());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let inbound = RemoteInbound::new(RemoteInboundDeps {
            sessions: sessions.clone(),
            conversations: conversations.clone(),
            dedup,
            abort_flags: abort_flags.clone(),
            cfg: test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned()),
            clients: scripted_factory(responses),
            downlink: downlink.clone(),
            event_sink: events.clone(),
            device: DeviceInfo {
                device_id: "dev-1".into(),
                device_name: "测试机".into(),
                app_version: "2.4.0".into(),
            },
            agent_control,
            snapshot_source,
            sessions_source,
            shutdown: shutdown_rx,
            resume_max_wait: Duration::from_secs(2),
            resume_poll: Duration::from_millis(10),
        });
        TestEnv {
            _dir: dir,
            conversations,
            sessions,
            abort_flags,
            downlink,
            events,
            shutdown_tx,
            inbound,
        }
    }

    /// 构造上行 app 帧(payload 直接给 Value,可构造非法形状)。
    fn up_frame(payload: serde_json::Value) -> AppFrame {
        AppFrame {
            v: 1,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("cli-1".into()),
            payload,
        }
    }

    fn cmd_frame(cmd_id: &str, cmd: &str, args: serde_json::Value) -> AppFrame {
        let mut payload = serde_json::json!({
            "kind": "cmd",
            "cmd_id": cmd_id,
            "cmd": cmd,
        });
        if !args.is_null() {
            payload["args"] = args;
        }
        up_frame(payload)
    }

    /// 轮询等事件 sink 出现指定 kind(turn 完成信号)。
    async fn wait_event(events: &CaptureSink, kind: &str) {
        let deadline = StdInstant::now() + Duration::from_secs(10);
        loop {
            if events.kinds().contains(&kind.to_string()) {
                return;
            }
            assert!(
                StdInstant::now() < deadline,
                "timed out waiting for event {kind}; got {:?}",
                events.kinds()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 轮询等谓词成立(补回合等异步路径通用)。
    async fn wait_until(desc: &str, mut pred: impl FnMut() -> bool) {
        let deadline = StdInstant::now() + Duration::from_secs(10);
        loop {
            if pred() {
                return;
            }
            assert!(StdInstant::now() < deadline, "timed out waiting for {desc}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ─── ping / 解析失败 fail-closed ───

    #[tokio::test]
    async fn ping_gets_ack() {
        let env = setup_env(vec![], None, None, None).await;
        env.inbound
            .dispatch(&cmd_frame("c1", "ping", serde_json::Value::Null))
            .await;
        let acks = env.downlink.of_kind("ack");
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0]["cmd_id"], "c1");
    }

    /// 业务停止票已关闭而 transport 还在等 bye ACK 时,dispatch loop
    /// 仍可能从 select 抽中一条 ready cmd;入口必须零执行,不能借该窗口起新业务。
    #[tokio::test]
    async fn stopped_dispatch_rejects_ready_commands_without_creating_work() {
        let control = Arc::new(FakeAgentControl::default());
        let env = setup_env(
            vec![vec![text("m1", "unexpected reply"), finish("m1")]],
            Some(control.clone()),
            None,
            None,
        )
        .await;
        env.shutdown_tx.send(true).unwrap();
        for frame in [
            cmd_frame("new", "chat_new", serde_json::Value::Null),
            cmd_frame(
                "chat",
                "chat_send",
                serde_json::json!({"user_text": "do not run"}),
            ),
            cmd_frame(
                "write",
                "agent_command",
                serde_json::json!({"tab_id": "tab-1", "text": "/model", "agent_id": "kimi-code"}),
            ),
            cmd_frame(
                "answer",
                "interaction_answer",
                serde_json::json!({"tab_id": "tab-1", "key": "1"}),
            ),
            cmd_frame("ping", "ping", serde_json::Value::Null),
        ] {
            env.inbound.dispatch(&frame).await;
        }
        assert!(
            env.conversations.list().await.is_empty(),
            "停止后不得建新会话"
        );
        assert!(env.sessions.lock().await.conv_ids().is_empty());
        assert!(env.events.kinds().is_empty(), "停止后不得开始回合");
        assert!(env.abort_flags.lock().await.is_empty());
        assert!(control.commands.lock().unwrap().is_empty());
        assert!(control.answers.lock().unwrap().is_empty());
        assert!(
            env.downlink.snapshot().is_empty(),
            "业务已停,不得追加普通回复帧"
        );
    }

    #[tokio::test]
    async fn unknown_cmd_gets_error_invalid_with_cmd_id() {
        let env = setup_env(vec![], None, None, None).await;
        env.inbound
            .dispatch(&cmd_frame(
                "c-bad",
                "delete_everything",
                serde_json::json!({}),
            ))
            .await;
        let errs = env.downlink.of_kind("error");
        assert_eq!(
            errs.len(),
            1,
            "未知 cmd 必须回 error: {:?}",
            env.downlink.snapshot()
        );
        assert_eq!(errs[0]["cmd_id"], "c-bad");
        assert_eq!(errs[0]["code"], "invalid");
        assert!(env.downlink.of_kind("ack").is_empty());
    }

    #[tokio::test]
    async fn malformed_payload_gets_error_invalid_and_never_panics() {
        let env = setup_env(vec![], None, None, None).await;
        for raw in [
            serde_json::json!({"kind": "future_kind", "cmd_id": "c2"}),
            serde_json::json!({"cmd_id": "c3"}), // 缺 kind
            serde_json::json!({"kind": "cmd"}),  // 缺 cmd_id / cmd
            serde_json::json!({"kind": "cmd", "cmd_id": "c4", "cmd": "chat_send"}), // 缺 args
            serde_json::json!({"kind": "cmd", "cmd_id": "c5", "cmd": "chat_send",
                "args": {"userText": "hi"}}), // camelCase 键
            serde_json::json!({"kind": "cmd", "cmd_id": "c6", "cmd": "snapshot_req",
                "args": {"page": "two"}}), // 类型错误
        ] {
            env.inbound.dispatch(&up_frame(raw)).await;
        }
        let frames = env.downlink.snapshot();
        assert_eq!(frames.len(), 6, "每帧都必须有响应: {frames:?}");
        assert!(
            frames
                .iter()
                .all(|f| f["kind"] == "error" && f["code"] == "invalid"),
            "全部 fail-closed 为 error invalid: {frames:?}"
        );
    }

    // ─── chat_send ───

    /// chat_send 成功路径:ack + turn 经 handle_inbound 端到端跑完
    /// (mirror_ui 收到原始 LlmEvent,不经 IM 渲染层);会话映射落在
    /// remote: 前缀下。
    #[tokio::test]
    async fn chat_send_runs_turn_and_acks() {
        let env = setup_env(
            vec![vec![text("m1", "远程答"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "chat_send",
                serde_json::json!({"user_text": "远程你好"}),
            ))
            .await;
        wait_event(&env.events, "chat_finished").await;

        assert_eq!(env.downlink.of_kind("ack")[0]["cmd_id"], "c1");
        let kinds = env.events.kinds();
        for expected in ["user_message_committed", "text_delta", "chat_finished"] {
            assert!(
                kinds.contains(&expected.to_string()),
                "mirror_ui 应收到 {expected}: {kinds:?}"
            );
        }
        // conversation_id 缺省 → 一次性占位 chat_id 下的新会话映射。
        let sessions = env.sessions.lock().await;
        let key = sessions
            .sole_key(ChannelKind::Remote.as_str())
            .expect("新会话应建 remote: 前缀映射(且恰一条)");
        assert!(
            key.starts_with("remote:remote-new-"),
            "占位 chat_id 前缀: {key}"
        );
        assert_eq!(sessions.conv_ids().len(), 1);
    }

    /// 携带 conversation_id 的 chat_send 续上指定会话(恒等映射预置),
    /// 不另开新会话。
    #[tokio::test]
    async fn chat_send_with_conversation_id_continues_that_conversation() {
        let env = setup_env(
            vec![vec![text("m1", "续答"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "chat_send",
                serde_json::json!({"conversation_id": "conv-x", "user_text": "继续"}),
            ))
            .await;
        wait_event(&env.events, "chat_finished").await;

        let key = session_key(ChannelKind::Remote, "conv-x");
        assert_eq!(
            env.sessions.lock().await.get(&key).as_deref(),
            Some("conv-x"),
            "恒等映射必须预置"
        );
        let msgs = env.conversations.messages("conv-x").await;
        assert!(
            msgs.iter()
                .any(|m| matches!(m.role, Role::User) && m.content == "继续"),
            "消息必须落在 conv-x: {msgs:?}"
        );
    }

    /// 带 agent_target 的 chat_send:绑定前缀在分发层拼接(0-C 下沉的
    /// agent_binding),落盘的用户消息含绑定快照信息。
    #[tokio::test]
    async fn chat_send_with_agent_target_prepends_binding_prefix() {
        let env = setup_env(vec![vec![text("m1", "答"), finish("m1")]], None, None, None).await;
        let frame = up_frame(
            serde_json::to_value(UpPayload::Cmd(CmdFrame {
                cmd_id: "c1".into(),
                cmd: RemoteCmd::ChatSend(ChatSendArgs {
                    conversation_id: Some("conv-t".into()),
                    user_text: "把模式切成 auto".into(),
                    agent_target: Some(AgentTargetRef {
                        tab_id: "tab-1".into(),
                        agent_id: "kimi-code".into(),
                        display_name: "Kimi Code".into(),
                        label: None,
                    }),
                }),
            }))
            .unwrap(),
        );
        env.inbound.dispatch(&frame).await;
        wait_event(&env.events, "chat_finished").await;

        let msgs = env.conversations.messages("conv-t").await;
        let user = msgs
            .iter()
            .find(|m| matches!(m.role, Role::User))
            .expect("user message");
        assert!(
            user.content.contains("Kimi Code")
                && user.content.contains("kimi-code")
                && user.content.contains("tab-1"),
            "绑定前缀必须含 display_name / agent_id / tab_id: {}",
            user.content
        );
        assert!(
            user.content.ends_with("把模式切成 auto"),
            "正文在前缀之后: {}",
            user.content
        );
    }

    /// agent_target.label 空白回退(2026-09-20 发版 review nit):label
    /// 为 Some("") / 纯空白时必须回退 display_name,正常 label 原样
    /// 采用 —— 锁住 filter(!trim().is_empty()) 分支,防未来重构回退成
    /// 裸 unwrap_or_else 仍编译且全绿。
    #[tokio::test]
    async fn chat_send_agent_target_blank_label_falls_back_to_display_name() {
        for (label, expect_label_used) in [
            (Some("Kimi Code #2".to_string()), true),
            (Some("".to_string()), false),
            (Some("   ".to_string()), false),
        ] {
            let env = setup_env(vec![vec![text("m1", "答"), finish("m1")]], None, None, None).await;
            let frame = up_frame(
                serde_json::to_value(UpPayload::Cmd(CmdFrame {
                    cmd_id: "c1".into(),
                    cmd: RemoteCmd::ChatSend(ChatSendArgs {
                        conversation_id: Some("conv-t".into()),
                        user_text: "hi".into(),
                        agent_target: Some(AgentTargetRef {
                            tab_id: "tab-1".into(),
                            agent_id: "kimi-code".into(),
                            display_name: "Kimi Code".into(),
                            label: label.clone(),
                        }),
                    }),
                }))
                .unwrap(),
            );
            env.inbound.dispatch(&frame).await;
            wait_event(&env.events, "chat_finished").await;

            let msgs = env.conversations.messages("conv-t").await;
            let user = msgs
                .iter()
                .find(|m| matches!(m.role, Role::User))
                .expect("user message");
            if expect_label_used {
                assert!(
                    user.content.contains("Kimi Code #2"),
                    "正常 label 必须采用: {}",
                    user.content
                );
            } else {
                assert!(
                    user.content.contains("Kimi Code"),
                    "空白 label 必须回退 display_name: {}",
                    user.content
                );
            }
        }
    }

    #[tokio::test]
    async fn chat_send_empty_text_rejected_without_turn() {
        let env = setup_env(vec![], None, None, None).await; // 空脚本:起 turn 即 panic
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "chat_send",
                serde_json::json!({"user_text": "   "}),
            ))
            .await;
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0]["code"], "invalid");
        assert!(env.events.kinds().is_empty(), "空文本不得起 turn");
        assert!(env.sessions.lock().await.conv_ids().is_empty());
    }

    // ─── chat_abort / chat_new ───

    #[tokio::test]
    async fn chat_abort_signals_in_flight_turn_and_acks() {
        let env = setup_env(vec![], None, None, None).await;
        // 直接在共享 abort 表登记一个在途 turn。
        let (tx, _rx) = watch::channel(false);
        let tx = Arc::new(tx);
        env.abort_flags
            .lock()
            .await
            .insert("conv-a".into(), tx.clone());
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "chat_abort",
                serde_json::json!({"conversation_id": "conv-a"}),
            ))
            .await;
        let rx = tx.subscribe();
        assert!(*rx.borrow(), "在途 turn 必须被 signal");
        assert_eq!(env.downlink.of_kind("ack")[0]["cmd_id"], "c1");

        // 无在途 turn 的 conv:幂等 ack。
        env.inbound
            .dispatch(&cmd_frame(
                "c2",
                "chat_abort",
                serde_json::json!({"conversation_id": "conv-none"}),
            ))
            .await;
        assert_eq!(env.downlink.of_kind("ack").len(), 2);

        // 空 conversation_id → invalid。
        env.inbound
            .dispatch(&cmd_frame(
                "c3",
                "chat_abort",
                serde_json::json!({"conversation_id": "  "}),
            ))
            .await;
        assert_eq!(env.downlink.of_kind("error").len(), 1);
    }

    #[tokio::test]
    async fn chat_new_creates_conversation_and_replies_with_id() {
        let env = setup_env(vec![], None, None, None).await;
        env.inbound
            .dispatch(&cmd_frame("c1", "chat_new", serde_json::Value::Null))
            .await;
        let replies = env.downlink.of_kind("chat_new");
        assert_eq!(replies.len(), 1, "chat_new 必须回扩展响应帧");
        assert_eq!(replies[0]["cmd_id"], "c1");
        let conv_id = replies[0]["conversation_id"].as_str().unwrap().to_string();
        assert!(!conv_id.is_empty());
        // 恒等映射已预置:下一条带该 id 的 chat_send 直接续上。
        let key = session_key(ChannelKind::Remote, &conv_id);
        assert_eq!(
            env.sessions.lock().await.get(&key).as_deref(),
            Some(conv_id.as_str())
        );
    }

    // ─── agents_snapshot / snapshot_req ───

    #[tokio::test]
    async fn agents_snapshot_sends_agent_status_frame_and_ack() {
        let env = setup_env(
            vec![],
            None,
            Some(FakeSnapshotSource::with_conversations(vec![])),
            None,
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame("c1", "agents_snapshot", serde_json::Value::Null))
            .await;
        let frames = env.downlink.of_kind("agent_status");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["agents"][0]["agent_id"], "kimi-code");
        assert_eq!(frames[0]["agents"][0]["state"], "waiting");
        assert_eq!(env.downlink.of_kind("ack")[0]["cmd_id"], "c1");
    }

    #[tokio::test]
    async fn ports_absent_fail_closed_with_internal() {
        let env = setup_env(vec![], None, None, None).await;
        let cases: [(&str, &str, serde_json::Value); 5] = [
            ("c1", "agents_snapshot", serde_json::Value::Null),
            ("c2", "snapshot_req", serde_json::json!({"page": 1})),
            ("c3", "sessions_list", serde_json::Value::Null),
            (
                "c4",
                "agent_command",
                serde_json::json!({"tab_id": "tab-1", "text": "/model", "agent_id": "k"}),
            ),
            (
                "c5",
                "interaction_answer",
                serde_json::json!({"tab_id": "tab-1", "key": "1"}),
            ),
        ];
        for (cmd_id, cmd, args) in cases {
            env.inbound.dispatch(&cmd_frame(cmd_id, cmd, args)).await;
        }
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 5, "端口缺席必须全 fail-closed: {errs:?}");
        assert!(errs.iter().all(|e| e["code"] == "internal"));
    }

    /// snapshot 分页:构造超 256 KiB 帧上限的会话列表 → 多页,页码 /
    /// has_more 语义逐页锁定;页码越界回空页;page=0 fail-closed。
    #[tokio::test]
    async fn snapshot_req_paginates_oversized_conversation_list() {
        // 每条元信息 ~200 字节(title 150),3000 条 ≈ 600 KiB → 至少 3 页
        // (预算 240 KiB/页)。
        let convs: Vec<ConversationMeta> = (0..3000)
            .map(|i| ConversationMeta {
                id: format!("conv-{i}"),
                title: format!("会话标题-{i}-{}", "长".repeat(50)),
                updated_at: 1726000000 + i,
            })
            .collect();
        let total_bytes: usize = convs
            .iter()
            .map(|c| serde_json::to_string(c).unwrap().len())
            .sum();
        assert!(total_bytes > SNAPSHOT_PAGE_BUDGET * 2, "fixture 必须超两页");

        let env = setup_env(
            vec![],
            None,
            Some(FakeSnapshotSource::with_conversations(convs.clone())),
            None,
        )
        .await;

        let mut collected: Vec<serde_json::Value> = Vec::new();
        for page in 1..=10u32 {
            env.inbound
                .dispatch(&cmd_frame(
                    &format!("c-{page}"),
                    "snapshot_req",
                    serde_json::json!({"page": page}),
                ))
                .await;
            let snap = env.downlink.of_kind("snapshot");
            let last = snap.last().unwrap().clone();
            assert_eq!(last["page"], page);
            assert_eq!(last["device"]["device_id"], "dev-1");
            assert_eq!(last["coding_mode"], true);
            assert_eq!(last["tasks"][0]["id"], "task-1");
            let has_more = last["has_more"].as_bool().unwrap();
            collected.push(last);
            if !has_more {
                break;
            }
        }
        // 多页拼回完整列表:条数与顺序与原列表一致(不丢不重)。
        let got: Vec<String> = collected
            .iter()
            .flat_map(|p| {
                p["conversations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c["id"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        let want: Vec<String> = convs.iter().map(|c| c.id.clone()).collect();
        assert_eq!(got, want, "分页必须完整保序覆盖: 页数 {}", collected.len());
        assert!(collected.len() >= 3, "600 KiB 必须至少 3 页");
        // 每页 conversations 段都在预算内。
        for p in &collected {
            let bytes: usize = p["conversations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c.to_string().len())
                .sum();
            assert!(bytes <= SNAPSHOT_PAGE_BUDGET + 512, "单页超预算: {bytes}");
        }
        // 越界页码 → 空页 has_more=false。
        env.inbound
            .dispatch(&cmd_frame(
                "c-far",
                "snapshot_req",
                serde_json::json!({"page": 99}),
            ))
            .await;
        let snap = env.downlink.of_kind("snapshot");
        let far = snap.last().unwrap();
        assert_eq!(far["conversations"].as_array().unwrap().len(), 0);
        assert_eq!(far["has_more"], false);
        // page=0 → invalid。
        env.inbound
            .dispatch(&cmd_frame(
                "c-zero",
                "snapshot_req",
                serde_json::json!({"page": 0}),
            ))
            .await;
        assert_eq!(
            env.downlink.of_kind("error").last().unwrap()["code"],
            "invalid"
        );
    }

    #[tokio::test]
    async fn sessions_list_and_session_read_reply_with_extension_frames() {
        let env = setup_env(
            vec![],
            None,
            None,
            Some(Arc::new(FakeSessionsSource::default())),
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame("c1", "sessions_list", serde_json::Value::Null))
            .await;
        let replies = env.downlink.of_kind("sessions_list");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["cmd_id"], "c1");
        assert_eq!(replies[0]["sessions"][0]["session_id"], "s1");

        env.inbound
            .dispatch(&cmd_frame(
                "c2",
                "session_read",
                serde_json::json!({"session_id": "s1"}),
            ))
            .await;
        let reads = env.downlink.of_kind("session_read");
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0]["cmd_id"], "c2");
        assert_eq!(reads[0]["session_id"], "s1");
        assert_eq!(reads[0]["events"][0]["kind"], "user-input");

        // 非法 session_id(路径逃逸形态)fail-closed。
        env.inbound
            .dispatch(&cmd_frame(
                "c3",
                "session_read",
                serde_json::json!({"session_id": "../../etc/passwd"}),
            ))
            .await;
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0]["code"], "invalid");
    }

    /// snapshot tasks 截断(2026-09-15 review I4):超 SNAPSHOT_TASKS_BUDGET
    /// 的任务清单截断为预算内前缀,帧带 tasks_truncated 标记;整帧
    /// (含 conversations / device / 信封余量)不超协议帧上限。
    #[tokio::test]
    async fn snapshot_tasks_are_truncated_within_budget() {
        // 每条任务 ~120 字节,200 条 ≈ 24 KiB ≫ 8 KiB 预算。
        let tasks: Vec<serde_json::Value> = (0..200)
            .map(|i| serde_json::json!({"id": format!("task-{i}"), "title": "长".repeat(30)}))
            .collect();
        let env = setup_env(
            vec![],
            None,
            Some(Arc::new(FakeSnapshotSource {
                conversations: vec![],
                tasks,
            })),
            None,
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "snapshot_req",
                serde_json::json!({"page": 1}),
            ))
            .await;
        let snap = env.downlink.of_kind("snapshot");
        let frame = snap.last().unwrap();
        assert_eq!(frame["tasks_truncated"], true, "截断标记必须出现");
        let kept = frame["tasks"].as_array().unwrap().len();
        assert!(kept < 200, "必须截断: {kept}");
        assert!(kept > 0, "预算内必须保留前缀");
        // 序列化后的整帧在协议上限内(240 KiB conversations 预算 + 8 KiB
        // tasks 预算 + 小额框架,远低于 256 KiB)。
        let frame_bytes = frame.to_string().len();
        assert!(
            frame_bytes <= MAX_FRAME_BYTES,
            "整帧超协议上限: {frame_bytes}"
        );

        // 未截断时标记缺省省略(纯增量可选字段,旧 SPA 按完整处理)。
        let env2 = setup_env(
            vec![],
            None,
            Some(FakeSnapshotSource::with_conversations(vec![])),
            None,
        )
        .await;
        env2.inbound
            .dispatch(&cmd_frame(
                "c1",
                "snapshot_req",
                serde_json::json!({"page": 1}),
            ))
            .await;
        let snap2 = env2.downlink.of_kind("snapshot");
        assert!(
            snap2.last().unwrap().get("tasks_truncated").is_none(),
            "未截断不得带标记"
        );
    }

    /// session_read events 截断(2026-09-15 review I1):超
    /// SESSION_READ_BUDGET 的事件列表截断 + truncated / total_events
    /// 标记;截断后整帧不超协议帧上限(不截断会被 relay 以 closed
    /// protocol 关连,重试即 livelock)。
    #[tokio::test]
    async fn session_read_truncates_oversized_events() {
        // 10 条事件,每条 ~100 KiB(总 ~1 MiB ≫ 240 KiB 预算)。
        let events: Vec<serde_json::Value> = (0..10)
            .map(|i| {
                serde_json::json!({"kind": "user-input", "i": i, "blob": "x".repeat(100 * 1024)})
            })
            .collect();
        let env = setup_env(
            vec![],
            None,
            None,
            Some(Arc::new(FakeSessionsSource {
                events,
                ..Default::default()
            })),
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "session_read",
                serde_json::json!({"session_id": "s1"}),
            ))
            .await;
        let reads = env.downlink.of_kind("session_read");
        assert_eq!(reads.len(), 1);
        let frame = &reads[0];
        assert_eq!(frame["truncated"], true);
        assert_eq!(frame["total_events"], 10);
        let kept = frame["events"].as_array().unwrap().len();
        assert_eq!(kept, 2, "240 KiB 预算恰装 2 条 ~100 KiB 事件");
        let frame_bytes = frame.to_string().len();
        assert!(
            frame_bytes <= MAX_FRAME_BYTES,
            "截断后整帧必须在协议上限内: {frame_bytes}"
        );
    }

    /// sessions_list 截断(2026-09-15 review R2):超 SESSIONS_LIST_BUDGET
    /// 的会话清单截断为预算内前缀 + truncated / total_sessions 标记;
    /// 截断后整帧不超协议帧上限(不截断会在出站队列入队处被
    /// FrameTooLarge 拒掉,SPA 收到的是「无响应超时」而非答案)。
    #[tokio::test]
    async fn sessions_list_truncates_oversized_list() {
        // 3000 条会话,每条 ~120 字节(总 ~360 KiB ≫ 240 KiB 预算)。
        let sessions: Vec<serde_json::Value> = (0..3000)
            .map(|i| {
                serde_json::json!({
                    "session_id": format!("session-{i}"),
                    "title": "会话标题".repeat(15),
                    "total_events": i,
                })
            })
            .collect();
        let env = setup_env(
            vec![],
            None,
            None,
            Some(Arc::new(FakeSessionsSource {
                sessions,
                ..Default::default()
            })),
        )
        .await;
        env.inbound
            .dispatch(&cmd_frame("c1", "sessions_list", serde_json::Value::Null))
            .await;
        let replies = env.downlink.of_kind("sessions_list");
        assert_eq!(replies.len(), 1);
        let frame = &replies[0];
        assert_eq!(frame["truncated"], true, "截断标记必须出现");
        assert_eq!(frame["total_sessions"], 3000);
        let kept = frame["sessions"].as_array().unwrap().len();
        assert!(kept < 3000, "必须截断: {kept}");
        assert!(kept > 0, "预算内必须保留前缀");
        let frame_bytes = frame.to_string().len();
        assert!(
            frame_bytes <= MAX_FRAME_BYTES,
            "截断后整帧必须在协议上限内: {frame_bytes}"
        );

        // 未截断时标记缺省省略(纯增量可选字段,旧 SPA 按完整处理)。
        let env2 = setup_env(
            vec![],
            None,
            None,
            Some(Arc::new(FakeSessionsSource::default())),
        )
        .await;
        env2.inbound
            .dispatch(&cmd_frame("c1", "sessions_list", serde_json::Value::Null))
            .await;
        let replies2 = env2.downlink.of_kind("sessions_list");
        assert!(
            replies2.last().unwrap().get("truncated").is_none(),
            "未截断不得带标记"
        );
    }

    // ─── agent_command / interaction_answer ───

    #[tokio::test]
    async fn agent_command_and_interaction_answer_reach_port() {
        let control = Arc::new(FakeAgentControl::default());
        let env = setup_env(vec![], Some(control.clone()), None, None).await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "agent_command",
                serde_json::json!({"tab_id": "tab-1", "text": "/model", "agent_id": "kimi-code"}),
            ))
            .await;
        env.inbound
            .dispatch(&cmd_frame(
                "c2",
                "interaction_answer",
                serde_json::json!({"tab_id": "tab-1", "key": "1"}),
            ))
            .await;
        assert_eq!(
            control.commands.lock().unwrap().as_slice(),
            &[("tab-1".into(), "/model".into(), "kimi-code".into())]
        );
        assert_eq!(
            control.answers.lock().unwrap().as_slice(),
            &[("tab-1".into(), "1".into())]
        );
        assert_eq!(env.downlink.of_kind("ack").len(), 2);
    }

    #[tokio::test]
    async fn agent_command_port_rejection_maps_to_invalid() {
        let control = Arc::new(FakeAgentControl::default());
        *control.fail_with.lock().unwrap() = Some("前台 agent 已切换,拒绝写入".into());
        let env = setup_env(vec![], Some(control), None, None).await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "agent_command",
                serde_json::json!({"tab_id": "tab-1", "text": "/m", "agent_id": "k"}),
            ))
            .await;
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0]["code"], "invalid");
        assert!(errs[0]["message"].as_str().unwrap().contains("拒绝写入"));
    }

    #[tokio::test]
    async fn interaction_answer_key_validation_is_fail_closed() {
        let control = Arc::new(FakeAgentControl::default());
        let env = setup_env(vec![], Some(control.clone()), None, None).await;
        for key in ["0", "12", "", "a", " "] {
            env.inbound
                .dispatch(&cmd_frame(
                    "c1",
                    "interaction_answer",
                    serde_json::json!({"tab_id": "tab-1", "key": key}),
                ))
                .await;
        }
        assert_eq!(env.downlink.of_kind("error").len(), 5);
        assert!(
            control.answers.lock().unwrap().is_empty(),
            "非法 key 不得触达端口"
        );
    }

    // ─── grant_respond:tui_control ───

    fn tui_grant_args(allow: bool, conv: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "grant": "tui_control",
            "allow": allow,
            "tab_id": "tab-1",
            "pid": 8152,
            "agent_id": "kimi-code",
            "conversation_id": conv,
        })
    }

    /// tui_control 批准:写共享 grant store(与桌面同一份)、清待决标记、
    /// ack、无在途 turn 时立即补 [host] 回合。
    #[tokio::test]
    async fn grant_tui_control_allow_grants_and_resumes_turn() {
        let env = setup_env(
            vec![vec![text("m1", "已重试写入"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        // 预置会话(补回合目标 conv)。
        env.inbound.ensure_identity_mapping("conv-g").await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(true, Some("conv-g")),
            ))
            .await;

        assert!(control_grants::is_granted(
            &env.inbound.cfg.control_grants,
            "tab-1",
            "kimi-code",
            8152
        ));
        assert_eq!(env.downlink.of_kind("ack")[0]["cmd_id"], "c1");
        // 补回合:[host] 消息落 conv-g 且 turn 跑完。
        wait_event(&env.events, "chat_finished").await;
        let msgs = env.conversations.messages("conv-g").await;
        let host = msgs
            .iter()
            .find(|m| matches!(m.role, Role::User))
            .expect("补回合必须落 [host] 用户消息");
        assert!(host.content.starts_with("[host]"), "got: {}", host.content);
        assert!(host.content.contains("tab-1") && host.content.contains("kimi-code"));
    }

    /// tui_control 拒绝:不落授权、不补回合;待决标记被清(模型下一次
    /// 尝试可立即重新出卡)。
    #[tokio::test]
    async fn grant_tui_control_deny_does_not_grant_or_resume() {
        let env = setup_env(vec![], None, None, None).await; // 空脚本:起 turn 即 panic
        writer_store::mark_grant_request_pending(
            &env.inbound.cfg.terminal_writers,
            "tab-1",
            "kimi-code",
            8152,
        );
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(false, Some("conv-g")),
            ))
            .await;
        assert!(!control_grants::is_granted(
            &env.inbound.cfg.control_grants,
            "tab-1",
            "kimi-code",
            8152
        ));
        // 待决标记已清:可立即重新登记。
        assert!(writer_store::mark_grant_request_pending(
            &env.inbound.cfg.terminal_writers,
            "tab-1",
            "kimi-code",
            8152
        ));
        assert_eq!(env.downlink.of_kind("ack").len(), 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(env.events.kinds().is_empty(), "拒绝不得补回合");
    }

    /// tui_control 缺类别必填字段(tab_id / pid / agent_id)→ invalid,
    /// 不写授权。
    #[tokio::test]
    async fn grant_tui_control_missing_fields_fail_closed() {
        let env = setup_env(vec![], None, None, None).await;
        for args in [
            serde_json::json!({"grant": "tui_control", "allow": true, "pid": 1, "agent_id": "k"}),
            serde_json::json!({"grant": "tui_control", "allow": true, "tab_id": "tab-1", "agent_id": "k"}),
            serde_json::json!({"grant": "tui_control", "allow": true, "tab_id": "tab-1", "pid": 1}),
        ] {
            env.inbound
                .dispatch(&cmd_frame("c1", "grant_respond", args))
                .await;
        }
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 3);
        assert!(errs.iter().all(|e| e["code"] == "invalid"));
        assert!(!control_grants::is_granted(
            &env.inbound.cfg.control_grants,
            "tab-1",
            "k",
            1
        ));
    }

    /// 延迟补回合:批准时目标 conv 有在途 turn → 不立即补;在途结束
    /// (abort 表条目移除)后轮询判 Fire 补回合。
    #[tokio::test]
    async fn grant_resume_defers_until_in_flight_turn_ends() {
        let env = setup_env(
            vec![vec![text("m1", "补回合答"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env.inbound.ensure_identity_mapping("conv-d").await;
        // 登记在途 turn(共享 abort 表)。
        let (tx, _rx) = watch::channel(false);
        env.abort_flags
            .lock()
            .await
            .insert("conv-d".into(), Arc::new(tx));

        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(true, Some("conv-d")),
            ))
            .await;
        assert_eq!(env.downlink.of_kind("ack").len(), 1, "批准立即 ack");
        // 在途期间不补(给 deferred task 几个轮询周期)。
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            env.conversations.messages("conv-d").await.is_empty(),
            "在途 turn 未结束不得补回合"
        );

        // 在途 turn 结束(abort 表条目移除 = AbortFlagGuard 语义)。
        env.abort_flags.lock().await.remove("conv-d");
        // 轮询等补回合落 [host] 消息(不做墙钟断言)。
        let deadline = StdInstant::now() + Duration::from_secs(10);
        loop {
            if !env.conversations.messages("conv-d").await.is_empty() {
                break;
            }
            assert!(
                StdInstant::now() < deadline,
                "timed out waiting for deferred grant resume"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        wait_event(&env.events, "chat_finished").await;
        let msgs = env.conversations.messages("conv-d").await;
        assert!(msgs
            .iter()
            .any(|m| matches!(m.role, Role::User) && m.content.starts_with("[host]")));
    }

    /// 在途已消费授权:决议时刻之后该 tab 有成功写入 → 不补回合。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global
    // set_var(app_log 落盘重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn grant_resume_skipped_when_in_flight_consumed_grant() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let env = setup_env(vec![], None, None, None).await; // 空脚本:补了会 panic
        env.inbound.ensure_identity_mapping("conv-c").await;
        // record_write 对已注销 tab 不记账(writer_store.rs:210)——
        // 先注册一个 dummy tab 条目,消费台账才有效。
        env.inbound.cfg.terminal_writers.insert(
            "tab-1".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(
                    Box::new(std::io::sink()) as Box<dyn std::io::Write + Send>
                )),
                alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                fg_fd: crate::pty::writer_store::FgDetectFd::for_test(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let (tx, _rx) = watch::channel(false);
        env.abort_flags
            .lock()
            .await
            .insert("conv-c".into(), Arc::new(tx));

        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(true, Some("conv-c")),
            ))
            .await;
        // 决议时刻之后:该 tab 出现成功写入(在途回合自己吃到了授权)。
        writer_store::record_write(&env.inbound.cfg.terminal_writers, "tab-1");
        // 在途 turn 结束。
        env.abort_flags.lock().await.remove("conv-c");

        // 等 deferred task 退出(去重 key 移除),期间不得补回合。
        wait_until("deferred task 退出", || {
            env.inbound.deferred_keys.lock().unwrap().is_empty()
        })
        .await;
        assert!(
            env.conversations.messages("conv-c").await.is_empty(),
            "已消费授权不得补回合"
        );
        assert!(env.events.kinds().is_empty());
        assert!(
            home.app_log_content().contains("grant_resume_dropped"),
            "丢弃必须落 app_log"
        );
    }

    /// 超时放弃:在途 turn 超 max_wait 未结束 → 不补(grant 已在 store)。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn grant_resume_times_out_when_turn_never_ends() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let mut env = setup_env(vec![], None, None, None).await;
        env.inbound.resume_max_wait = Duration::from_millis(120);
        env.inbound.ensure_identity_mapping("conv-t").await;
        let (tx, _rx) = watch::channel(false);
        env.abort_flags
            .lock()
            .await
            .insert("conv-t".into(), Arc::new(tx));

        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(true, Some("conv-t")),
            ))
            .await;
        wait_until("deferred task 超时退出", || {
            env.inbound.deferred_keys.lock().unwrap().is_empty()
        })
        .await;
        assert!(env.conversations.messages("conv-t").await.is_empty());
        let log = home.app_log_content();
        assert!(
            log.contains("grant_resume_dropped") && log.contains("timeout"),
            "got: {log}"
        );
    }

    /// 同 (chat, tab) 重复批准幂等:第二张同 key 的批准不另起
    /// deferred task(在途期间两次批准,只补一次回合)。
    #[tokio::test]
    async fn duplicate_grant_approvals_resume_once() {
        let env = setup_env(vec![vec![text("m1", "答"), finish("m1")]], None, None, None).await;
        env.inbound.ensure_identity_mapping("conv-dup").await;
        let (tx, _rx) = watch::channel(false);
        env.abort_flags
            .lock()
            .await
            .insert("conv-dup".into(), Arc::new(tx));
        for cmd_id in ["c1", "c2"] {
            env.inbound
                .dispatch(&cmd_frame(
                    cmd_id,
                    "grant_respond",
                    tui_grant_args(true, Some("conv-dup")),
                ))
                .await;
        }
        assert_eq!(env.downlink.of_kind("ack").len(), 2, "两次批准都 ack");
        assert_eq!(
            env.inbound.deferred_keys.lock().unwrap().len(),
            1,
            "同 (chat, tab) 只允许一个等待中的补回合"
        );
        env.abort_flags.lock().await.remove("conv-dup");
        wait_event(&env.events, "chat_finished").await;
        let host_count = env
            .conversations
            .messages("conv-dup")
            .await
            .iter()
            .filter(|m| matches!(m.role, Role::User) && m.content.starts_with("[host]"))
            .count();
        assert_eq!(host_count, 1, "同 key 重复批准只补一次回合");
    }

    /// 等待期间 remote 被 disable(shutdown)→ 放弃补回合。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn grant_resume_aborted_on_remote_shutdown() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let env = setup_env(vec![], None, None, None).await;
        env.inbound.ensure_identity_mapping("conv-s").await;
        let (tx, _rx) = watch::channel(false);
        env.abort_flags
            .lock()
            .await
            .insert("conv-s".into(), Arc::new(tx));

        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(true, Some("conv-s")),
            ))
            .await;
        let _ = env.shutdown_tx.send(true);
        wait_until("deferred task 退出", || {
            env.inbound.deferred_keys.lock().unwrap().is_empty()
        })
        .await;
        assert!(env.conversations.messages("conv-s").await.is_empty());
    }

    // ─── grant_respond:agent_config_edit ───

    fn edit_grant_args(allow: bool, keys: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "grant": "agent_config_edit",
            "allow": allow,
            "agent_id": "claude-code",
            "conversation_id": "conv-e",
            "keys": keys,
        })
    }

    /// agent_config_edit 批准:授权绑定 (conv, agent) + 批准键集,
    /// 补 [host] 回合;键集覆盖判定与桌面同源。
    #[tokio::test]
    async fn grant_config_edit_allow_grants_keys_and_resumes() {
        let env = setup_env(
            vec![vec![text("m1", "已改"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env.inbound.ensure_identity_mapping("conv-e").await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                edit_grant_args(true, serde_json::json!(["model"])),
            ))
            .await;
        assert!(config_edit_grants::covers(
            &env.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code",
            &["model".to_string()]
        ));
        assert!(!config_edit_grants::covers(
            &env.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code",
            &["env".to_string()]
        ));
        wait_event(&env.events, "chat_finished").await;
        let msgs = env.conversations.messages("conv-e").await;
        let host = msgs
            .iter()
            .find(|m| matches!(m.role, Role::User))
            .expect("补回合 [host] 消息");
        assert!(host.content.contains("claude-code") && host.content.contains("model"));
    }

    /// agent_config_edit fail-closed 全集:缺字段 / 不支持的 agent /
    /// 执行提权类禁批键(hooks)→ invalid,不写授权。
    #[tokio::test]
    async fn grant_config_edit_fail_closed_cases() {
        let env = setup_env(vec![], None, None, None).await;
        let cases = [
            // 缺 keys
            serde_json::json!({"grant": "agent_config_edit", "allow": true,
                "agent_id": "claude-code", "conversation_id": "conv-e"}),
            // 缺 conversation_id
            serde_json::json!({"grant": "agent_config_edit", "allow": true,
                "agent_id": "claude-code", "keys": ["model"]}),
            // 不支持的 agent
            serde_json::json!({"grant": "agent_config_edit", "allow": true,
                "agent_id": "not-an-agent", "conversation_id": "conv-e", "keys": ["model"]}),
            // 禁批键(执行/提权类,任何路径不可经授权放行)
            edit_grant_args(true, serde_json::json!(["hooks"])),
            // 空键名
            edit_grant_args(true, serde_json::json!(["  "])),
        ];
        for args in cases {
            env.inbound
                .dispatch(&cmd_frame("c1", "grant_respond", args))
                .await;
        }
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 5, "got: {errs:?}");
        assert!(errs.iter().all(|e| e["code"] == "invalid"));
        assert!(!config_edit_grants::is_granted(
            &env.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code"
        ));
        assert!(env.events.kinds().is_empty(), "fail-closed 不得补回合");
    }

    /// 补回合目标缺 conversation_id 时的唯一会话启发式:恰一条
    /// remote: 映射才认,多条不猜(grant 仍生效,只跳过补)。
    #[tokio::test]
    async fn resume_chat_falls_back_to_sole_remote_session() {
        let env = setup_env(vec![vec![text("m1", "答"), finish("m1")]], None, None, None).await;
        // 恰一条 remote: 映射 → 回退命中。
        env.inbound.ensure_identity_mapping("conv-sole").await;
        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "grant_respond",
                tui_grant_args(true, None),
            ))
            .await;
        wait_event(&env.events, "chat_finished").await;
        assert!(!env.conversations.messages("conv-sole").await.is_empty());

        // 多条映射 → 不猜不补。
        env.inbound.ensure_identity_mapping("conv-other").await;
        let before = env.conversations.messages("conv-other").await.len();
        env.inbound
            .dispatch(&cmd_frame(
                "c2",
                "grant_respond",
                tui_grant_args(true, None),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            env.conversations.messages("conv-other").await.len(),
            before,
            "多条 remote 会话时不得猜测补回合目标"
        );
    }

    /// 设备帧硬闸(spec 2026-10-19 §5.2 / §10.1-7):带 from_device_id 的
    /// cmd 帧一律拒收 —— 不起 turn、不建会话、不登记 dedup、不产生任何
    /// 下行帧(无广播)。这是现网「设备伪装 SPA 命令 → 静默 turn」的封堵。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn device_frames_are_rejected_without_turn_or_broadcast() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        // args 形状无关紧要:入口即拒,解析永不发生。
        let cases = [
            ("chat_send", serde_json::json!({"user_text": "hi"})),
            ("chat_abort", serde_json::json!({"conversation_id": "c1"})),
            (
                "agent_command",
                serde_json::json!({"tab_id": "t1", "text": "/clear", "agent_id": "kimi-code"}),
            ),
        ];
        for (cmd, args) in &cases {
            let env = setup_env(vec![], None, None, None).await; // 空脚本:起 turn 即 panic
            let mut frame = cmd_frame("c1", cmd, args.clone());
            frame.from_device_id = Some("dev-x".into());
            frame.from_client_id = None; // 设备帧只有盖章 id,没有 client id
            env.inbound.dispatch(&frame).await;
            assert!(
                env.downlink.snapshot().is_empty(),
                "{cmd}: 设备帧不得产生任何下行帧(含 error;那会广播给房间)"
            );
            assert!(env.events.kinds().is_empty(), "{cmd}: 不得起 turn");
            assert!(
                env.sessions.lock().await.conv_ids().is_empty(),
                "{cmd}: 不得建会话"
            );
        }
        // 终审 I-2:不止断言事件名出现 —— level=warn、tag=remote、
        // payload 键集恰为 {event, kind},且 kind 值 = 命令名(取自
        // payload["cmd"],天然有界)。
        let log = home.app_log_content();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let rejected: Vec<&serde_json::Value> = lines
            .iter()
            .filter(|l| l["payload"]["event"] == "remote_device_frame_rejected")
            .collect();
        assert_eq!(
            rejected.len(),
            cases.len(),
            "每个被拒 cmd 各落一条 app_log, got: {log}"
        );
        for line in &rejected {
            assert_eq!(line["tag"], "remote", "tag 须为 remote");
            assert_eq!(line["level"], "warn", "level 须为 warn");
            let payload = line["payload"].as_object().expect("payload 须为对象");
            let mut keys: Vec<&str> = payload.keys().map(|s| s.as_str()).collect();
            keys.sort();
            assert_eq!(
                keys,
                vec!["event", "kind"],
                "payload 键集须恰为 {{event, kind}}"
            );
            let kind = payload["kind"].as_str().unwrap_or("");
            assert!(
                kind.chars().count() <= 64,
                "kind(命令名)须截 64 字符: {kind}"
            );
        }
        let logged_kinds: std::collections::BTreeSet<&str> = rejected
            .iter()
            .filter_map(|l| l["payload"]["kind"].as_str())
            .collect();
        let expected_kinds: std::collections::BTreeSet<&str> =
            cases.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            logged_kinds, expected_kinds,
            "kind 值须为命令名(取自 payload[\"cmd\"])"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn missing_or_blank_client_id_rejected_and_reject_logs_throttled() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let env = setup_env(vec![], None, None, None).await;

        for client_id in [None, Some("   ".to_owned())] {
            for _ in 0..10 {
                let mut frame =
                    cmd_frame("c1", "chat_send", serde_json::json!({"user_text": "hi"}));
                frame.from_device_id = None;
                frame.from_client_id = client_id.clone();
                env.inbound.dispatch(&frame).await;
            }
        }
        assert!(env.downlink.snapshot().is_empty());
        assert!(env.events.kinds().is_empty());

        let log = home.app_log_content();
        let missing_logs = log
            .lines()
            .filter(|l| l.contains("remote_missing_client_id_rejected"))
            .count();
        assert_eq!(
            missing_logs, 1,
            "同命令重复缺失 client_id 帧只应落一条限流告警, got: {log}"
        );
    }

    #[tokio::test]
    async fn path_traversal_conversation_id_rejected_across_all_handlers() {
        let env = setup_env(vec![], None, None, None).await;
        let cases = [
            ("../remote/peers", "path separators or NUL"),
            ("/etc/passwd", "path separators or NUL"),
            (".hidden", "start with '.'"),
            ("a\\b", "path separators or NUL"),
        ];
        let mut expected_reasons = Vec::with_capacity(16);
        for (idx, (bad_conv, expected_reason)) in cases.iter().enumerate() {
            env.inbound
                .dispatch(&cmd_frame(
                    &format!("c-chat-{idx}"),
                    "chat_send",
                    serde_json::json!({"conversation_id": bad_conv, "user_text": "hi"}),
                ))
                .await;
            expected_reasons.push(*expected_reason);

            env.inbound
                .dispatch(&cmd_frame(
                    &format!("c-abort-{idx}"),
                    "chat_abort",
                    serde_json::json!({"conversation_id": bad_conv}),
                ))
                .await;
            expected_reasons.push(*expected_reason);

            env.inbound
                .dispatch(&cmd_frame(
                    &format!("c-tui-{idx}"),
                    "grant_respond",
                    serde_json::json!({
                        "grant": "tui_control",
                        "allow": true,
                        "tab_id": "t1",
                        "pid": 42,
                        "agent_id": "codex",
                        "conversation_id": bad_conv
                    }),
                ))
                .await;
            expected_reasons.push(*expected_reason);

            env.inbound
                .dispatch(&cmd_frame(
                    &format!("c-cfg-{idx}"),
                    "grant_respond",
                    serde_json::json!({
                        "grant": "agent_config_edit",
                        "allow": true,
                        "agent_id": "claude-code",
                        "conversation_id": bad_conv,
                        "keys": ["model"]
                    }),
                ))
                .await;
            expected_reasons.push(*expected_reason);
        }
        let errs = env.downlink.of_kind("error");
        assert_eq!(errs.len(), 16, "4 个路径遍历用例 × 4 入口均应返回 error");
        for (idx, (err, expected_reason)) in errs.iter().zip(expected_reasons.iter()).enumerate() {
            assert_eq!(err["code"], "invalid", "idx={idx}: {err}");
            let msg = err["message"].as_str().unwrap_or("");
            assert!(
                !msg.contains("无法解析的命令帧"),
                "idx={idx} 必须触达真实业务处理器而非 serde 解析失败: {err}"
            );
            assert!(
                msg.contains(expected_reason),
                "idx={idx} 错误文案应包含 validate_session_id 原因 {expected_reason:?}: {err}"
            );
        }
        assert!(env.downlink.of_kind("ack").is_empty());
        assert!(env.events.kinds().is_empty());
        assert!(env.sessions.lock().await.conv_ids().is_empty());
        assert!(
            !control_grants::is_granted(&env.inbound.cfg.control_grants, "t1", "codex", 42),
            "被拒路径遍历请求绝不得写入 control_grants"
        );
        for (bad_conv, _) in &cases {
            assert!(
                !config_edit_grants::is_granted(
                    &env.inbound.cfg.config_edit_grants,
                    bad_conv,
                    "claude-code"
                ),
                "被拒路径遍历请求绝不得写入 config_edit_grants: {bad_conv}"
            );
        }

        // 正向基线：合法 conversation_id 通过全部 4 个处理器，回 4 个 ack、0 个 error，并真实落盘两类授权。
        let env_ok = setup_env(
            vec![
                vec![text("m1", "ok-chat"), finish("m1")],
                vec![text("m2", "ok-resume-1"), finish("m2")],
                vec![text("m3", "ok-resume-2"), finish("m3")],
            ],
            None,
            None,
            None,
        )
        .await;
        env_ok
            .inbound
            .dispatch(&cmd_frame(
                "ok-chat",
                "chat_send",
                serde_json::json!({"conversation_id": "conv-valid-1", "user_text": "hi"}),
            ))
            .await;
        env_ok
            .inbound
            .dispatch(&cmd_frame(
                "ok-abort",
                "chat_abort",
                serde_json::json!({"conversation_id": "conv-valid-1"}),
            ))
            .await;
        env_ok
            .inbound
            .dispatch(&cmd_frame(
                "ok-tui",
                "grant_respond",
                serde_json::json!({
                    "grant": "tui_control",
                    "allow": true,
                    "tab_id": "t1",
                    "pid": 42,
                    "agent_id": "codex",
                    "conversation_id": "conv-valid-1"
                }),
            ))
            .await;
        env_ok
            .inbound
            .dispatch(&cmd_frame(
                "ok-cfg",
                "grant_respond",
                serde_json::json!({
                    "grant": "agent_config_edit",
                    "allow": true,
                    "agent_id": "claude-code",
                    "conversation_id": "conv-valid-1",
                    "keys": ["model"]
                }),
            ))
            .await;
        assert_eq!(
            env_ok.downlink.of_kind("ack").len(),
            4,
            "合法 conversation_id 应通过全部 4 个处理器: {:?}",
            env_ok.downlink.snapshot()
        );
        assert!(
            env_ok.downlink.of_kind("error").is_empty(),
            "合法 conversation_id 不得产生 error 帧: {:?}",
            env_ok.downlink.of_kind("error")
        );
        assert!(
            control_grants::is_granted(&env_ok.inbound.cfg.control_grants, "t1", "codex", 42),
            "合法 tui_control 授权必须真实写入 control_grants"
        );
        assert!(
            config_edit_grants::is_granted(
                &env_ok.inbound.cfg.config_edit_grants,
                "conv-valid-1",
                "claude-code"
            ),
            "合法 agent_config_edit 授权必须真实写入 config_edit_grants"
        );
    }

    #[test]
    fn deferred_key_guard_cleans_key_on_panic_unwind() {
        let keys = Arc::new(StdMutex::new(HashSet::new()));
        keys.lock().unwrap().insert("k1".into());
        let keys_clone = keys.clone();
        let res = std::panic::catch_unwind(move || {
            let _guard = DeferredKeyGuard {
                keys: keys_clone,
                key: "k1".into(),
            };
            panic!("simulated cancel/panic");
        });
        assert!(res.is_err());
        assert!(
            keys.lock().unwrap().is_empty(),
            "DeferredKeyGuard Drop 必须在 unwind 时清理 key"
        );
    }

    #[tokio::test]
    async fn remote_inbound_forces_single_hop_remote_bridge_none() {
        use crate::remote::peer_agent_access::{
            RemoteAgentBridge, RemoteAgentEntry, RemoteReadOutput, RemoteWriteInput,
            RemoteWriteOutcome, TargetResolution,
        };
        use crate::remote::peer_protocol::PeerErrorCode;

        struct StubBridge;
        #[async_trait::async_trait]
        impl RemoteAgentBridge for StubBridge {
            fn self_device_id(&self) -> Option<String> {
                Some("self".into())
            }
            fn list_agents(&self, _: Option<&str>) -> Vec<RemoteAgentEntry> {
                vec![]
            }
            fn resolve_remote(&self, _: &str, _: Option<&str>) -> TargetResolution {
                TargetResolution::NotFound
            }
            async fn read_screen(
                &self,
                _: &RemoteAgentEntry,
                _: Option<u64>,
                _: bool,
            ) -> Result<RemoteReadOutput, PeerErrorCode> {
                Err(PeerErrorCode::Internal)
            }
            async fn read_report(
                &self,
                _: &RemoteAgentEntry,
                _: Option<u64>,
                _: bool,
            ) -> Result<RemoteReadOutput, PeerErrorCode> {
                Err(PeerErrorCode::Internal)
            }
            async fn write_input(
                &self,
                _: &RemoteAgentEntry,
                _: RemoteWriteInput,
            ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
                Err(PeerErrorCode::Internal)
            }
            async fn answer_menu(
                &self,
                _: &RemoteAgentEntry,
                _: String,
                _: String,
            ) -> Result<(), PeerErrorCode> {
                Err(PeerErrorCode::Internal)
            }
            async fn send_grant_decision(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<(), String> {
                Err("stub".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let conversations = ConversationStore::new_persistent(dir.path().join("convs")).await;
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        let mut cfg = test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        cfg.remote_bridge = Some(Arc::new(StubBridge));
        let (_tx, rx) = watch::channel(false);
        let inbound = RemoteInbound::new(RemoteInboundDeps {
            sessions,
            conversations,
            dedup: Arc::new(Mutex::new(MsgIdDedup::new(8))),
            abort_flags: Arc::new(Mutex::new(HashMap::new())),
            cfg,
            clients: scripted_factory(vec![]),
            downlink: FakeDownlink::new(),
            event_sink: Arc::new(CaptureSink::default()),
            device: DeviceInfo {
                device_id: "d1".into(),
                device_name: "dev".into(),
                app_version: "1".into(),
            },
            agent_control: None,
            snapshot_source: None,
            sessions_source: None,
            shutdown: rx,
            resume_max_wait: Duration::from_secs(1),
            resume_poll: Duration::from_millis(10),
        });
        assert!(
            inbound.cfg.remote_bridge.is_none(),
            "RemoteInbound 必须强制 remote_bridge = None（SPA 单跳隔离）"
        );
    }

    #[tokio::test]
    async fn shutdown_blocks_all_commands_including_grants_and_malformed_frames() {
        let control = Arc::new(FakeAgentControl::default());
        let env = setup_env(
            vec![],
            Some(control.clone()),
            Some(FakeSnapshotSource::with_conversations(vec![])),
            Some(Arc::new(FakeSessionsSource::default())),
        )
        .await;
        writer_store::mark_grant_request_pending(
            &env.inbound.cfg.terminal_writers,
            "tab-1",
            "kimi-code",
            8152,
        );
        config_edit_grants::mark_edit_request_pending(
            &env.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code",
        );

        env.shutdown_tx.send(true).unwrap();

        for frame in [
            cmd_frame("p", "ping", serde_json::Value::Null),
            cmd_frame("n", "chat_new", serde_json::Value::Null),
            cmd_frame(
                "cs",
                "chat_send",
                serde_json::json!({"conversation_id": "conv-1", "user_text": "hi"}),
            ),
            cmd_frame(
                "ca",
                "chat_abort",
                serde_json::json!({"conversation_id": "conv-1"}),
            ),
            cmd_frame("as", "agents_snapshot", serde_json::Value::Null),
            cmd_frame("sr", "snapshot_req", serde_json::json!({"page": 1})),
            cmd_frame("sl", "sessions_list", serde_json::Value::Null),
            cmd_frame(
                "srd",
                "session_read",
                serde_json::json!({"session_id": "s1"}),
            ),
            cmd_frame("gt", "grant_respond", tui_grant_args(true, Some("conv-g"))),
            cmd_frame(
                "ge",
                "grant_respond",
                edit_grant_args(true, serde_json::json!(["model"])),
            ),
            cmd_frame(
                "ac",
                "agent_command",
                serde_json::json!({"tab_id": "tab-1", "text": "/model", "agent_id": "kimi-code"}),
            ),
            cmd_frame(
                "ia",
                "interaction_answer",
                serde_json::json!({"tab_id": "tab-1", "key": "1"}),
            ),
            up_frame(serde_json::json!({"kind": "bad", "cmd_id": "bad"})),
        ] {
            env.inbound.dispatch(&frame).await;
        }

        assert!(env.conversations.list().await.is_empty());
        assert!(env.sessions.lock().await.conv_ids().is_empty());
        assert!(env.events.kinds().is_empty());
        assert!(!control_grants::is_granted(
            &env.inbound.cfg.control_grants,
            "tab-1",
            "kimi-code",
            8152
        ));
        assert!(!config_edit_grants::is_granted(
            &env.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code"
        ));
        assert!(control.commands.lock().unwrap().is_empty());
        assert!(control.answers.lock().unwrap().is_empty());
        assert!(env.inbound.deferred_keys.lock().unwrap().is_empty());
        assert!(env.downlink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn shutdown_inside_agent_command_validator_and_in_flight_ports_has_zero_side_effects() {
        struct BarrierControl {
            ac_entered: Arc<tokio::sync::Notify>,
            ia_entered: Arc<tokio::sync::Notify>,
            proceed: Arc<tokio::sync::Notify>,
            written: StdMutex<Vec<(String, String, String)>>,
            answered: StdMutex<Vec<(String, String)>>,
        }

        #[async_trait]
        impl RemoteAgentControl for BarrierControl {
            async fn agent_command(
                &self,
                _tab_id: &str,
                _text: &str,
                _agent_id: &str,
            ) -> Result<(), String> {
                panic!("agent_command_validated must be called instead of raw agent_command");
            }

            async fn agent_command_validated(
                &self,
                tab_id: &str,
                text: &str,
                agent_id: &str,
                _generation: Option<&str>,
                validate: AgentCommandValidator,
            ) -> Result<(), String> {
                self.ac_entered.notify_one();
                self.proceed.notified().await;
                validate()?;
                self.written.lock().unwrap().push((
                    tab_id.to_string(),
                    text.to_string(),
                    agent_id.to_string(),
                ));
                Ok(())
            }

            async fn interaction_answer(&self, _tab_id: &str, _key: &str) -> Result<(), String> {
                panic!(
                    "interaction_answer_validated must be called instead of raw interaction_answer"
                );
            }

            async fn interaction_answer_validated(
                &self,
                tab_id: &str,
                key: &str,
                validate: AgentCommandValidator,
            ) -> Result<(), String> {
                self.ia_entered.notify_one();
                self.proceed.notified().await;
                validate()?;
                self.answered
                    .lock()
                    .unwrap()
                    .push((tab_id.to_string(), key.to_string()));
                Ok(())
            }
        }

        struct BarrierSnapshotSource {
            entered: Arc<tokio::sync::Notify>,
            proceed: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl RemoteSnapshotSource for BarrierSnapshotSource {
            async fn agent_status(&self) -> Result<Vec<RemoteAgentStatusEntry>, String> {
                self.entered.notify_one();
                self.proceed.notified().await;
                Ok(vec![])
            }

            async fn snapshot_data(&self) -> Result<RemoteSnapshotData, String> {
                self.entered.notify_one();
                self.proceed.notified().await;
                Ok(RemoteSnapshotData::default())
            }
        }

        struct BarrierSessionsSource {
            entered: Arc<tokio::sync::Notify>,
            proceed: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl RemoteSessionsSource for BarrierSessionsSource {
            async fn list_sessions(&self) -> Result<Vec<serde_json::Value>, String> {
                self.entered.notify_one();
                self.proceed.notified().await;
                Ok(vec![serde_json::json!({"session_id": "s1"})])
            }

            async fn read_session(
                &self,
                _session_id: &str,
            ) -> Result<Vec<serde_json::Value>, String> {
                self.entered.notify_one();
                self.proceed.notified().await;
                Ok(vec![serde_json::json!({"kind": "user-input"})])
            }
        }

        // 1) agent_command 在途被 shutdown：validator 必须在写入前拦截且零下行帧
        let ac_entered = Arc::new(tokio::sync::Notify::new());
        let ia_entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let control = Arc::new(BarrierControl {
            ac_entered: ac_entered.clone(),
            ia_entered: ia_entered.clone(),
            proceed: proceed.clone(),
            written: StdMutex::new(Vec::new()),
            answered: StdMutex::new(Vec::new()),
        });
        let snap_entered = Arc::new(tokio::sync::Notify::new());
        let snap_proceed = Arc::new(tokio::sync::Notify::new());
        let sess_entered = Arc::new(tokio::sync::Notify::new());
        let sess_proceed = Arc::new(tokio::sync::Notify::new());
        let env = setup_env(
            vec![],
            Some(control.clone()),
            Some(Arc::new(BarrierSnapshotSource {
                entered: snap_entered.clone(),
                proceed: snap_proceed.clone(),
            })),
            Some(Arc::new(BarrierSessionsSource {
                entered: sess_entered.clone(),
                proceed: sess_proceed.clone(),
            })),
        )
        .await;

        let inbound_ac = env.inbound.clone();
        let ac_handle = tokio::spawn(async move {
            inbound_ac
                .dispatch(&cmd_frame(
                    "ac-1",
                    "agent_command",
                    serde_json::json!({"tab_id": "tab-1", "text": "/model", "agent_id": "kimi-code"}),
                ))
                .await;
        });
        ac_entered.notified().await;

        let inbound_ia = env.inbound.clone();
        let ia_handle = tokio::spawn(async move {
            inbound_ia
                .dispatch(&cmd_frame(
                    "ia-1",
                    "interaction_answer",
                    serde_json::json!({"tab_id": "tab-1", "key": "1"}),
                ))
                .await;
        });
        ia_entered.notified().await;

        let inbound_snap = env.inbound.clone();
        let snap_handle = tokio::spawn(async move {
            inbound_snap
                .dispatch(&cmd_frame(
                    "sr-1",
                    "snapshot_req",
                    serde_json::json!({"page": 1}),
                ))
                .await;
        });
        snap_entered.notified().await;

        let inbound_sess = env.inbound.clone();
        let sess_handle = tokio::spawn(async move {
            inbound_sess
                .dispatch(&cmd_frame("sl-1", "sessions_list", serde_json::Value::Null))
                .await;
        });
        sess_entered.notified().await;

        // 触发 SPA 关停后放行全部在途 port
        env.shutdown_tx.send(true).unwrap();
        proceed.notify_waiters();
        snap_proceed.notify_waiters();
        sess_proceed.notify_waiters();

        ac_handle.await.unwrap();
        ia_handle.await.unwrap();
        snap_handle.await.unwrap();
        sess_handle.await.unwrap();

        assert!(
            control.written.lock().unwrap().is_empty(),
            "shutdown 后 agent_command_validated 不得写入"
        );
        assert!(
            control.answered.lock().unwrap().is_empty(),
            "shutdown 后 interaction_answer_validated 不得写入"
        );
        assert!(
            env.downlink.snapshot().is_empty(),
            "在途任务遇 shutdown 不得发任何下行 ack/error/snapshot/sessions_list: {:?}",
            env.downlink.snapshot()
        );
    }

    #[tokio::test]
    async fn shutdown_inside_interaction_answer_validator_aborts_without_write_or_downlink() {
        struct ValidatedAnswerControl {
            entered: Arc<tokio::sync::Notify>,
            proceed: Arc<tokio::sync::Notify>,
            answered: StdMutex<Vec<(String, String)>>,
            validator_errors: StdMutex<Vec<String>>,
        }

        #[async_trait]
        impl RemoteAgentControl for ValidatedAnswerControl {
            async fn agent_command(
                &self,
                _tab_id: &str,
                _text: &str,
                _agent_id: &str,
            ) -> Result<(), String> {
                unreachable!()
            }

            async fn interaction_answer(&self, _tab_id: &str, _key: &str) -> Result<(), String> {
                panic!("raw interaction_answer must not be called");
            }

            async fn interaction_answer_validated(
                &self,
                tab_id: &str,
                key: &str,
                validate: AgentCommandValidator,
            ) -> Result<(), String> {
                validate()?;
                self.entered.notify_one();
                self.proceed.notified().await;
                if let Err(err) = validate() {
                    self.validator_errors.lock().unwrap().push(err.clone());
                    return Err(err);
                }
                self.answered
                    .lock()
                    .unwrap()
                    .push((tab_id.to_string(), key.to_string()));
                Ok(())
            }
        }

        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let control = Arc::new(ValidatedAnswerControl {
            entered: entered.clone(),
            proceed: proceed.clone(),
            answered: StdMutex::new(Vec::new()),
            validator_errors: StdMutex::new(Vec::new()),
        });
        let env = setup_env(vec![], Some(control.clone()), None, None).await;

        let inbound = env.inbound.clone();
        let handle = tokio::spawn(async move {
            inbound
                .dispatch(&cmd_frame(
                    "ia-val-1",
                    "interaction_answer",
                    serde_json::json!({"tab_id": "tab-1", "key": "2"}),
                ))
                .await;
        });
        entered.notified().await;
        env.shutdown_tx.send(true).unwrap();
        proceed.notify_one();
        handle.await.unwrap();

        assert_eq!(
            control.validator_errors.lock().unwrap().as_slice(),
            &["spa_disabled".to_string()]
        );
        assert!(control.answered.lock().unwrap().is_empty());
        assert!(env.downlink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn shutdown_while_waiting_on_locks_aborts_chat_send_grant_resume_and_chat_abort() {
        let env = setup_env(vec![], None, None, None).await; // 空脚本：若进 run_chat 即 panic

        // 注册一个在途 abort_flag，后续验证 chat_abort 遇 shutdown 不得触发 abort
        let (abort_tx, abort_rx) = watch::channel(false);
        env.abort_flags
            .lock()
            .await
            .insert("conv-abort".into(), Arc::new(abort_tx));

        // 1) 持 sessions 锁阻塞 chat_send 的 ensure_identity_mapping，再触发 shutdown 后放锁
        let sess_guard = env.sessions.lock().await;
        let inbound_chat = env.inbound.clone();
        let chat_handle = tokio::spawn(async move {
            inbound_chat
                .dispatch(&cmd_frame(
                    "cs-1",
                    "chat_send",
                    serde_json::json!({"conversation_id": "conv-race", "user_text": "do not run"}),
                ))
                .await;
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // 2) 持 abort_flags 锁阻塞 chat_abort，再触发 shutdown 后放锁
        let abort_guard = env.abort_flags.lock().await;
        let inbound_abort = env.inbound.clone();
        let abort_handle = tokio::spawn(async move {
            inbound_abort
                .dispatch(&cmd_frame(
                    "ca-1",
                    "chat_abort",
                    serde_json::json!({"conversation_id": "conv-abort"}),
                ))
                .await;
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        env.shutdown_tx.send(true).unwrap();
        drop(sess_guard);
        drop(abort_guard);

        chat_handle.await.unwrap();
        abort_handle.await.unwrap();

        assert!(
            env.sessions.lock().await.conv_ids().is_empty(),
            "shutdown 后不得预置 sessions 映射"
        );
        assert!(env.conversations.list().await.is_empty());
        assert!(env.events.kinds().is_empty());
        assert!(!*abort_rx.borrow(), "shutdown 后 chat_abort 不得触发 abort");
        assert!(env.downlink.snapshot().is_empty());

        // 3) grant_respond(tui_control / agent_config_edit) 在 shutdown 后零授权落盘、零补回合、零下行帧
        env.inbound
            .dispatch(&cmd_frame(
                "gr-1",
                "grant_respond",
                tui_grant_args(true, Some("conv-g")),
            ))
            .await;
        env.inbound
            .dispatch(&cmd_frame(
                "gr-2",
                "grant_respond",
                edit_grant_args(true, serde_json::json!(["model"])),
            ))
            .await;
        assert!(!control_grants::is_granted(
            &env.inbound.cfg.control_grants,
            "tab-1",
            "kimi-code",
            8152
        ));
        assert!(!config_edit_grants::is_granted(
            &env.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code"
        ));
        assert!(env.inbound.deferred_keys.lock().unwrap().is_empty());
        assert!(env.downlink.snapshot().is_empty());
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn shutdown_while_grant_resume_awaits_lock_cancels_before_fire() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let env = setup_env(vec![], None, None, None).await; // 空脚本：若补回合进 run_chat 即 panic
        env.inbound.ensure_identity_mapping("conv-sole").await;

        // 持 sessions 锁模拟 deferred_resume_should_fire 在 resume_eligible 等锁期间发生 shutdown
        let sess_guard = env.sessions.lock().await;
        let req = ResumeRequest {
            chat_id: "conv-sole".into(),
            text: "[host] retry".into(),
            write_watch: None,
            sender: "cli-1".into(),
        };
        let sessions_c = env.sessions.clone();
        let abort_c = env.abort_flags.clone();
        let writers_c = env.inbound.cfg.terminal_writers.clone();
        let shutdown_rx = env.inbound.shutdown.clone();
        let handle = tokio::spawn(async move {
            deferred_resume_should_fire(
                &req,
                &sessions_c,
                &abort_c,
                &writers_c,
                Duration::from_secs(2),
                Duration::from_millis(10),
                shutdown_rx,
            )
            .await
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        env.shutdown_tx.send(true).unwrap();
        drop(sess_guard);

        let verdict = handle.await.unwrap();
        assert_eq!(verdict, ResumeVerdict::Stopped);
        assert!(env.conversations.messages("conv-sole").await.is_empty());
        assert!(env.downlink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn grant_tui_control_shutdown_gate_barrier_blocks_commit_and_positive_baseline_succeeds()
    {
        // 1) 负向门控竞态：在 grant_tui_control 进入 commit_if_not_shutdown 前一刻关停 SPA，
        //    必须零授权写入、不清 pending、零 ack、零补回合。
        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let entered_h = entered.clone();
        let proceed_h = proceed.clone();
        let hook: BeforeGrantCommitHook = Arc::new(move || {
            let entered_h = entered_h.clone();
            let proceed_h = proceed_h.clone();
            Box::pin(async move {
                entered_h.notify_one();
                proceed_h.notified().await;
            })
        });

        let mut env = setup_env(
            vec![vec![text("m1", "已重试写入"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env.inbound.ensure_identity_mapping("conv-g").await;
        let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
        env.inbound = env
            .inbound
            .with_shutdown_gate(gate.clone())
            .with_before_grant_commit_hook(hook);

        assert!(
            writer_store::mark_grant_request_pending(
                &env.inbound.cfg.terminal_writers,
                "tab-1",
                "kimi-code",
                8152,
            ),
            "基线必须能登记待决授权"
        );

        let inbound = env.inbound.clone();
        let task = tokio::spawn(async move {
            inbound
                .dispatch(&cmd_frame(
                    "c-tui-race",
                    "grant_respond",
                    tui_grant_args(true, Some("conv-g")),
                ))
                .await;
        });

        entered.notified().await;
        {
            let tx = gate.lock();
            tx.send(true).unwrap();
        }
        proceed.notify_one();
        task.await.unwrap();

        assert!(
            !control_grants::is_granted(
                &env.inbound.cfg.control_grants,
                "tab-1",
                "kimi-code",
                8152
            ),
            "关停赢下门控后不得写入 control_grants"
        );
        assert!(
            !writer_store::mark_grant_request_pending(
                &env.inbound.cfg.terminal_writers,
                "tab-1",
                "kimi-code",
                8152,
            ),
            "关停赢下门控后不得清除 terminal_writers 待决标记"
        );
        assert!(
            env.downlink.snapshot().is_empty(),
            "关停赢下门控后不得发出 ack 或其他下行帧: {:?}",
            env.downlink.snapshot()
        );
        assert!(
            env.inbound.deferred_keys.lock().unwrap().is_empty(),
            "关停赢下门控后不得登记补回合"
        );
        assert!(env.events.kinds().is_empty(), "不得触发任何 LLM 事件");
        assert!(
            env.conversations.messages("conv-g").await.is_empty(),
            "不得写入补回合 [host] 消息"
        );

        // 2) 同夹具正向基线：不触发关停，相同 hook + gate 必须落盘授权、清 pending、发 ack 并补回合。
        let entered_ok = Arc::new(tokio::sync::Notify::new());
        let proceed_ok = Arc::new(tokio::sync::Notify::new());
        let entered_ok_h = entered_ok.clone();
        let proceed_ok_h = proceed_ok.clone();
        let hook_ok: BeforeGrantCommitHook = Arc::new(move || {
            let entered_ok_h = entered_ok_h.clone();
            let proceed_ok_h = proceed_ok_h.clone();
            Box::pin(async move {
                entered_ok_h.notify_one();
                proceed_ok_h.notified().await;
            })
        });

        let mut env_ok = setup_env(
            vec![vec![text("m1", "已重试写入"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env_ok.inbound.ensure_identity_mapping("conv-g").await;
        let gate_ok = Arc::new(FastMutex::new(env_ok.shutdown_tx.clone()));
        env_ok.inbound = env_ok
            .inbound
            .with_shutdown_gate(gate_ok.clone())
            .with_before_grant_commit_hook(hook_ok);

        assert!(writer_store::mark_grant_request_pending(
            &env_ok.inbound.cfg.terminal_writers,
            "tab-1",
            "kimi-code",
            8152,
        ));

        let inbound_ok = env_ok.inbound.clone();
        let task_ok = tokio::spawn(async move {
            inbound_ok
                .dispatch(&cmd_frame(
                    "c-tui-ok",
                    "grant_respond",
                    tui_grant_args(true, Some("conv-g")),
                ))
                .await;
        });

        entered_ok.notified().await;
        proceed_ok.notify_one();
        task_ok.await.unwrap();

        assert!(
            control_grants::is_granted(
                &env_ok.inbound.cfg.control_grants,
                "tab-1",
                "kimi-code",
                8152
            ),
            "未关停时必须写入 control_grants"
        );
        assert!(
            writer_store::mark_grant_request_pending(
                &env_ok.inbound.cfg.terminal_writers,
                "tab-1",
                "kimi-code",
                8152,
            ),
            "未关停时必须已清除 pending（重新登记应返回 true）"
        );
        let acks = env_ok.downlink.of_kind("ack");
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0]["cmd_id"], "c-tui-ok");
        wait_event(&env_ok.events, "chat_finished").await;

        // 3) 锁互斥验证：commit_if_not_shutdown 执行闭包的整个期间必须持有 shutdown_gate。
        let lock_held = env_ok
            .inbound
            .commit_if_not_shutdown(|| gate_ok.try_lock().is_none());
        assert_eq!(lock_held, Some(true));
    }

    #[tokio::test]
    async fn grant_config_edit_shutdown_gate_barrier_blocks_commit_and_positive_baseline_succeeds()
    {
        // 1) 负向门控竞态：在 grant_config_edit 进入 commit_if_not_shutdown 前一刻关停 SPA，
        //    必须零授权写入、不清 pending、零 ack、零补回合。
        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let entered_h = entered.clone();
        let proceed_h = proceed.clone();
        let hook: BeforeGrantCommitHook = Arc::new(move || {
            let entered_h = entered_h.clone();
            let proceed_h = proceed_h.clone();
            Box::pin(async move {
                entered_h.notify_one();
                proceed_h.notified().await;
            })
        });

        let mut env = setup_env(
            vec![vec![text("m1", "已改"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env.inbound.ensure_identity_mapping("conv-e").await;
        let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
        env.inbound = env
            .inbound
            .with_shutdown_gate(gate.clone())
            .with_before_grant_commit_hook(hook);

        assert!(
            config_edit_grants::mark_edit_request_pending(
                &env.inbound.cfg.config_edit_grants,
                "conv-e",
                "claude-code",
            ),
            "基线必须能登记 config_edit 待决授权"
        );

        let inbound = env.inbound.clone();
        let task = tokio::spawn(async move {
            inbound
                .dispatch(&cmd_frame(
                    "c-edit-race",
                    "grant_respond",
                    edit_grant_args(true, serde_json::json!(["model"])),
                ))
                .await;
        });

        entered.notified().await;
        {
            let tx = gate.lock();
            tx.send(true).unwrap();
        }
        proceed.notify_one();
        task.await.unwrap();

        assert!(
            !config_edit_grants::is_granted(
                &env.inbound.cfg.config_edit_grants,
                "conv-e",
                "claude-code",
            ),
            "关停赢下门控后不得写入 config_edit_grants"
        );
        assert!(
            !config_edit_grants::mark_edit_request_pending(
                &env.inbound.cfg.config_edit_grants,
                "conv-e",
                "claude-code",
            ),
            "关停赢下门控后不得清除 config_edit_grants 待决标记"
        );
        assert!(
            env.downlink.snapshot().is_empty(),
            "关停赢下门控后不得发出 ack 或其他下行帧: {:?}",
            env.downlink.snapshot()
        );
        assert!(env.inbound.deferred_keys.lock().unwrap().is_empty());
        assert!(env.events.kinds().is_empty());
        assert!(env.conversations.messages("conv-e").await.is_empty());

        // 2) 同夹具正向基线：不触发关停，相同 hook + gate 必须落盘授权、清 pending、发 ack 并补回合。
        let entered_ok = Arc::new(tokio::sync::Notify::new());
        let proceed_ok = Arc::new(tokio::sync::Notify::new());
        let entered_ok_h = entered_ok.clone();
        let proceed_ok_h = proceed_ok.clone();
        let hook_ok: BeforeGrantCommitHook = Arc::new(move || {
            let entered_ok_h = entered_ok_h.clone();
            let proceed_ok_h = proceed_ok_h.clone();
            Box::pin(async move {
                entered_ok_h.notify_one();
                proceed_ok_h.notified().await;
            })
        });

        let mut env_ok = setup_env(
            vec![vec![text("m1", "已改"), finish("m1")]],
            None,
            None,
            None,
        )
        .await;
        env_ok.inbound.ensure_identity_mapping("conv-e").await;
        let gate_ok = Arc::new(FastMutex::new(env_ok.shutdown_tx.clone()));
        env_ok.inbound = env_ok
            .inbound
            .with_shutdown_gate(gate_ok)
            .with_before_grant_commit_hook(hook_ok);

        assert!(config_edit_grants::mark_edit_request_pending(
            &env_ok.inbound.cfg.config_edit_grants,
            "conv-e",
            "claude-code",
        ));

        let inbound_ok = env_ok.inbound.clone();
        let task_ok = tokio::spawn(async move {
            inbound_ok
                .dispatch(&cmd_frame(
                    "c-edit-ok",
                    "grant_respond",
                    edit_grant_args(true, serde_json::json!(["model"])),
                ))
                .await;
        });

        entered_ok.notified().await;
        proceed_ok.notify_one();
        task_ok.await.unwrap();

        assert!(
            config_edit_grants::covers(
                &env_ok.inbound.cfg.config_edit_grants,
                "conv-e",
                "claude-code",
                &["model".to_string()],
            ),
            "未关停时必须写入 config_edit_grants"
        );
        assert!(
            config_edit_grants::mark_edit_request_pending(
                &env_ok.inbound.cfg.config_edit_grants,
                "conv-e",
                "claude-code",
            ),
            "未关停时必须已清除 pending（重新登记应返回 true）"
        );
        let acks = env_ok.downlink.of_kind("ack");
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0]["cmd_id"], "c-edit-ok");
        wait_event(&env_ok.events, "chat_finished").await;
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn rejected_frame_log_uses_closed_set_kind_without_leaking_secrets_or_evicting_throttle()
    {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let env = setup_env(vec![], None, None, None).await;

        let secret_cmd = "sk-ant-api03-secret-cmd-1234567890abcdef1234567890";

        // 1) 未校验 cmd 携带密钥（device frame + missing client_id 两条路径）：只落 kind="unknown"，零密钥字节
        let mut dev_secret = cmd_frame("c-s1", secret_cmd, serde_json::json!({}));
        dev_secret.from_device_id = Some("dev-attacker".into());
        dev_secret.from_client_id = None;
        env.inbound.dispatch(&dev_secret).await;

        let mut missing_secret = cmd_frame("c-s2", secret_cmd, serde_json::json!({}));
        missing_secret.from_device_id = None;
        missing_secret.from_client_id = None;
        env.inbound.dispatch(&missing_secret).await;

        // 2) 100 个不同未知 cmd 均归一化为 "unknown"，不得绕过限流驱逐缓存刷爆日志
        for i in 0..100 {
            let mut f = cmd_frame(
                &format!("c-u-{i}"),
                &format!("attacker_unique_cmd_{i}_{secret_cmd}"),
                serde_json::json!({}),
            );
            f.from_device_id = Some("dev-attacker".into());
            f.from_client_id = None;
            env.inbound.dispatch(&f).await;
        }

        // 3) kind == "peer" 的设备帧归类为 "peer"
        let mut peer_frame = up_frame(serde_json::json!({
            "kind": "peer",
            "cmd": "unrecognized_peer_subcmd",
        }));
        peer_frame.from_device_id = Some("dev-peer".into());
        peer_frame.from_client_id = None;
        env.inbound.dispatch(&peer_frame).await;

        let log = home.app_log_content();
        assert!(
            !log.contains(secret_cmd)
                && !log.contains("sk-ant-api03")
                && !log.contains("attacker_unique_cmd"),
            "未校验 cmd 字符串绝不得落入 app_log: {log}"
        );
        let parsed: Vec<serde_json::Value> = log
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let dev_unknown: Vec<_> = parsed
            .iter()
            .filter(|l| {
                l["payload"]["event"] == "remote_device_frame_rejected"
                    && l["payload"]["kind"] == "unknown"
            })
            .collect();
        assert_eq!(
            dev_unknown.len(),
            1,
            "101 条不同未知 cmd 必须合并到同一 unknown 限流键且只落 1 条: {log}"
        );
        let missing_unknown: Vec<_> = parsed
            .iter()
            .filter(|l| {
                l["payload"]["event"] == "remote_missing_client_id_rejected"
                    && l["payload"]["kind"] == "unknown"
            })
            .collect();
        assert_eq!(
            missing_unknown.len(),
            1,
            "missing_client_id unknown 只落 1 条: {log}"
        );
        let dev_peer: Vec<_> = parsed
            .iter()
            .filter(|l| {
                l["payload"]["event"] == "remote_device_frame_rejected"
                    && l["payload"]["kind"] == "peer"
            })
            .collect();
        assert_eq!(dev_peer.len(), 1, "peer 帧应归类为 kind=peer: {log}");
    }

    #[tokio::test]
    async fn spa_live_check_and_inbound_gate_block_chat_new_abort_mapping_and_chat_send_without_error_frame(
    ) {
        // 1) chat_new 等 sessions 锁期间 SPA 失活：零会话创建、零映射、零下行帧
        {
            let mut env = setup_env(vec![], None, None, None).await;
            let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let live_c = live.clone();
            let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
            env.inbound = env
                .inbound
                .with_shutdown_gate(gate)
                .with_spa_live_check(Arc::new(move || {
                    live_c.load(std::sync::atomic::Ordering::SeqCst)
                }));

            let sess_guard = env.sessions.lock().await;
            let inbound = env.inbound.clone();
            let task = tokio::spawn(async move {
                inbound
                    .dispatch(&cmd_frame("c-new", "chat_new", serde_json::Value::Null))
                    .await;
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            live.store(false, std::sync::atomic::Ordering::SeqCst);
            drop(sess_guard);
            task.await.unwrap();

            assert!(env.conversations.list().await.is_empty());
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.downlink.snapshot().is_empty());
        }

        // 2) chat_abort 等 abort_flags 锁期间 SPA 失活：不触发 abort、不发 ack
        {
            let mut env = setup_env(vec![], None, None, None).await;
            let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let live_c = live.clone();
            let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
            env.inbound = env
                .inbound
                .with_shutdown_gate(gate)
                .with_spa_live_check(Arc::new(move || {
                    live_c.load(std::sync::atomic::Ordering::SeqCst)
                }));

            let (abort_tx, abort_rx) = watch::channel(false);
            env.abort_flags
                .lock()
                .await
                .insert("conv-keep".into(), Arc::new(abort_tx));

            let abort_guard = env.abort_flags.lock().await;
            let inbound = env.inbound.clone();
            let task = tokio::spawn(async move {
                inbound
                    .dispatch(&cmd_frame(
                        "c-abort",
                        "chat_abort",
                        serde_json::json!({"conversation_id": "conv-keep"}),
                    ))
                    .await;
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            live.store(false, std::sync::atomic::Ordering::SeqCst);
            drop(abort_guard);
            task.await.unwrap();

            assert!(
                !*abort_rx.borrow(),
                "SPA 失活后 chat_abort 不得触发既有 abort"
            );
            assert!(env.downlink.snapshot().is_empty());
        }

        // 3) chat_send 进入 handle_inbound 后在 sessions 锁期间被撤销：
        //    InboundRevocationGate 阻止建会话/追加/起 turn，且 chat_send 压制下行 error 帧。
        {
            let mut env = setup_env(vec![], None, None, None).await;
            let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
            env.inbound = env.inbound.with_shutdown_gate(gate.clone());

            let sess_guard = env.sessions.lock().await;
            let inbound = env.inbound.clone();
            let task = tokio::spawn(async move {
                inbound
                    .dispatch(&cmd_frame(
                        "c-send-race",
                        "chat_send",
                        serde_json::json!({"user_text": "never run"}),
                    ))
                    .await;
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            gate.lock().send(true).unwrap();
            drop(sess_guard);
            task.await.unwrap();

            assert!(env.conversations.list().await.is_empty());
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.events.kinds().is_empty());
            assert!(
                env.downlink.snapshot().is_empty(),
                "撤销时 chat_send 不得下发 error 或 ack 帧: {:?}",
                env.downlink.snapshot()
            );
        }
    }

    #[tokio::test]
    async fn turn_event_sink_factory_creates_distinct_sinks_per_chat_send_turn() {
        let mut env = setup_env(
            vec![
                vec![text("m1", "第一答"), finish("m1")],
                vec![text("m2", "第二答"), finish("m2")],
            ],
            None,
            None,
            None,
        )
        .await;
        let created_sinks: Arc<StdMutex<Vec<Arc<CaptureSink>>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let created_c = created_sinks.clone();
        env.inbound = env.inbound.with_turn_event_sink_factory(Arc::new(move || {
            let sink = Arc::new(CaptureSink::default());
            created_c.lock().unwrap().push(sink.clone());
            sink
        }));

        env.inbound
            .dispatch(&cmd_frame(
                "c1",
                "chat_send",
                serde_json::json!({"conversation_id": "conv-factory", "user_text": "第一问"}),
            ))
            .await;
        let sink1 = {
            let guard = created_sinks.lock().unwrap();
            assert_eq!(guard.len(), 1, "首次 chat_send 应调用一次 factory");
            guard[0].clone()
        };
        wait_event(&sink1, "chat_finished").await;

        env.inbound
            .dispatch(&cmd_frame(
                "c2",
                "chat_send",
                serde_json::json!({"conversation_id": "conv-factory", "user_text": "第二问"}),
            ))
            .await;
        let (sink1_again, sink2) = {
            let guard = created_sinks.lock().unwrap();
            assert_eq!(guard.len(), 2, "两次 chat_send 应分别调用一次 factory");
            (guard[0].clone(), guard[1].clone())
        };
        wait_event(&sink2, "chat_finished").await;

        assert!(
            !Arc::ptr_eq(&sink1_again, &sink2),
            "同一 RemoteInbound 的两个 turn 必须获得彼此独立的 per-turn sink 实例"
        );
        let kinds1 = sink1.kinds();
        let kinds2 = sink2.kinds();
        assert!(kinds1.iter().any(|k| k == "user_message_committed"));
        assert!(kinds1.iter().any(|k| k == "text_delta"));
        assert!(kinds1.iter().any(|k| k == "chat_finished"));
        assert!(kinds2.iter().any(|k| k == "user_message_committed"));
        assert!(kinds2.iter().any(|k| k == "text_delta"));
        assert!(kinds2.iter().any(|k| k == "chat_finished"));
        assert!(
            env.events.kinds().is_empty(),
            "配置 turn_event_sink_factory 后不得再写入共享 fallback event_sink: {:?}",
            env.events.kinds()
        );
        assert_eq!(
            env.downlink.of_kind("ack").len(),
            2,
            "两轮 chat_send 都应收到 ack: {:?}",
            env.downlink.snapshot()
        );
    }

    #[tokio::test]
    async fn chat_new_holds_shutdown_gate_across_conversation_insert_and_aborts_cleanly_on_revocation(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1) 存活路径互斥证明：create_with_guard 执行 inner.insert 瞬间 shutdown_gate 必须被持有
        {
            let mut env = setup_env(vec![], None, None, None).await;
            let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
            let insert_hits = Arc::new(AtomicUsize::new(0));
            let gate_c = gate.clone();
            let hits_c = insert_hits.clone();
            env.conversations
                .set_before_create_insert_hook(Arc::new(move || {
                    assert!(
                        gate_c.try_lock().is_none(),
                        "RemoteInbound::chat_new 在 inner.insert 时必须持续持有 shutdown_gate"
                    );
                    hits_c.fetch_add(1, Ordering::SeqCst);
                }));
            env.inbound = env.inbound.with_shutdown_gate(gate.clone());

            env.inbound
                .dispatch(&cmd_frame(
                    "c-new-live",
                    "chat_new",
                    serde_json::Value::Null,
                ))
                .await;

            assert_eq!(insert_hits.load(Ordering::SeqCst), 1);
            assert!(
                gate.try_lock().is_some(),
                "chat_new 返回后必须释放 shutdown_gate"
            );
            let replies = env.downlink.of_kind("chat_new");
            assert_eq!(replies.len(), 1);
            let conv_id = replies[0]["conversation_id"].as_str().unwrap().to_string();
            assert!(env.conversations.get(&conv_id).await.is_some());
            assert_eq!(
                env.sessions
                    .lock()
                    .await
                    .get(&session_key(ChannelKind::Remote, &conv_id))
                    .as_deref(),
                Some(conv_id.as_str())
            );
        }

        // 2) 在进入 create_with_guard 提交临界区前失活：零会话、零映射、零下行帧，钩子不触发
        {
            let mut env = setup_env(vec![], None, None, None).await;
            let gate = Arc::new(FastMutex::new(env.shutdown_tx.clone()));
            let insert_hits = Arc::new(AtomicUsize::new(0));
            let hits_c = insert_hits.clone();
            env.conversations
                .set_before_create_insert_hook(Arc::new(move || {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                }));
            // dispatch(2次) + dispatch_cmd(1次) + chat_new 入口(1次) = 4 次放行，第 5 次在 lock_if_not_shutdown 翻 false
            let checks = Arc::new(AtomicUsize::new(0));
            let checks_c = checks.clone();
            env.inbound = env
                .inbound
                .with_shutdown_gate(gate)
                .with_spa_live_check(Arc::new(move || {
                    checks_c.fetch_add(1, Ordering::SeqCst) < 4
                }));

            env.inbound
                .dispatch(&cmd_frame(
                    "c-new-revoked",
                    "chat_new",
                    serde_json::Value::Null,
                ))
                .await;

            assert_eq!(checks.load(Ordering::SeqCst), 5);
            assert_eq!(insert_hits.load(Ordering::SeqCst), 0);
            assert!(env.conversations.list().await.is_empty());
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.downlink.snapshot().is_empty());
        }
    }
}
