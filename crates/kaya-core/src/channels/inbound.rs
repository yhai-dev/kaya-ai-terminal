//! IM 入站管线(spec: docs/superpowers/specs/2026-08-21-im-channels-design.md
//! §「效果等同 chat」):IM 消息 → user_input_guard → 会话映射 →
//! 复用 agent loop(`run_chat_loop`)→ 出站经 `ChannelEventSink`。
//!
//! 与 CLI(`kaya-cli/src/chat_driver.rs::run_one_turn`)的调用序列
//! 对齐:guard → append user message → abort 注册(signal-prev,
//! handle_inbound 同步路径、spawn turn 之前)→ spawn turn task →
//! spawn_batch_loop → abort 订阅 + 传播 → 取历史 → per-turn
//! ToolRegistry → run_chat_loop。差异点:
//!
//! - **turn 用 tokio::spawn fire-and-forget**:`handle_inbound` 在
//!   dedup 通过后同步返回 Ok,agent turn 的完成以出站 Finish/Error
//!   为准(照 src-tauri/src/llm_commands.rs::llm_chat 的 spawn 先例)。
//! - **per-turn registry 与桌面全集对齐**(2026-08-22 镜像对齐):
//!   probe_env / run_shell / list_dir / terminal_read / task_list
//!   (+tavily 当 search_cfg 配好;+terminal_write 当 coding 总闸开;
//!   +agent_config 当 agent_home 可解析)。terminal_read / terminal_write
//!   / agent_config 共享 TurnConfig 注入的桌面同一份 store(history /
//!   writers / grants),不再每次新建空 store —— 此前 IM 侧
//!   terminal_read 永远答「无 tab」。
//! - **client 由 ClientFactory 闭包注入**:内置 yunhou JWT provider
//!   需要 AppHandle,kaya-core 不碰;src-tauri(Task 7)注入真实
//!   provider,测试注入 ScriptedLlmClient。
//! - system prompt 不在本层准备:`run_chat_loop` 内部自会
//!   `load_system_prompt` + `upsert_system_message`(见 agent.rs
//!   Round-117 Task 2a 注释),入站管线只管把 user message 落盘。
//! - **镜像 turn 双 sink 扇出**(2026-08-22 Task 9,飞书 → 桌面
//!   反向):`mirror_ui` 为 Some 时 turn 事件经 FanoutSink 同时喂
//!   WebView 与 channel;ui 侧另手动补发 UserMessageCommitted(不发
//!   channel 侧,避免把自己刚打的话以 UserEcho 弹回 IM),与桌面
//!   llm_chat 命令层的同一事件语义对齐。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex as FastMutex;
use tokio::sync::{watch, Mutex};

use crate::llm::agent::{run_chat_loop, SharedMemoryTurn};
use crate::llm::agent_events::LlmEventSink;
use crate::llm::client::LLMClient;
use crate::llm::events::{drain_and_emit, spawn_batch_loop, LlmEvent, LlmEventEmitter};
use crate::llm::locale::Locale;
use crate::llm::scrub::ScrubLevel;
use crate::llm::search_config::SearchProvidersConfig;
use crate::llm::tool_registry::ToolRegistry;
use crate::llm::types::{Message, Role};
use crate::llm::user_input_guard::apply_user_input_guard;

use super::dedup::MsgIdDedup;
use super::events_sink::{spawn_writer_with_grant_hook, ChannelEventSink, RemoteGrantCardHook};
use super::outbound::{next_generation, ChannelTransport, OutboundUpdate, TaggedUpdate};
use super::session_map::SessionMap;
use super::{session_key, ChannelKind, InboundMessage};

/// Delta 出站节流间隔(生产值 1s,与 events_sink 测试的 10ms 相比
/// 取真实值)。测试断言只看 Finish / Error 直发路径,不受节流影响。
const DELTA_THROTTLE: Duration = Duration::from_secs(1);

/// 撤销/关停同步门控的 RAII 提交守卫：存活期间持有 `shutdown_gate` 互斥锁，
/// 确保在其作用域内的内存态提交与 SPA 撤销/关停严格互斥（作用域内严禁 `.await`）。
pub struct RevocationCommitGuard<'a> {
    _guard: Option<parking_lot::MutexGuard<'a, watch::Sender<bool>>>,
}

impl<'a> RevocationCommitGuard<'a> {
    pub(crate) fn from_guard(guard: parking_lot::MutexGuard<'a, watch::Sender<bool>>) -> Self {
        Self {
            _guard: Some(guard),
        }
    }

    pub(crate) fn unlocked() -> Self {
        Self { _guard: None }
    }
}

/// 入站管线同步撤销/关停门控：把 `watch::Receiver<bool>`、与关停方共享的
/// `parking_lot::Mutex<watch::Sender<bool>>` 同步屏障、以及可选实时活性谓词封装成
/// 可克隆句柄，在入站管线各状态提交点原子复验，消除撤销竞态下的 TOCTOU 窗口。
#[derive(Clone)]
pub struct InboundRevocationGate {
    revoked: watch::Receiver<bool>,
    shutdown_gate: Option<Arc<FastMutex<watch::Sender<bool>>>>,
    is_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl InboundRevocationGate {
    pub fn new(
        revoked: watch::Receiver<bool>,
        shutdown_gate: Option<Arc<FastMutex<watch::Sender<bool>>>>,
        is_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        Self {
            revoked,
            shutdown_gate,
            is_live,
        }
    }

    pub fn is_revoked(&self) -> bool {
        *self.revoked.borrow() || self.is_live.as_ref().is_some_and(|g| !g())
    }

    /// 获取同步撤销/关停互斥守卫：仅在未撤销且实时活性谓词为真时返回 `Some(guard)`，
    /// 调用方须在同步临界区内完成状态提交并尽快释放（严禁跨 `.await` 持有）。
    pub fn lock_if_live(&self) -> Option<RevocationCommitGuard<'_>> {
        if let Some(ref gate) = self.shutdown_gate {
            let guard = gate.lock();
            if *self.revoked.borrow() || self.is_live.as_ref().is_some_and(|g| !g()) {
                return None;
            }
            Some(RevocationCommitGuard::from_guard(guard))
        } else {
            if self.is_revoked() {
                return None;
            }
            Some(RevocationCommitGuard::unlocked())
        }
    }

    pub fn commit_if_live<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.lock_if_live()?;
        Some(f())
    }

    pub fn subscribe_revoked(&self) -> watch::Receiver<bool> {
        self.revoked.clone()
    }
}

/// 一轮 IM turn 的 LLM 配置快照。由调用方(src-tauri Task 7 /
/// 测试)在入站时构建 —— 与桌面 llm_chat 的 ChatOptions 同思路:
/// turn 进行中改配置不影响在途回合。
#[derive(Clone)]
pub struct TurnConfig {
    pub turn_lifecycle: Arc<crate::llm::turn_lifecycle::TurnLifecycleRegistry>,
    pub model: String,
    pub reasoning_model: Option<String>,
    pub thinking_enabled: bool,
    pub api_key: String,
    pub base_url: String,
    pub locale: Locale,
    /// IM 入口的脱敏级别。约定:IM 是远程入口,默认传
    /// `ScrubLevel::Strict`(最激进档,Task 7 组装 TurnConfig 时落实);
    /// 测试可按需放宽。
    pub scrub_level: ScrubLevel,
    pub trusted_root: String,
    /// Some(configured) 且 tavily key 就绪时才注册 tavily 工具
    /// (照 llm_commands.rs 的「按需注册」写法)。
    ///
    /// 命名说明:Task 4 简报写的是 `search_config::SearchConfig`,
    /// 实际类型是 `SearchProvidersConfig`(search_config.rs 里没有
    /// SearchConfig 这个名字)—— 采用真实类型。
    pub search_cfg: Option<SearchProvidersConfig>,
    /// coding 模式总闸共享标志(channel_start 时以 args 值初始化):
    /// true = IM turn 注册 terminal_write(仍受逐 tab grant 约束)。
    /// 运行中由 src-tauri `channel_set_coding_mode` 扳动 —— 每 IM turn
    /// 建表时读当前值,下一 turn 生效(快照语义与桌面 llm_chat 一致;
    /// 共享模式先例:shared_tasks)。默认 false,fail closed。
    pub coding_mode: Arc<std::sync::atomic::AtomicBool>,
    /// 与桌面共享的 PTY history(reader 侧,terminal_read 用)。
    pub terminal_history: crate::pty::TerminalHistoryStore,
    /// 与桌面共享的 per-tab 写入通道(terminal_write / grant pending 用)。
    pub terminal_writers: crate::pty::TerminalWriterStore,
    /// 与桌面共享的 per-tab 授权表。
    pub control_grants: crate::llm::control_grants::ControlGrantStore,
    /// 与桌面共享的 (conversation, agent) 配置编辑授权表。
    pub config_edit_grants: crate::llm::config_edit_grants::ConfigEditGrantStore,
    /// 任务清单共享快照(桌面 llm_chat / channel_sync_tasks 写入)。
    pub shared_tasks: Arc<std::sync::RwLock<Vec<crate::llm::tools::task_list::TaskItem>>>,
    /// tab 展示名共享表(2026-10-01,授权卡片可辨识标签):前端经
    /// `channel_set_tab_titles` 推送的组合标签(pane_id → 实例 ID +
    /// 项目/cwd 尾段),ChannelEventSink 组装授权卡片 detail 时读;
    /// 与 ChannelState.tab_titles 是同一份 Arc(notify / host 注入文本
    /// 与授权卡片看到同一张表)。
    pub tab_titles: super::events_sink::SharedTabTitles,
    /// 与桌面 chat 同源的 env 快照(macOS / Linux:boot 时
    /// `zsh -l -c 'printenv -0'` 捕获;Windows:进程 env,无 shell
    /// 捕获 —— 均逐值 Strict scrub;channel_tauri.rs 装配时从 LLMState
    /// clone,与 llm_commands.rs 每 turn 注入 RunShellTool 的是同一份
    /// Arc)。IM turn 的 run_shell 子进程据此看到 brew/nvm/用户 PATH —
    /// 2026-09-07 修复前 IM 侧硬编码空 map,.app 从 launchd 启动
    /// (发布形态)时父进程 env 即最小 PATH,与「IM 效果等同在 kaya
    /// chat 里发消息」的契约冲突。
    /// **不要**换成 `pty::env::inherited_env()` 的 raw 版:那是未 scrub
    /// 的快照,会把 secret 注入 IM 子进程(round-70 第一层防御)。
    /// 契约内刻意承认(review P1):这让 IM 子进程从「仅继承 kaya 父
    /// 进程 env」变为「全量 login-shell env(Strict scrub)」—— 暴露
    /// 面与桌面 chat 完全同级,是「IM == 桌面 chat」契约内的刻意扩大;
    /// Tier-1 env-var-secret 模式只命中 NAME=value 形状,bare value
    /// 形态的 secret 与桌面一样不被剥除。
    pub env_snapshot: Arc<std::collections::HashMap<String, String>>,
    /// 在途回合来源登记表(2026-09-06,host 回合「不抢」IM 回合):
    /// Some 时,handle_inbound 在 abort 注册(signal-prev)同点把
    /// conv → TurnOrigin 写入(IM 消息 Im;peer 消息 Peer,2026-10-19);
    /// 桌面 llm_chat 的 host 自动回合据此判断在途回合来源,IM 在途则
    /// 早退不抢。None = 不登记(测试 / 无桌面联动的调用方)。
    pub turn_origins: Option<super::TurnOriginMap>,
    /// v2.4.0(2026-09-23):agent 态势注册表与注入指纹(与桌面共享;
    /// None = 无 PTY 环境,agent_state 工具不注册)。
    pub agent_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
    pub situation_fingerprints: Option<crate::llm::agent_situation::SituationFingerprintStore>,
    /// v2.4.0(2026-09-23,Task 7):terminal_write 重复写入兜底表(与桌面
    /// 共享同一实例;None = 关闭软警告)。
    pub write_dedup: Option<crate::llm::tools::terminal_write::WriteDedupStore>,
    /// v2.4.0(2026-09-23,Task 8):跨 Agent ToDoList 共享快照
    /// (channel_sync_todos 写入;态势块「待办 N 条」数据源)。
    pub shared_todos:
        std::sync::Arc<std::sync::RwLock<Vec<crate::llm::tools::task_queue::QueueItem>>>,
    /// 单脑跨机远程能力桥(Contract B):IM 渠道透传给 4 大统一工具与态势块;
    /// SPA (`ChannelKind::Remote`) 保持 `None` 单跳。
    pub remote_bridge: Option<Arc<dyn crate::remote::peer_agent_access::RemoteAgentBridge>>,
    pub coordination: Option<crate::coordination::engine::CoordinationEngine>,
    /// SPA 远程入站管线同步撤销/关停门控；IM 渠道保持 `None`。
    pub inbound_gate: Option<InboundRevocationGate>,
    /// 跨机授权卡片发送生命周期钩子（飞书渠道用于追踪卡片 `message_id`）；其余渠道保持 `None`。
    pub remote_grant_hook: Option<Arc<dyn RemoteGrantCardHook>>,
    /// 原子会话绑定校验：设置后 `handle_inbound` 在 `sessions` 锁内要求当前映射精确等于该
    /// `conversation_id`，否则立即返回 `Err("conversation_changed")`（绝不新建或误路由到新会话）。
    pub expected_conversation_id: Option<String>,
}

/// client 工厂:输入 TurnConfig 返回已构建的 LLMClient。src-tauri
/// 注入 yunhou/OpenAI-compatible provider(需要 AppHandle,kaya-core
/// 不碰);测试注入 ScriptedLlmClient。
pub type ClientFactory = Arc<dyn Fn(&TurnConfig) -> Arc<dyn LLMClient> + Send + Sync>;

/// append 落盘后的 user message 句柄(Task 9 镜像):run_im_turn 用它给
/// ui sink 补发 UserMessageCommitted —— id 是 append 时生成的 message
/// id,text 是 guard 后文本(与桌面 llm_commands.rs::llm_chat 发给
/// WebView 的同一事件字段同语义)。
struct CommittedUser {
    id: String,
    text: String,
    shared_memory: Option<SharedMemoryTurn>,
}

/// v2.4.0(2026-09-23,Task 8,设计 §4.2):IM/远程入口的态势注入。coding
/// 总闸开且注册表在场时,把态势块拼到 guard 后文本前(指纹去重与桌面
/// 同 store 语义)。2026-09-24 分层上下文 v2(spec §3.4)签名收敛:
/// queue 快照直传,计数与当前任务由 inject_situation 内部自算。
///
/// 锁纪律:`shared_todos.read()` 读锁仅在 inject_situation 调用期间
/// 持有(调用不触碰 shared_todos,无嵌套);inject_situation 内部自带
/// 「先 snapshot 再放注册表锁再取指纹锁」语义,两侧不叠加持锁。
fn situation_text_for(
    cfg: &TurnConfig,
    conv_id: &str,
    text: &str,
    channel_kind: ChannelKind,
) -> String {
    if !cfg.coding_mode.load(std::sync::atomic::Ordering::SeqCst) {
        return text.to_string();
    }
    let (Some(reg), Some(fp)) = (&cfg.agent_registry, &cfg.situation_fingerprints) else {
        return text.to_string();
    };
    let remote = if channel_kind == ChannelKind::Remote {
        None
    } else {
        cfg.remote_bridge.as_deref()
    };
    crate::llm::agent_situation::inject_situation_with_coordination_and_remote_with_scrub(
        reg,
        fp,
        conv_id,
        &cfg.shared_todos.read().unwrap(),
        text,
        cfg.locale,
        cfg.coordination.as_ref(),
        remote,
        cfg.scrub_level,
        cfg.scrub_level == ScrubLevel::Strict,
        false,
    )
}

/// 处理一条入站 IM 消息。dedup 拒重后同步返回 Ok;真正的 agent
/// turn 在后台 task 里跑,结果经 transport 以出站更新推送。
///
/// `sessions` / `dedup` / `abort_flags` 均为调用方持有的共享句柄
/// (与 sessions/dedup 同级):跨消息复用同一份状态。abort_flags
/// 是「conv_id → 该 conv 当前在途 turn 的 abort sender」表 —— 同
/// chat 新消息会 signal 掉旧 turn(fix round-1 F1:此前每次新建
/// 局部空表,signal-prev 永不可达,两个 turn 会并发写同一
/// conversation);Task 7 的 channel_stop 也可遍历它 abort 全部在途
/// turn。IM turn 不接桌面 abort UI,但表本身必须共享。
///
/// `mirror_ui`(Task 9,2026-08-22 飞书 → 桌面反向):Some = 本消息
/// 属于镜像 chat,turn 事件除 channel 外同时扇出到 WebView;None =
/// 普通 IM turn,行为与此前一致。kaya-core 保持 Tauri-free,这里只
/// 见到 `Arc<dyn LlmEventSink>` 抽象。
///
/// **返回值约定(2026-08-31 review R1 W2)**:当前函数体没有任何会
/// 产生 Err 的步骤(conversations.create / append_message 不返回
/// Result,会话落盘 I/O 失败由 store 内部兜底;dedup / guard /
/// abort 注册都是内存操作),即事实上 **infallible**。
/// `Result<(), String>` 是**防御性预留**:未来接入会失败的步骤
/// (如 sessions 落盘 IO 上抛)时,调用方(channel_tauri.rs
/// `dispatch_inbound` 的 `if let Err(e)` 接线:app_log 留痕 + 向用户
/// 补发重发提示)即自然生效,无需再改两侧签名。turn 阶段的失败不
/// 走这里 —— `run_im_turn` 的 catch_unwind → ChatFinished(error)
/// 已覆盖(见该函数头注释)。
#[allow(clippy::too_many_arguments)]
pub async fn handle_inbound(
    msg: InboundMessage,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: crate::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    cfg: TurnConfig,
    clients: ClientFactory,
    transport: Arc<dyn ChannelTransport>,
    mirror_ui: Option<Arc<dyn LlmEventSink>>,
) -> Result<(), String> {
    // 0. 撤销/关停早退（SPA 远端入站）：已撤销时在 dedup / guard 之前即刻拒收，零状态污染。
    if cfg.inbound_gate.as_ref().is_some_and(|g| g.is_revoked()) {
        return Err("remote_shutdown".into());
    }

    // 1. dedup 拒重:断线重连后平台可能重投同一 msg_id,重复处理
    //    会触发重复 agent turn(dedup.rs 模块注释)。重复直接 Ok ——
    //    对调用方而言「这条消息已被接受过」。
    //    msg_id 为空(平台未下发 id,parse 层兜底空串)时**跳过
    //    dedup**:空串入缓存会把之后所有无 id 消息误判成同一条重复
    //    投递,整渠道静默丢消息(一条毒化全丢)。
    //    本地合成 msg_id(grant-resume-* / interaction-host-*,
    //    2026-09-05 review)在 dedup 内部直接放行不登记 —— 它们天然
    //    唯一,占窗口名额只会挤掉真实平台 msg_id 的判重记忆。
    if !msg.msg_id.is_empty() {
        let inserted = {
            let mut d = dedup.lock().await;
            if let Some(ref gate) = cfg.inbound_gate {
                let Some(inserted) = gate.commit_if_live(|| d.insert_new(&msg.msg_id)) else {
                    return Err("remote_shutdown".into());
                };
                inserted
            } else {
                d.insert_new(&msg.msg_id)
            }
        };
        if !inserted {
            // 拒重路径留一行 stderr(不含消息正文):「渠道正常但消息没
            // 反应」类排查需要能区分「没收到」与「被判重丢弃」。
            eprintln!(
                "[channel] inbound duplicate dropped: kind={} chat_id={} msg_id={}",
                msg.kind.as_str(),
                msg.chat_id,
                msg.msg_id
            );
            // 2026-08-31 review W2-4:再落 app_log(节流,同 key 60s 只记
            // 第一行)—— Windows GUI 构建 stderr 无人接收,重连重投风暴
            // 期间「消息被吞」在该平台零观测。只记标识符,不记正文。
            super::log_channel_warn(
                "inbound_duplicate_dropped",
                "inbound_duplicate_dropped",
                serde_json::json!({
                    "kind": msg.kind.as_str(),
                    "chat_id": msg.chat_id,
                    "msg_id": msg.msg_id,
                }),
            )
            .await;
            return Ok(());
        }
    }

    // 1.5 空文本拦截(2026-09-05 review):@机器人 剥完占位符只剩空白
    //    (或整条就是空白)时,此前空消息照样进 LLM,模型只能回「?」。
    //    现在回复一条引导文本并**不起 LLM 回合**;per-chat 冷却
    //    (notice::notice_cooldown_ok,5 分钟)防连刷。拦截在会话映射
    //    之前:空消息不建会话、不写历史。
    if msg.text.trim().is_empty() {
        if cfg.inbound_gate.as_ref().is_some_and(|g| g.is_revoked()) {
            return Err("remote_shutdown".into());
        }
        let scope = format!("{}:{}:empty", msg.kind.as_str(), msg.chat_id);
        if super::notice::notice_cooldown_ok(&scope) {
            let hint = super::notice::empty_text_hint(cfg.locale);
            if let Err(e) = transport.push_text(&msg.chat_id, hint).await {
                super::log_channel_warn(
                    "inbound_empty_hint_failed",
                    "inbound_empty_hint_failed",
                    serde_json::json!({
                        "kind": msg.kind.as_str(),
                        "chat_id": msg.chat_id,
                        "error": e,
                    }),
                )
                .await;
            }
        }
        return Ok(());
    }

    // 2. guard(scrub-first → truncate,32 KiB UTF-8 硬上限):
    //    与桌面 llm_chat / CLI run_one_turn 同一道关卡。截断时把
    //    truncation_notice 作为用户可见提示经出站通道发给用户
    //    (在 spawned turn 开头 Start 之后发,保证顺序)。
    let guarded = apply_user_input_guard(&msg.text, cfg.scrub_level);

    // 3. 会话映射:同一条 IM 群聊/单聊路由到同一个 kaya 会话。
    //    无映射才 create(create-on-append 由 store 保证幂等);
    //    带 expected_conversation_id 时在 sessions 锁内原子校验绑定未被切换;
    //    带 inbound_gate 时通过 create_with_guard 与 lock_if_live 持续持锁提交，
    //    撤销瞬间既不留孤儿会话也不写映射。
    let key = session_key(msg.kind, &msg.chat_id);
    let (conv_id, created_new) = {
        let mut sessions = sessions.lock().await;
        if cfg.inbound_gate.as_ref().is_some_and(|g| g.is_revoked()) {
            return Err("remote_shutdown".into());
        }
        if let Some(ref expected) = cfg.expected_conversation_id {
            if sessions.get(&key).as_deref() != Some(expected.as_str()) {
                return Err("conversation_changed".into());
            }
            (expected.clone(), false)
        } else {
            match sessions.get(&key) {
                Some(id) => (id, false),
                None => match &cfg.inbound_gate {
                    Some(gate) => {
                        let Some(id) = conversations
                            .create_with_guard(|id| {
                                let guard = gate.lock_if_live()?;
                                sessions.put(&key, id.to_owned());
                                Some(guard)
                            })
                            .await
                        else {
                            return Err("remote_shutdown".into());
                        };
                        (id, true)
                    }
                    None => {
                        let id = conversations.create().await;
                        sessions.put(&key, id.clone());
                        (id, true)
                    }
                },
            }
        }
    };
    // 2026-09-05 review:建映射后立即触发 flush(异步,不阻塞回合)
    // —— 此前只等 channel_tauri 的 30s 周期 flush,崩溃窗口丢映射
    // → IM 失忆(下条消息另起新会话,上下文全丢)。周期 flush 仍是
    // 兜底;这里把窗口压到最小。
    if created_new {
        let sessions = sessions.clone();
        let gate = cfg.inbound_gate.clone();
        tokio::spawn(async move {
            if gate.as_ref().is_some_and(|g| g.is_revoked()) {
                return;
            }
            if let Err(e) = sessions.lock().await.flush().await {
                super::log_channel_warn(
                    "sessions_flush_failed",
                    "sessions_flush_failed",
                    serde_json::json!({ "error": e }),
                )
                .await;
            }
        });
    }

    // host 静默协议(2026-09-29,P0):进程内合成消息(interaction-host-* /
    // grant-resume-*,见 dedup.rs SYNTHETIC_PREFIXES)= host 自动回合。
    // 文本前缀不可靠(coding 总闸开时用户消息也会被 situation_text_for
    // 前拼 [host] 态势块)，只用结构化 msg_id 判定。
    let host_turn = super::dedup::is_synthetic_msg_id(&msg.msg_id);

    if cfg.inbound_gate.as_ref().is_some_and(|g| g.is_revoked()) {
        return Err("remote_shutdown".into());
    }
    let generation = next_generation();
    let turn_id = format!("channel-turn-{generation}");
    let turn_origin = "im";
    let lifecycle_lease = cfg.turn_lifecycle.register(
        conv_id.clone(),
        Some(turn_id),
        turn_origin.into(),
        None,
        None,
        None,
    );
    let client = clients(&cfg);
    let identity = lifecycle_lease.identity();
    // 未提供可信路由的调用方只保留本轮模型上下文。
    let route = client
        .model_history_key()
        .unwrap_or(&identity.runtime_turn_id);
    let model_session = session_key(msg.kind, &msg.chat_id);
    let conversations = conversations.for_model_history(&["native-inbound", &model_session, route]);
    // 4. append user message(落盘的是 guard 后文本 —— round-14
    //    defense-in-depth:原始密钥绝不进会话 JSON / LLM 上下文)。
    //    v2.4.0(Task 8):guard 后、append 前过态势注入(coding 总闸开
    //    + 注册表在场时前拼 [host] 态势块,指纹去重)。
    let model_user_text = situation_text_for(&cfg, &conv_id, &guarded.text, msg.kind);
    lifecycle_lease.set_user_projection(guarded.text.clone(), None, host_turn);
    let user_message = Message {
        turn_identity: (!host_turn && model_user_text == guarded.text)
            .then(|| lifecycle_lease.identity()),
        images: vec![],
        id: crate::llm::types::new_user_message_id(host_turn),
        role: Role::User,
        content: model_user_text,
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: chrono::Utc::now().timestamp_millis(),
    };
    // Task 9 镜像:透传 append 生成的 message id 与 guard 后文本,
    // run_im_turn 据此给 ui sink 补发 UserMessageCommitted。
    let committed = CommittedUser {
        id: user_message.id.clone(),
        text: user_message.content.clone(),
        // 三方 IM 已经由 dispatch_inbound 做发送人准入。排除宿主续跑和远程入口，
        // 只贡献经过输入守卫、尚未拼接 Agent 态势与绑定信息的正文。
        shared_memory: (!host_turn
            && matches!(
                msg.kind,
                ChannelKind::Feishu | ChannelKind::Wecom | ChannelKind::Slack
            )
            && !msg.sender.trim().is_empty()
            && msg.sender != "kaya-host")
            .then(|| {
                SharedMemoryTurn::im(
                    user_message.id.clone(),
                    guarded.text,
                    cfg.inbound_gate.clone(),
                )
            }),
    };
    if let Some(ref gate) = cfg.inbound_gate {
        if !conversations
            .append_message_with_scope_and_guard(
                &conv_id,
                user_message,
                Some(crate::memory::types::MemoryScope::Unbound),
                || gate.lock_if_live(),
            )
            .await
        {
            return Err("remote_shutdown".into());
        }
    } else {
        conversations
            .append_message_with_scope_and_guard(
                &conv_id,
                user_message,
                Some(crate::memory::types::MemoryScope::Unbound),
                || Some(()),
            )
            .await;
    }

    // 5. abort 注册(**同步路径,spawn 之前**):同 conv 有旧 sender
    //    先 signal(取消在途旧 turn)再覆盖 —— 注册顺序必须与消息
    //    到达顺序一致。若放进 spawned turn task 内部,多线程 runtime
    //    不保证 spawn 执行序,同 chat 两条消息先后到达时可能出现
    //    「旧 turn 后注册,把新 turn signal 掉」(review:abort 注册
    //    竞态)。signal-prev / channel_stop 遍历语义不变。
    // #12: 保留初始 `abort_rx` 并直接移入 `run_im_turn`，避免 spawn 落地前 receiver=0 丢中止信号；
    //      且统一使用 `send_replace(true)` 确保即使无活跃订阅者也落盘 `true`。
    let (abort_tx, abort_rx) = watch::channel(false);
    let my_sender = Arc::new(abort_tx);
    {
        let mut flags = abort_flags.lock().await;
        if let Some(ref gate) = cfg.inbound_gate {
            let Some(()) = gate.commit_if_live(|| {
                if let Some(prev) = flags.get(&conv_id) {
                    let _ = prev.send_replace(true);
                }
                flags.insert(conv_id.clone(), my_sender.clone());
                lifecycle_lease.activate();
            }) else {
                return Err("remote_shutdown".into());
            };
        } else {
            if let Some(prev) = flags.get(&conv_id) {
                let _ = prev.send_replace(true);
            }
            flags.insert(conv_id.clone(), my_sender.clone());
            lifecycle_lease.activate();
        }
    }
    // 5.5 在途来源登记(2026-09-06,host 回合「不抢」IM 回合):与
    //    abort 注册同点(锁序:先 abort_flags 后 turn_origins,全局
    //    一致防死锁);桌面 llm_chat 的 host 回合据此判在途来源。
    //    覆写语义 —— 残留条目无害,见 TurnOrigin 注释。
    if let Some(origins) = &cfg.turn_origins {
        let mut map = origins.lock().await;
        if let Some(ref gate) = cfg.inbound_gate {
            if gate
                .commit_if_live(|| {
                    map.insert(conv_id.clone(), super::TurnOrigin::Im);
                })
                .is_none()
            {
                drop(map);
                release_abort_slot(&abort_flags, &conv_id, &my_sender).await;
                return Err("remote_shutdown".into());
            }
        } else {
            map.insert(conv_id.clone(), super::TurnOrigin::Im);
        }
    }
    if cfg.inbound_gate.as_ref().is_some_and(|g| g.is_revoked()) {
        release_abort_slot(&abort_flags, &conv_id, &my_sender).await;
        return Err("remote_shutdown".into());
    }

    // 6. fire-and-forget turn(spawn 先例:llm_commands.rs::llm_chat)。
    //    abort_flags 是共享表(handle_inbound 参数),clone 进 turn。
    let notice = guarded.truncation_notice;
    let chat_id = msg.chat_id.clone();
    let must_reply = host_turn;
    let lazy_start = host_turn;
    tokio::spawn(async move {
        run_im_turn(
            generation,
            lifecycle_lease,
            msg.kind,
            chat_id,
            conv_id,
            notice,
            committed,
            conversations,
            abort_flags,
            my_sender,
            abort_rx,
            cfg,
            client,
            transport,
            mirror_ui,
            host_turn,
            lazy_start,
            must_reply,
        )
        .await;
    });
    Ok(())
}

/// 非飞书 IM 渠道（如 Slack / 企微）没有跨机授权卡续跑闭环；
/// 纵深防御：在 channel sink 出口过滤携带跨机字段的 `TuiControlGrantRequested`，
/// 避免发出无法完成确认/续跑的死授权卡片，同时放行本机终端授权卡。
struct NonFeishuRemoteGrantFilterSink {
    inner: Arc<dyn LlmEventSink>,
}

impl LlmEventSink for NonFeishuRemoteGrantFilterSink {
    fn emit(&self, event: LlmEvent) {
        if matches!(
            &event,
            LlmEvent::TuiControlGrantRequested {
                grant_id,
                device_id,
                device_name,
                generation,
                preview,
                ..
            } if grant_id.is_some()
                || device_id.is_some()
                || device_name.is_some()
                || generation.is_some()
                || preview.is_some()
        ) {
            return;
        }
        self.inner.emit(event);
    }
}

type AbortFlagsMap = HashMap<String, Arc<watch::Sender<bool>>>;

/// 早退路径释放当前 turn 在 `abort_flags` 中持有的槽位（仅当仍指向本 turn 的 sender）。
async fn release_abort_slot(
    abort_flags: &Arc<Mutex<AbortFlagsMap>>,
    conv_id: &str,
    my_sender: &Arc<watch::Sender<bool>>,
) {
    let mut flags = abort_flags.lock().await;
    if flags
        .get(conv_id)
        .is_some_and(|cur| Arc::ptr_eq(cur, my_sender))
    {
        flags.remove(conv_id);
    }
}

/// 后台执行一轮 IM agent turn:建 sink + writer → Start(+截断提示)
/// → per-turn registry → 取历史 → run_chat_loop。
/// turn 结束(Finish / Error 已由 sink 转 writer 发出)后本 task 退出。
///
/// abort 注册(signal-prev + 插入共享表)已在 `handle_inbound` 的
/// 同步路径完成,`my_sender` 经参数传入 —— 注册顺序必须与消息到达
/// 顺序一致,不能交给 spawned task 的调度顺序。
#[allow(clippy::too_many_arguments)]
async fn run_im_turn(
    generation: u64,
    lifecycle_lease: crate::llm::turn_lifecycle::TurnLease,
    channel_kind: ChannelKind,
    chat_id: String,
    conv_id: String,
    truncation_notice: Option<String>,
    committed: CommittedUser,
    conversations: crate::llm::conversation::ConversationStore,
    abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    my_sender: Arc<watch::Sender<bool>>,
    abort_rx: watch::Receiver<bool>,
    cfg: TurnConfig,
    client: Arc<dyn LLMClient>,
    transport: Arc<dyn ChannelTransport>,
    mirror_ui: Option<Arc<dyn LlmEventSink>>,
    // host 静默协议(2026-09-29,P0):合成 host 回合 = true(由
    // handle_inbound 按 msg_id 合成前缀判定),run_chat_loop 据此允许
    // [silent] 静默抑制;真实 IM 用户消息 = false。
    host_turn: bool,
    // host 回合的出站惰性 Start 包装开关:IM host 回合 = true(静默回合零出站)。
    lazy_start: bool,
    // must_reply(2026-09-29 复审 #3):合成 host 回合 = true(期待
    // 用户可见内容,确认静默后纠偏重试一次);真实用户消息 = false。
    must_reply: bool,
) {
    // 0. 入口撤销复验：spawn 后若门控已撤销，立即释放 abort 槽位并退出，
    //    绝不发 UserMessageCommitted / Start、不建 client、不进 run_chat_loop。
    if cfg.inbound_gate.as_ref().is_some_and(|g| g.is_revoked()) {
        release_abort_slot(&abort_flags, &conv_id, &my_sender).await;
        return;
    }

    // 1. 出站桥:sink(同步入口)+ writer task(所有异步工作)。
    //    writer 收到 Finish / Error 即退出;FORCED_FINISH_AFTER 兜底。
    //    本轮 turn 的代次(final review F1):Start 直发与 writer 的
    //    每条投递共用同一代次,transport 据此丢弃 signal-prev 重叠期
    //    旧 turn 的残余更新。
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let raw_channel_sink: Arc<dyn LlmEventSink> =
        ChannelEventSink::with_tab_titles(tx, cfg.tab_titles.clone());
    let channel_sink: Arc<dyn LlmEventSink> = if channel_kind == ChannelKind::Feishu {
        raw_channel_sink
    } else {
        Arc::new(NonFeishuRemoteGrantFilterSink {
            inner: raw_channel_sink,
        })
    };
    // 镜像 turn(Task 9):channel + WebView 双下游扇出(FanoutSink,
    // T5);非镜像退化为单 channel sink,行为与改动前一致。
    let sink: Arc<dyn LlmEventSink> = match &mirror_ui {
        Some(ui) => Arc::new(crate::llm::fanout_sink::FanoutSink::new(vec![
            channel_sink.clone(),
            ui.clone(),
        ])),
        None => channel_sink,
    };
    let sink = lifecycle_lease.sink(sink);
    let turn_id = format!("channel-turn-{generation}");
    let turn_origin = "im";
    let sink: Arc<dyn LlmEventSink> = Arc::new(crate::llm::events::IdentifiedLlmEventSink::new(
        sink,
        Some(turn_id.clone()),
        Some(turn_origin),
        None,
    ));
    // 镜像 turn:飞书用户的输入也要出现在桌面聊天面板 —— 手动发
    // UserMessageCommitted 给 ui 侧(不发 channel 侧,避免把自己刚打
    // 的话以 UserEcho 弹回飞书)。桌面 llm_chat 路径由命令层发同一
    // 事件(llm_commands.rs::llm_chat 步骤 2),语义对齐。
    if let Some(ui) = &mirror_ui {
        let ui_sink: Arc<dyn LlmEventSink> =
            Arc::new(crate::llm::events::IdentifiedLlmEventSink::new(
                lifecycle_lease.sink(ui.clone()),
                Some(turn_id),
                Some(turn_origin),
                None,
            ));
        ui_sink.emit(LlmEvent::UserMessageCommitted {
            conversation_id: conv_id.clone(),
            message_id: committed.id.clone(),
            content: committed.text.clone(),
            // IM 合成/用户消息无摘要概念,恒 None(回显也只发 ui 侧)。
            display_content: None,
            // R3 修复:与其它 LlmEvent 一致用毫秒(此前秒级导致镜像消息
            // 时间戳与桌面事件差 1000 倍)。
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: chrono::Utc::now().timestamp_millis(),
        });
    }
    // 2026-09-29 复审 #1(静默协议 P0,spec §4.1):host 合成回合的出站
    // 走惰性 Start 包装 —— Start 占位卡推迟到首个需要卡片上下文的更新
    // 到达时补发;整轮静默(零 text_delta)时零出站消息(此前每轮静默
    // host 回合都在 IM 侧留一张「(本次回复为空)」卡,刷屏只是换了
    // 文案)。真实用户消息回合维持 upfront Start 不变(其 Start 失败
    // 的 push_text 兜底逻辑不动)。
    // 2026-10-19 peer 例外:peer 回合不套此包装(lazy_start=false,
    // 判定在 handle_inbound)—— PeerTransport 的 A 端在等定向终局帧
    // 收敛,「空收尾 = 静默回合丢弃」会让 A 端悬挂;spec §4.9 要求空
    // Finish / 空 Interrupted 照常成帧(failed/peer_host_empty_reply /
    // interrupted)。
    let outbound_transport: Arc<dyn ChannelTransport> = if lazy_start {
        Arc::new(super::outbound::LazyStartTransport::new(
            transport.clone(),
            generation,
        ))
    } else {
        transport.clone()
    };
    let writer = spawn_writer_with_grant_hook(
        outbound_transport.clone(),
        chat_id.clone(),
        generation,
        rx,
        DELTA_THROTTLE,
        cfg.remote_grant_hook.clone(),
    );

    // 2. per-turn emitter + batch loop(chat_driver.rs 步骤 4 同款)。
    //    v2.1.10 review R2(M-cap-1 同洞):创建提前到 catch_unwind 包裹块
    //    之外 —— run_chat_loop panic 时兜底还要用它们冲残留 delta、停
    //    batch ticker,再经 sink 补发 ChatFinished(error)。
    let emitter = LlmEventEmitter::new();
    let batch_handle = spawn_batch_loop(sink.clone(), emitter.clone(), conv_id.clone());

    // 3. abort sender 与初始 `abort_rx` 均由 `handle_inbound` 同步路径创建并传入，
    //    确保 spawn 调度前 `abort_rx` 始终存活，抢先到达的 abort 信号不会丢失。
    //    abort_flags 是 handle_inbound 传入的**共享表**(fix round-1
    //    F1:此前每次新建局部空表,signal-prev 永不可达);Task 7 的
    //    channel_stop 遍历同一张表 abort 全部在途 turn。

    // 3.5 撤销信号 → my_sender 实时传播：SPA 关停/撤销瞬间立即中止在途 run_chat_loop。
    let revocation_watcher = cfg.inbound_gate.as_ref().map(|gate| {
        let mut revoked_rx = gate.subscribe_revoked();
        let gate_check = gate.clone();
        let sender = my_sender.clone();
        tokio::spawn(async move {
            if gate_check.is_revoked() {
                let _ = sender.send_replace(true);
                return;
            }
            while revoked_rx.changed().await.is_ok() {
                if gate_check.is_revoked() {
                    let _ = sender.send_replace(true);
                    break;
                }
            }
        })
    });

    // 4. abort → batch loop 传播(chat_driver.rs:301-310 同款)。
    let bh = batch_handle.clone();
    let mut ar = abort_rx.clone();
    tokio::spawn(async move {
        // Fast path(2026-08-23 review):abort 注册上移到 handle_inbound
        // 同步路径后,「signal 先于本 watcher 启动」成为常态路径
        // (同 conv 旧 turn 被 signal-prev,或 stop_inner 在 spawn 前
        // 抢先 abort);`changed()` 只通知订阅之后的新值,先 borrow
        // 检查一次,与 agent.rs `wait_for_abort` 同款 fast-path。
        if *ar.borrow() {
            let _ = bh.send_replace(true);
            return;
        }
        while ar.changed().await.is_ok() {
            if *ar.borrow() {
                let _ = bh.send_replace(true);
                break;
            }
        }
    });

    // v2.1.10 review R2(M-cap-1 同洞,与 src-tauri/llm_commands.rs 的
    // catch_unwind 接线对齐):run_chat_loop 在 IM 侧 panic 时,裸 task 变
    // JoinError 无人感知 → ChatFinished 永不发出 → writer 要等
    // FORCED_FINISH_AFTER(10min)才强制收尾,IM 用户最长 10 分钟零响应
    // 且无日志。catch_unwind 兜底:panic 时经 sink 补发 ChatFinished
    // (finish_reason="error"),ChannelEventSink 转成 OutboundUpdate::Error,
    // writer 立即 Error 收尾;同时落一行 app_log(im_turn_panic)。
    // RAII 语义不变:run_chat_loop 内部的 AbortFlagGuard 等在 unwind
    // 展开时正常 Drop。
    let sink_for_panic = sink.clone();
    let emitter_for_panic = emitter.clone();
    let batch_handle_for_panic = batch_handle.clone();
    let conv_id_for_panic = conv_id.clone();
    // chat_id 随下面的 async move 移入 turn 块;writer 收尾检查的日志
    // 还要用,先克隆一份。
    let chat_id_for_drain = chat_id.clone();
    let gate_for_turn = cfg.inbound_gate.clone();
    let panic_result = std::panic::AssertUnwindSafe(async move {
        if gate_for_turn.as_ref().is_some_and(|g| g.is_revoked()) {
            let _ = batch_handle.send_replace(true);
            release_abort_slot(&abort_flags, &conv_id, &my_sender).await;
            return;
        }
        // 5. Start 占位 + 截断提示(直发不经节流)。Start 由上层接线
        //    负责(outbound.rs 的语义约定,sink 不产生)—— 本函数就是接线。
        //    2026-09-05 review(任务 20):Start 直发失败此前是 `let _ =`
        //    吞掉 —— 占位卡没建成,后续 Delta/Finish 全被代次守卫拦下,
        //    整轮回复静默无回复,这是最大单点。现在:失败必须走
        //    push_text(不依赖 chats 代次登记的即发即弃路径)补发一条
        //    错误提示 + warn 级 app_log。
        //    2026-09-29 复审 #1:host 合成回合跳过 upfront Start —
        //    outbound_transport 已是 LazyStartTransport,首个需要卡片
        //    的更新到达时才补发 Start;静默回合零出站。Start 失败兜底
        //    只服务于真实用户消息回合。
        if !host_turn {
            if let Err(e) = outbound_transport
                .send_update(
                    &chat_id,
                    &TaggedUpdate::new(generation, OutboundUpdate::Start),
                )
                .await
            {
                super::log_channel_warn(
                    "im_start_failed",
                    "im_start_failed",
                    // as_str 借用不 move:下面补发 push_text 还要用 chat_id。
                    serde_json::json!({
                        "chat_id": chat_id.as_str(),
                        "error": e,
                    }),
                )
                .await;
                let fallback = if cfg.locale.is_zh() {
                    "⚠️ 回复通道初始化失败,本轮回复可能无法显示 —— 请打开 kaya 桌面端查看,或重新发送消息。"
                } else {
                    "⚠️ Failed to initialize the reply channel — check the kaya desktop app, or resend your message."
                };
                if let Err(e2) = outbound_transport.push_text(&chat_id, fallback).await {
                    super::log_channel_warn(
                        "im_start_fallback_failed",
                        "im_start_fallback_failed",
                        serde_json::json!({
                            "chat_id": chat_id.as_str(),
                            "error": e2,
                        }),
                    )
                    .await;
                }
            }
        }
        if let Some(notice) = truncation_notice {
            // 截断提示直发失败(2026-09-05 review):此前 `let _ =` 吞掉,
            // 现在至少落节流 app_log(不补发 —— 提示丢了不影响主回复)。
            // host 回合走 LazyStartTransport:ToolStatus 不触发惰性
            // Start(复审 #1);复审第二轮 #3 起它经包装层时是**暂存**
            // (至多一条,补发 Start 成功后随 flush 转发),若回合最终
            // 静默(零出站)则随包装丢弃 —— 合成 host 消息的截断提示
            // 是诊断信息,丢了可接受。
            if let Err(e) = outbound_transport
                .send_update(
                    &chat_id,
                    &TaggedUpdate::new(generation, OutboundUpdate::ToolStatus(notice)),
                )
                .await
            {
                super::log_channel_warn(
                    "im_truncation_notice_failed",
                    "im_truncation_notice_failed",
                    serde_json::json!({
                        "chat_id": chat_id.as_str(),
                        "error": e,
                    }),
                )
                .await;
            }
        }

        // 6. client 由工厂注入(yunhou JWT 需要 AppHandle,kaya-core 不碰)。
        if gate_for_turn.as_ref().is_some_and(|g| g.is_revoked()) {
            let _ = batch_handle.send_replace(true);
            release_abort_slot(&abort_flags, &conv_id, &my_sender).await;
            return;
        }

        // 7. 历史 + per-turn registry(与桌面全集对齐,共享 store 来自 cfg)。
        let messages = conversations.messages(&conv_id).await;
        let remote_origin = (channel_kind == ChannelKind::Feishu).then(|| {
            crate::remote::peer_agent_access::RemoteGrantOrigin::Feishu {
                conversation_id: conv_id.clone(),
                chat_id: chat_id.clone(),
            }
        });
        let allow_remote = channel_kind != ChannelKind::Remote;
        let tools_registry = build_im_tools_with_remote(
            &cfg,
            Arc::new(Mutex::new(cfg.scrub_level)),
            &conv_id,
            sink.clone(),
            allow_remote,
            remote_origin,
        );
        // 内置代理已解除工具数量客户端硬限制，IM 直接保留完整工具集。
        let tool_defs = tools_registry.definitions(cfg.locale);

        // 8. agent loop。ChatFinished 经 sink → writer → Finish/Error 出站;
        //    本 task 在 run_chat_loop 返回后自然退出。
        run_chat_loop(
            sink,
            client,
            conversations,
            tools_registry,
            conv_id,
            messages,
            tool_defs,
            cfg.model,
            cfg.reasoning_model,
            cfg.thinking_enabled,
            abort_rx,
            emitter,
            batch_handle,
            abort_flags,
            my_sender,
            // chat_session_id / debug_capture:IM 侧无调试面板,全关。
            String::new(),
            false,
            cfg.base_url,
            cfg.trusted_root,
            cfg.locale,
            None,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            // light_prompt:IM 渠道无快速决策层入口路由,恒 false。
            false,
            // host_turn:合成 host 回合 = true(handle_inbound 判定),
            // 允许 [silent] 静默抑制(2026-09-29,P0)。
            host_turn,
            // must_reply:合成 host 回合 = true(复审 #3,期待用户可见
            // 内容;确认静默后纠偏重试一次)。
            must_reply,
            // IM 的网关客户端以可信渠道身份记账；agent loop 不重复记录。
            None,
            committed.shared_memory,
        )
        .await;
    })
    .catch_unwind()
    .await;
    if let Some(watcher) = revocation_watcher {
        watcher.abort();
    }
    if panic_result.is_err() {
        // panic 横幅(含 payload)已由默认 hook 打到 stderr;兜底只落
        // 通用文案的 app_log + 补发 ChatFinished,payload 不外泄。
        im_turn_panic_fallback(
            sink_for_panic,
            emitter_for_panic,
            batch_handle_for_panic,
            conv_id_for_panic,
            crate::app_log::io::app_log_dir(),
        )
        .await;
    } else {
        // 非 panic 路径（含撤销早退）及时释放最后一份 sink clone，使 writer 立即排空退出。
        drop(sink_for_panic);
    }

    // turn 收尾时检查 writer(2026-09-05 review:此前 JoinHandle 直接
    // 丢弃,writer 提前死掉无人感知)。正常路径下此时 Finish /
    // Interrupted / Error 已由 sink 送达,writer 投递完即退出,await
    // 立即返回;超时只意味着 transport 投递挂起(REST 15s 超时 × 重试
    // ≈ 32s),超时不影响渠道 —— writer panic 的补发兜底在
    // spawn_writer 的 watchdog 层,与这里的等待无关。
    if tokio::time::timeout(WRITER_DRAIN_TIMEOUT, writer)
        .await
        .is_err()
    {
        super::log_channel_warn(
            "im_writer_drain_timeout",
            "im_writer_drain_timeout",
            serde_json::json!({
                "chat_id": chat_id_for_drain,
                "error": format!("turn 结束后 {}s 内 writer 未退出(投递挂起?)", WRITER_DRAIN_TIMEOUT.as_secs()),
            }),
        )
        .await;
    }
}

/// turn 收尾时等待 writer 排空的上限(2026-09-05 review):覆盖
/// feishu REST 15s 超时 × 2 次尝试 + 2s 重试间隔的最坏路径(≈32s),
/// 留余量到 45s。超时仅记日志,不影响渠道。
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(45);

/// v2.1.10 review R2(M-cap-1 同洞):IM turn 的 run_chat_loop panic 统一
/// 兜底,与桌面 `chat_loop_panic_fallback`(src-tauri/llm_commands.rs)
/// 同构,做三件事:
///
/// 1. 冲掉 emitter 里残留的 delta 并停掉 batch loop —— panic 跳过了
///    run_chat_loop 的正常收尾,不停的话 batch ticker 空转到进程退出。
/// 2. app_log 落一行 error(tag "channel",event im_turn_panic)—— 只记
///    conversation_id 与事件名,不带 panic payload(可能含路径 / 内部
///    状态;panic 横幅 tokio 默认 hook 已打到 stderr)。
/// 3. 经 sink 补发 ChatFinished(finish_reason="error" + 通用内部错误
///    文案)—— ChannelEventSink 转成 OutboundUpdate::Error,writer 立即
///    收尾推送给 IM 用户,不再等 FORCED_FINISH_AFTER(10min)。
///
/// `app_log_dir` 显式传参(生产 = `app_log_dir()`,测试 = tempdir),
/// 与 app_log 的 `append_line_in` 注入模式一致,避免测试写真实
/// `~/.kaya`。
async fn im_turn_panic_fallback(
    sink: Arc<dyn LlmEventSink>,
    emitter: LlmEventEmitter,
    batch_handle: Arc<watch::Sender<bool>>,
    conversation_id: String,
    app_log_dir: std::path::PathBuf,
) {
    // 顺序与桌面兜底一致:先同步 drain 残留 delta,再停 batch loop,
    // 最后发 ChatFinished(防 finish 之后还有迟到的 delta 打到已关闭的
    // 消息上 —— round-10 修过的同类顺序问题)。
    drain_and_emit(sink.as_ref(), &emitter, &conversation_id).await;
    let _ = batch_handle.send_replace(true);
    let _ = crate::app_log::io::append_line_in(
        &app_log_dir,
        "channel",
        "error",
        serde_json::json!({
            "event": "im_turn_panic",
            "conversation_id": conversation_id,
        }),
    )
    .await;
    sink.emit(LlmEvent::ChatFinished {
        conversation_id,
        finish_reason: "error".to_string(),
        // 通用文案,不含 panic payload 细节。
        error: Some("内部错误:本轮处理意外中断(已记录日志),请重试".to_string()),
        warnings: None,
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: chrono::Utc::now().timestamp_millis(),
    });
}

/// IM turn 的 RunShellTool 构造(从 build_im_tools 拆出,env_snapshot
/// wiring 可单测 —— 与 pty_tauri.rs::apply_inherited_env 的拆出先例一致)。
///
/// env_snapshot 与桌面 chat 同源:TurnConfig 注入的 boot 捕获 + Strict
/// scrubbed 快照。2026-09-07 修复前这里硬编码 `Arc::default()` 空 map:
/// run_subprocess 无 env_clear,子进程只继承 kaya 父进程 env —— .app
/// 从 launchd 启动(发布形态)时父进程 env 即最小 PATH
/// (/usr/bin:/bin:/usr/sbin:/sbin),brew/nvm/cargo 全部 command not
/// found,与桌面 chat 同一句话两种结果。修复后经 TurnConfig 共享桌面
/// 同一份 Arc(scrub 语义逐字节一致;raw 未 scrub 版见 TurnConfig 字段
/// 注释的警告)。
///
/// 与桌面仍存的显式差异(pre-existing,本轮 env 修复刻意不动,review
/// P2):不读 config.toml 的 `run_shell.cwd` 覆盖(桌面经 lib.rs 注入
/// LLMState.run_shell_cwd),timeout / cap 固定 DEFAULT_*(桌面走
/// clamp_run_shell_caps 读 config.toml)。将来对齐时应经 TurnConfig
/// 注入同源值,而不是在本处另读 config。
fn im_run_shell_tool(
    cfg: &TurnConfig,
    scrub_level: &Arc<Mutex<ScrubLevel>>,
) -> crate::llm::tools::run_shell::RunShellTool {
    use crate::llm::policy::PolicyContext;
    use crate::llm::tools::run_shell::{
        RunShellTool, DEFAULT_OUTPUT_CAP_BYTES, DEFAULT_TIMEOUT_SECS,
    };
    // home 走单点 get_home_dir(Windows 移植 Phase 1a);PolicyContext.home
    // 是 String,解析不到保持空串(与调整前的 unset-HOME 行为一致)。
    let home = crate::pty::env::get_home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cwd = crate::pty::resolve_yh_cwd(None);
    RunShellTool {
        shell: crate::pty::resolve_shell(),
        cwd: cwd.clone(),
        scrub_level: scrub_level.clone(),
        policy_context: PolicyContext {
            home,
            cwd,
            trusted_root: cfg.trusted_root.clone(),
            // IM 与远程回合禁止直接读取会话、Codex 记忆和其它敏感子树。
            restrict_sensitive_reads: true,
        },
        timeout_secs: DEFAULT_TIMEOUT_SECS,
        output_cap_bytes: DEFAULT_OUTPUT_CAP_BYTES,
        env_snapshot: cfg.env_snapshot.clone(),
    }
}

/// 构建 IM turn 的工具注册表:与桌面(llm_commands.rs)全集对齐 ——
/// probe_env / run_shell / list_dir / terminal_read / task_list
/// (+tavily 当配置就绪;+terminal_write 当 coding 总闸开;
/// +agent_config 当 agent_home 可解析)。
///
/// 环境解析与桌面 / CLI 同源:`pty::resolve_yh_cwd(None)`(fallback
/// `~/.kaya`)与 `pty::resolve_shell()`,三端行为一致(lib.rs round-7
/// 注释)。terminal_read / terminal_write / agent_config 共享
/// TurnConfig 注入的桌面同一份 store(2026-08-22 镜像对齐:此前每次
/// 新建空 store,IM 侧 terminal_read 永远答「无 tab」)。env_snapshot
/// 同样共享 TurnConfig 注入的桌面同一份 scrubbed 快照(2026-09-07
/// 修复,见 im_run_shell_tool 注释)。
#[cfg(test)]
fn build_im_tools(
    cfg: &TurnConfig,
    scrub_level: Arc<Mutex<ScrubLevel>>,
    conversation_id: &str,
    sink: Arc<dyn crate::llm::agent_events::LlmEventSink>,
) -> ToolRegistry {
    build_im_tools_with_remote(cfg, scrub_level, conversation_id, sink, true, None)
}

fn build_im_tools_with_remote(
    cfg: &TurnConfig,
    scrub_level: Arc<Mutex<ScrubLevel>>,
    conversation_id: &str,
    sink: Arc<dyn crate::llm::agent_events::LlmEventSink>,
    allow_remote: bool,
    remote_origin: Option<crate::remote::peer_agent_access::RemoteGrantOrigin>,
) -> ToolRegistry {
    use crate::llm::policy::PolicyContext;
    use crate::llm::tools::list_dir::ListDirTool;
    use crate::llm::tools::probe_env::ProbeEnvTool;
    use crate::llm::tools::task_list::TaskListTool;
    use crate::llm::tools::terminal_read::TerminalReadTool;

    let remote_bridge = if allow_remote {
        cfg.remote_bridge.clone()
    } else {
        None
    };
    let strict_scrub = cfg.scrub_level == ScrubLevel::Strict;

    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ProbeEnvTool));

    // RunShellTool 经 im_run_shell_tool 构造(env_snapshot wiring 有单测锁)。
    reg.register(Arc::new(im_run_shell_tool(cfg, &scrub_level)));
    // ListDirTool 与 run_shell 同根(llm_commands.rs 同款:值类型,三字段
    // 均为启动期常量,各持一份 clone 无共享状态顾虑)。
    let home = crate::pty::env::get_home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let policy_context_list_dir = PolicyContext {
        home,
        cwd: crate::pty::resolve_yh_cwd(None),
        trusted_root: cfg.trusted_root.clone(),
        // 与 im_run_shell_tool 共用敏感路径清单。
        restrict_sensitive_reads: true,
    };
    reg.register(Arc::new(ListDirTool {
        policy_context: policy_context_list_dir,
        scrub_level: scrub_level.clone(),
    }));

    let catalog = std::sync::Arc::new(crate::agents::catalog::load_catalog());
    // 2026-08-22 镜像对齐:共享桌面同一份 store(此前每次新建空 store,
    // IM 侧 terminal_read 永远答「无 tab」)。
    reg.register(Arc::new(TerminalReadTool {
        store: cfg.terminal_history.clone(),
        scrub_level: scrub_level.clone(),
        writers: cfg.terminal_writers.clone(),
        grants: cfg.control_grants.clone(),
        catalog: catalog.clone(),
        conversation_id: conversation_id.to_string(),
        allowed_tabs: None,
        remote_bridge: remote_bridge.clone(),
        strict_scrub,
        allow_local_agy: false,
        state_registry: cfg.agent_registry.clone(),
    }));
    // coding 总闸读共享标志(2026-08-22 起与桌面开关实时一致):关 = 工具
    // 不注册,开 = 注册但仍受逐 tab grant + 每分钟写预算约束。
    if cfg.coding_mode.load(std::sync::atomic::Ordering::Relaxed) {
        reg.register(Arc::new(
            crate::llm::tools::terminal_write::TerminalWriteTool {
                #[cfg(test)]
                ticket_store: None,
                legacy_write_allowed: crate::llm::tools::terminal_write::legacy_write_authority(
                    cfg.coordination.clone(),
                ),
                writers: cfg.terminal_writers.clone(),
                grants: cfg.control_grants.clone(),
                catalog: catalog.clone(),
                sink: sink.clone(),
                conversation_id: conversation_id.to_string(),
                scrub_level: scrub_level.clone(),
                detect: std::sync::Arc::new(crate::agents::running::foreground_agent_outcome),
                max_writes_per_min: crate::llm::tools::terminal_write::DEFAULT_MAX_WRITES_PER_MIN,
                // v2.4.0(2026-09-23,Task 7):busy 软提示 / 重复写入兜底,
                // 与桌面共享同一份注册表与 dedup 表。
                state_registry: cfg.agent_registry.clone(),
                dedup: cfg.write_dedup.clone(),
                // v2.4.0(2026-09-23,Task 10):写后读屏校验闭环,
                // 与桌面共享同一份 history store。
                history: cfg.terminal_history.clone(),
                remote_bridge: remote_bridge.clone(),
                strict_scrub,
                remote_origin,
            },
        ));
    }
    // 2026-10-04 受控写:IM 渠道 sink=None —— create fail-closed
    // (返回提示文本,不 emit 事件;清单只能桌面端改)。
    reg.register(Arc::new(TaskListTool {
        tasks: cfg
            .shared_tasks
            .read()
            .map(|t| t.clone())
            .unwrap_or_default(),
        sink: None,
        conversation_id: String::new(),
    }));
    // agent_config:与桌面同款条件注册(agent_home 可用才注册),
    // edit 走共享 config_edit_grants 授权闸。
    if let (Ok(home), Ok(kimi_home), Ok(codex_home)) = (
        crate::agents::config::agent_home("claude-code"),
        crate::agents::config::agent_home("kimi-code"),
        crate::agents::config::agent_home("codex"),
    ) {
        reg.register(Arc::new(crate::llm::tools::agent_config::AgentConfigTool {
            home,
            kimi_home,
            codex_home,
            grants: cfg.config_edit_grants.clone(),
            sink,
            conversation_id: conversation_id.to_string(),
            scrub_level: scrub_level.clone(),
            headless: false,
        }));
    }

    // tavily:仅在配置就绪时注册(is_search_ready / is_extract_ready
    // 判定在 build_tools 内部);HTTP client 构造失败则跳过,不阻塞
    // 其余工具。
    if let Some(search_cfg) = cfg.search_cfg.as_ref() {
        if let Ok(http) = crate::llm::tools::tavily::client::TavilyClient::new() {
            for tool in crate::llm::tools::tavily::build_tools(
                search_cfg,
                Arc::new(http),
                scrub_level.clone(),
            ) {
                reg.register(tool);
            }
        }
    }
    // v2.4.0(2026-09-23):IM 侧同装 agent_state(有注册表时;只读)。
    if let Some(agent_reg) = &cfg.agent_registry {
        reg.register(Arc::new(crate::llm::tools::agent_state::AgentStateTool {
            registry: agent_reg.clone(),
            allowed_tabs: None,
            coordination: cfg.coordination.clone(),
            queue: cfg
                .shared_todos
                .read()
                .map(|items| items.clone())
                .unwrap_or_default(),
            remote_bridge: remote_bridge.clone(),
            strict_scrub,
            allow_local_agy: false,
            scrub_level: scrub_level.clone(),
        }));
    }
    // 分层上下文 v2(2026-09-24):IM 侧同装 agent_report(与 agent_state
    // 同条件 —— 无 PTY 环境不注册)。
    if let Some(agent_reg) = &cfg.agent_registry {
        reg.register(Arc::new(crate::llm::tools::agent_report::AgentReportTool {
            scrub_level: scrub_level.clone(),
            allowed_tabs: None,
            remote_bridge,
            strict_scrub,
            allow_local_agy: false,
            writers: cfg.terminal_writers.clone(),
            catalog,
            state_registry: Some(agent_reg.clone()),
        }));
    }
    reg
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;
    use std::time::Instant;

    use async_trait::async_trait;

    use super::*;
    use crate::llm::agent_loop_tests::ScriptedLlmClient;
    use crate::llm::client::{ChatRequest, LlmError};
    use crate::llm::conversation::ConversationStore;
    use crate::llm::types::{FinishReason, StreamEvent};

    /// 占位工具(只用于「人为把工具表撑到超限」的裁剪测试):只提供名字
    /// 与空 schema,不参与执行。
    struct DummyTool(&'static str);

    #[async_trait]
    impl crate::llm::tool_registry::Tool for DummyTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self, _locale: crate::llm::locale::Locale) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::Borrowed("dummy")
        }
        fn parameters_schema(&self, _locale: crate::llm::locale::Locale) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _abort_rx: tokio::sync::watch::Receiver<bool>,
            _locale: crate::llm::locale::Locale,
        ) -> Result<crate::llm::tool_registry::ToolResult, crate::llm::tool_registry::ToolError>
        {
            Ok(crate::llm::tool_registry::ToolResult {
                output: String::new(),
                metadata: None,
            })
        }
    }

    /// 测试用 HOME 重定向守卫(2026-08-31 W2-4:dedup 拒重会落
    /// app_log;与 history/io.rs::tests 的 HomeGuard 同款,配套锁是
    /// 跨模块共享的 `crate::history::io::HOME_ENV_LOCK`)。
    struct TestHomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl TestHomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-inbound-test-{}", uuid::Uuid::new_v4()));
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

        /// 经统一入口读当前测试 HOME 分区的 app_log 内容(供断言,2026-09-05)。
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

    /// 测试替身:记录 (chat_id, update) 序列(仿 events_sink 测试的
    /// FakeTransport,但独立定义 —— 那边的是模块私有)。记录完整
    /// `TaggedUpdate` 便于断言代次。push_text 同样记录(2026-09-05
    /// review:空文本拦截提示 / Start 失败补发走这条路)。
    #[derive(Default)]
    struct FakeTransport {
        records: StdMutex<Vec<(String, TaggedUpdate)>>,
        pushes: StdMutex<Vec<(String, String)>>,
    }
    impl FakeTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn snapshot(&self) -> Vec<(String, TaggedUpdate)> {
            self.records.lock().unwrap().clone()
        }

        fn push_snapshot(&self) -> Vec<(String, String)> {
            self.pushes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ChannelTransport for FakeTransport {
        async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
            self.records
                .lock()
                .unwrap()
                .push((chat_id.to_string(), update.clone()));
            Ok(())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .unwrap()
                .push((chat_id.to_string(), text.to_string()));
            Ok(())
        }
    }

    /// 记录事件 kind 的捕获 sink(Task 9 镜像测试的 ui sink 替身,
    /// 照 fanout_sink.rs 测试的写法)。
    #[derive(Default)]
    struct CaptureSink(StdMutex<Vec<serde_json::Value>>);

    impl CaptureSink {
        fn kinds(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter_map(|v| v["kind"].as_str().map(str::to_string))
                .collect()
        }
    }

    impl LlmEventSink for CaptureSink {
        fn emit(&self, event: LlmEvent) {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::to_value(&event).unwrap());
        }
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

    /// 轮询等待第 `n` 个出站终态(Finish / Error / Interrupted),
    /// 返回完整记录。handle_inbound 是 fire-and-forget,测试只能靠
    /// 轮询 transport;按「第 n 个终态」计数而非"存在终态",否则第二
    /// 个 turn 的等待会被上一个 turn 的 Finish 立即满足。
    /// 2026-09-05 review:终态含 Interrupted —— 同 chat 连续两条消息
    /// 时第二条 signal-prev 第一条的在途 turn,旧 turn 的终态是
    /// Finish 还是 Interrupted 取决于调度时序(竞态,两种都合法)。
    async fn wait_for_finishes(
        transport: &FakeTransport,
        n: usize,
        timeout: Duration,
    ) -> Vec<(String, TaggedUpdate)> {
        let deadline = Instant::now() + timeout;
        loop {
            let records = transport.snapshot();
            let terminal = records
                .iter()
                .filter(|(_, t)| {
                    matches!(
                        t.update,
                        OutboundUpdate::Finish(_)
                            | OutboundUpdate::Error(_)
                            | OutboundUpdate::ErrorNoDetail
                            | OutboundUpdate::Interrupted(_)
                    )
                })
                .count();
            if terminal >= n {
                return records;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {n} terminal outbound update(s); got {:?}",
                transport.snapshot()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    struct TestEnv {
        _dir: tempfile::TempDir,
        conversations: ConversationStore,
        sessions: Arc<Mutex<SessionMap>>,
        dedup: Arc<Mutex<MsgIdDedup>>,
        /// 共享 abort 表(handle_inbound 参数,fix round-1 F1):
        /// 跨消息复用,signal-prev 才真正生效。
        abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    }

    async fn setup_env() -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let conversations = ConversationStore::new_persistent(dir.path().join("convs")).await;
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
        let abort_flags: Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        TestEnv {
            _dir: dir,
            conversations,
            sessions,
            dedup,
            abort_flags,
        }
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
            control_grants: crate::llm::control_grants::new_control_grant_store(),
            config_edit_grants: crate::llm::config_edit_grants::new_config_edit_grant_store(),
            shared_tasks: Arc::new(std::sync::RwLock::new(Vec::new())),
            tab_titles: super::super::events_sink::new_shared_tab_titles(),
            turn_origins: None,
            env_snapshot: Arc::new(std::collections::HashMap::new()),
            agent_registry: None,
            situation_fingerprints: None,
            write_dedup: None,
            shared_todos: Default::default(),
            remote_bridge: None,
            coordination: None,
            inbound_gate: None,
            remote_grant_hook: None,
            expected_conversation_id: None,
        }
    }

    fn scripted_factory(responses: Vec<Vec<StreamEvent>>) -> ClientFactory {
        let client: Arc<dyn LLMClient> = Arc::new(ScriptedLlmClient::new(responses));
        // 显式标注参数类型:ClientFactory 是 HRTB 的 Fn(&TurnConfig),
        // 裸 `|_|` 闭包在高阶生命周期推导上会报 "not general enough"。
        Arc::new(move |_cfg: &TurnConfig| client.clone())
    }

    fn inbound_msg(msg_id: &str, text: &str) -> InboundMessage {
        InboundMessage {
            kind: super::super::ChannelKind::Feishu,
            chat_id: "ou_test".into(),
            msg_id: msg_id.into(),
            text: text.into(),
            sender: "ou_test_sender".into(),
        }
    }

    /// v2.4.0(Task 8,2026-09-23):coding 总闸开 + 注册表在场时,IM 入站
    /// 文本前拼态势块;总闸关 → 原样返回。
    #[tokio::test]
    async fn inbound_injects_situation_when_coding_mode_on() {
        let registry = crate::agents::state_registry::new_agent_state_registry();
        crate::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &crate::pty::status_sink::TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "干活".into(),
                options: Vec::new(),
                status: None,
            },
            std::time::SystemTime::now(),
        );
        let cfg = TurnConfig {
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agent_registry: Some(registry),
            situation_fingerprints: Some(
                crate::llm::agent_situation::new_situation_fingerprint_store(),
            ),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let text = situation_text_for(&cfg, "conv-test", "push", ChannelKind::Feishu);
        assert!(text.contains("[host] 运行中 agent 态势:"));
        // coding 总闸关 → 不注入
        cfg.coding_mode
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            situation_text_for(&cfg, "conv-test", "push", ChannelKind::Feishu),
            "push"
        );
    }

    /// 断言①:纯文本响应 → transport 收到 Finish(回答全文)。
    #[tokio::test]
    async fn finish_carries_answer_text() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        handle_inbound(
            inbound_msg("msg-1", "你好"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![
                text("m1", "你"),
                text("m1", "好!"),
                finish("m1"),
            ]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        let records = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        assert!(
            records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Finish(ref f) if f == "你好!")),
            "expected Finish carrying full answer text, got {records:?}"
        );
    }

    /// Task 9 镜像回归:镜像 turn 的事件扇出到 ui sink —— ui 收到
    /// user_message_committed(run_im_turn 手动补发)+ text_delta +
    /// chat_finished;transport(channel)侧收不到 UserMessageCommitted
    /// 的回声(UserEcho 只来自桌面 llm_chat 路径,IM turn 不把该事件
    /// 发给 channel sink —— 自己刚在飞书打过的话不再弹回飞书)。
    /// 非镜像(None)路径行为不变:由既有测试的原断言覆盖。
    #[tokio::test]
    async fn mirror_turn_fans_out_to_ui_sink_and_commits_user_message() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());
        let lifecycle = cfg.turn_lifecycle.clone();
        let ui = Arc::new(CaptureSink::default());

        handle_inbound(
            inbound_msg("msg-mirror", "你好"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            scripted_factory(vec![vec![text("m1", "hi"), finish("m1")]]),
            transport.clone(),
            Some(ui.clone()),
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;

        let kinds = ui.kinds();
        for expected in ["user_message_committed", "text_delta", "chat_finished"] {
            assert!(
                kinds.contains(&expected.to_string()),
                "ui sink 应收到 {expected},实际: {kinds:?}"
            );
        }
        assert!(
            !transport
                .snapshot()
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::UserEcho(_))),
            "IM turn 不得向 channel 侧回显 UserEcho: {:?}",
            transport.snapshot()
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = lifecycle.snapshot();
                if !snapshot.turns.is_empty()
                    && snapshot
                        .turns
                        .iter()
                        .all(|turn| !turn.live && turn.ui_finished)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("真实IM任务完成后lease终态与UI终态均可查询");
    }

    #[tokio::test]
    async fn mirror_turns_share_identity_within_turn_and_differ_across_turns() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let ui = Arc::new(CaptureSink::default());
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());
        let clients = scripted_factory(vec![
            vec![text("m1", "one"), finish("m1")],
            vec![text("m2", "two"), finish("m2")],
        ]);

        handle_inbound(
            inbound_msg("msg-identity-1", "first"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg.clone(),
            clients.clone(),
            transport.clone(),
            Some(ui.clone()),
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        let first_events = ui.0.lock().unwrap().clone();
        let first_turn_id = first_events[0]["turn_id"]
            .as_str()
            .expect("UI-only user commit must carry turn_id")
            .to_string();
        assert!(first_turn_id.starts_with("channel-turn-"));
        for event in &first_events {
            assert_eq!(event["turn_id"], first_turn_id, "got: {event}");
            assert_eq!(event["turn_origin"], "im", "got: {event}");
            assert!(event.get("inline_optimize_attempt_id").is_none());
        }

        handle_inbound(
            inbound_msg("msg-identity-2", "second"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            clients,
            transport.clone(),
            Some(ui.clone()),
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 2, Duration::from_secs(10)).await;
        let all_events = ui.0.lock().unwrap().clone();
        let second_events = &all_events[first_events.len()..];
        let second_turn_id = second_events[0]["turn_id"]
            .as_str()
            .expect("second turn user commit must carry turn_id")
            .to_string();
        assert!(second_turn_id.starts_with("channel-turn-"));
        assert_ne!(second_turn_id, first_turn_id);
        for event in second_events {
            assert_eq!(event["turn_id"], second_turn_id, "got: {event}");
            assert_eq!(event["turn_origin"], "im", "got: {event}");
            assert!(event.get("inline_optimize_attempt_id").is_none());
        }
    }

    #[tokio::test]
    async fn mirrored_native_route_does_not_read_codex_model_history() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let ui = Arc::new(CaptureSink::default());
        let conv_id = env.conversations.create().await;
        let codex_history = env.conversations.for_model_history(&["codex", "route-a"]);
        for (role, content, reasoning) in [
            (
                Role::Assistant,
                "codex visible",
                Some("PRIVATE_CODEX_REASONING"),
            ),
            (Role::Tool, "PRIVATE_CODEX_TOOL_RESULT", None),
        ] {
            codex_history
                .append_message(
                    &conv_id,
                    Message {
                        id: uuid::Uuid::new_v4().to_string(),
                        role,
                        content: content.into(),
                        reasoning: reasoning.map(str::to_owned),
                        tool_call_id: None,
                        tool_calls: None,
                        images: vec![],
                        created_at: 1,
                        turn_identity: None,
                    },
                )
                .await;
        }
        env.sessions.lock().await.put(
            &session_key(ChannelKind::Feishu, "ou_test"),
            conv_id.clone(),
        );
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                StreamEvent::ToolCall {
                    message_id: "first".into(),
                    tool_call_id: "call_im".into(),
                    name: "probe_env".into(),
                    args: serde_json::json!({}),
                },
                finish("first"),
            ],
            vec![text("second", "IM visible answer"), finish("second")],
            vec![text("third", "IM continued"), finish("third")],
        ]));
        let factory: ClientFactory = {
            let client = client.clone();
            Arc::new(move |_: &TurnConfig| client.clone())
        };
        for (index, prompt) in ["first IM question", "next IM question"]
            .into_iter()
            .enumerate()
        {
            handle_inbound(
                inbound_msg(&format!("mirror-isolation-{index}"), prompt),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
                factory.clone(),
                transport.clone(),
                Some(ui.clone()),
            )
            .await
            .unwrap();
            wait_for_finishes(&transport, index + 1, Duration::from_secs(10)).await;
        }
        let requests = client.take_requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[1]
            .messages
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("call_im")));
        assert!(requests[2]
            .messages
            .iter()
            .any(|m| m.content == "IM visible answer"));
        let other = Arc::new(
            ScriptedLlmClient::new(vec![vec![
                text("other", "different route answer"),
                finish("other"),
            ]])
            .with_history_key("different-resolved-native-route"),
        );
        let other_factory: ClientFactory = {
            let other = other.clone();
            Arc::new(move |_: &TurnConfig| other.clone())
        };
        handle_inbound(
            inbound_msg("mirror-other-route", "another route"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            other_factory,
            transport.clone(),
            Some(ui.clone()),
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 3, Duration::from_secs(10)).await;
        let other_requests = other.take_requests();
        assert!(other_requests[0]
            .messages
            .iter()
            .any(|m| m.content == "another route"));
        assert!(!other_requests[0]
            .messages
            .iter()
            .any(|m| m.content == "IM visible answer"));
        assert!(ui.kinds().contains(&"text_delta".to_string()));
        for (index, request) in requests.iter().enumerate() {
            assert!(
                !request
                    .messages
                    .iter()
                    .any(|m| m.content.contains("PRIVATE_CODEX")
                        || m.reasoning
                            .as_deref()
                            .is_some_and(|r| r.contains("PRIVATE_CODEX"))),
                "Native request {index} crossed the mirrored model history boundary"
            );
        }
    }

    /// 断言②+⑤:turn 结束后会话里有 user + assistant 消息;同 chat
    /// 的第二条消息复用同一会话(会话映射生效,不另建新会话)。
    #[tokio::test]
    async fn history_has_user_and_assistant_and_second_msg_reuses_session() {
        let env = setup_env().await;
        let transport = FakeTransport::new();

        // 第一条消息:两个 turn 各吃一个脚本化响应。
        let factory = {
            let responses = vec![
                vec![text("m1", "第一答"), finish("m1")],
                vec![text("m2", "第二答"), finish("m2")],
            ];
            let client: Arc<dyn LLMClient> = Arc::new(ScriptedLlmClient::new(responses));
            // 显式标注参数类型,理由同 scripted_factory。
            Arc::new(move |_cfg: &TurnConfig| client.clone()) as ClientFactory
        };
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());
        handle_inbound(
            inbound_msg("msg-1", "第一条"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            factory.clone(),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;

        // 第二条消息(不同 msg_id,同 chat)→ 应复用同一会话。
        handle_inbound(
            inbound_msg("msg-2", "第二条"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            factory.clone(),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 2, Duration::from_secs(10)).await;

        // 映射里只有一个会话。
        let conv_ids: Vec<_> = {
            let sessions = env.sessions.lock().await;
            let mut v = Vec::new();
            let key = session_key(super::super::ChannelKind::Feishu, "ou_test");
            if let Some(id) = sessions.get(&key) {
                v.push(id);
            }
            v
        };
        assert_eq!(conv_ids.len(), 1, "same chat must map to one conversation");
        let msgs = env.conversations.messages(&conv_ids[0]).await;
        let roles: Vec<_> = msgs.iter().map(|m| m.role.clone()).collect();
        let user_count = roles.iter().filter(|r| matches!(r, Role::User)).count();
        let assistant_count = roles
            .iter()
            .filter(|r| matches!(r, Role::Assistant))
            .count();
        assert_eq!(user_count, 2, "two user messages expected: {msgs:?}");
        assert_eq!(
            assistant_count, 2,
            "two assistant messages expected: {msgs:?}"
        );
    }

    /// 断言③:同一 msg_id 二次投递 → 直接 Ok、无新 turn(无新消息、
    /// 无第二次 Finish)。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn duplicate_msg_id_is_ignored() {
        // 2026-08-31 review W2-4:dedup 拒重路径会经 log_channel_warn
        // 落一行 app_log(~/.kaya/logs)—— 重定向 HOME 到 tempdir,
        // 不写真实用户目录(HOME_ENV_LOCK 与 history/agent 测试共享,
        // set_var 是 process-global)。
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());
        let args = || inbound_msg("msg-dup", "只跑一次");

        handle_inbound(
            args(),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg.clone(),
            scripted_factory(vec![vec![text("m1", "答"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        let records = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        let first_finishes = records
            .iter()
            .filter(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_)))
            .count();

        // 重复投递:立即 Ok(dedup 拦下),不产生第二个 turn。
        handle_inbound(
            args(),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            scripted_factory(vec![]), // 若 dedup 失效,这里会 panic(run out of responses)
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 给潜在的第二个 turn 留一点调度时间,然后确认无新增。
        tokio::time::sleep(Duration::from_millis(200)).await;
        let finish_count = transport
            .snapshot()
            .iter()
            .filter(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_)))
            .count();
        assert_eq!(
            finish_count, first_finishes,
            "duplicate delivery must not trigger a second Finish"
        );
    }

    /// 2026-09-15 Phase 0-A(远程控制,spec §4.4):入站管线对
    /// `ChannelKind::Remote` 天然通用的端到端验证 —— kind 只经
    /// `as_str`(日志 / 冷却 scope)与 `session_key`(会话映射)两处
    /// 消费,无任何「kind 只有 feishu/wecom 两值」的隐式假设。
    /// 全链路:dedup → guard → 会话映射(落 `remote:` 前缀复合键,
    /// 不污染 feishu 前缀)→ spawn turn → Finish 出站。
    #[tokio::test]
    async fn remote_kind_turn_maps_session_under_remote_prefix() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let msg = InboundMessage {
            kind: super::super::ChannelKind::Remote,
            chat_id: "dev_session_1".into(),
            // 远程 msg_id 取命令帧 cmd_id(ULID 形态,无平台前缀惯例)。
            msg_id: "01J9ZQ8K3M4N5P6Q7R8S9T0V1W".into(),
            text: "远程你好".into(),
            sender: "remote-user".into(),
        };
        handle_inbound(
            msg,
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m1", "远程答"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        let records = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        assert!(
            records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Finish(ref f) if f == "远程答")),
            "remote turn 应正常跑完并携带回答: {records:?}"
        );
        // 会话映射落在 remote 前缀复合键下;feishu 前缀下不得有条目。
        let sessions = env.sessions.lock().await;
        assert!(
            sessions
                .get(&session_key(
                    super::super::ChannelKind::Remote,
                    "dev_session_1"
                ))
                .is_some(),
            "remote chat 应映射到 remote: 前缀复合键"
        );
        assert!(
            sessions
                .get(&session_key(
                    super::super::ChannelKind::Feishu,
                    "dev_session_1"
                ))
                .is_none(),
            "remote 入站不得污染 feishu 前缀"
        );
    }

    /// 断言④:输入含 API key 形态字符串时,持久化的 user message
    /// 已脱敏(原始密钥不落盘 —— round-14 defense-in-depth)。
    #[tokio::test]
    async fn guard_redacts_secret_in_persisted_user_message() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let secret = "sk-abcdefghijklmnopqrstuvwxyz012345";
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());

        handle_inbound(
            inbound_msg(
                "msg-secret",
                &format!("帮我看看这个 key {secret} 有没有问题"),
            ),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            scripted_factory(vec![vec![text("m1", "好的"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;

        let key = session_key(super::super::ChannelKind::Feishu, "ou_test");
        let conv_id = env
            .sessions
            .lock()
            .await
            .get(&key)
            .expect("session mapping should exist");
        let msgs = env.conversations.messages(&conv_id).await;
        let user = msgs
            .iter()
            .find(|m| matches!(m.role, Role::User))
            .expect("user message should be persisted");
        assert!(
            !user.content.contains(secret),
            "persisted user message must not contain the raw secret: {:?}",
            user.content
        );
    }

    /// 挂起型测试客户端:stream_chat 返回永不产出事件的流(turn 卡在
    /// provider 调用上),并记录每次调用收到的 abort receiver —— 供
    /// 断言「旧 turn 的 abort flag 被 signal」(fix round-1 F1)。
    #[derive(Default)]
    struct HangingClient {
        abort_rxs: StdMutex<Vec<watch::Receiver<bool>>>,
    }

    impl HangingClient {
        fn factory(this: Arc<Self>) -> ClientFactory {
            // 显式标注参数类型,理由同 scripted_factory(HRTB 推导)。
            Arc::new(move |_cfg: &TurnConfig| this.clone() as Arc<dyn LLMClient>)
        }
    }

    #[async_trait]
    impl LLMClient for HangingClient {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            abort: watch::Receiver<bool>,
        ) -> Result<
            std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
            LlmError,
        > {
            self.abort_rxs.lock().unwrap().push(abort);
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    /// fix round-1 F1 回归:同一 chat 连发两条消息时,第二条消息的
    /// turn 注册必须 signal 掉第一个在途 turn 的 abort sender(共享
    /// abort_flags 表的 signal-prev)。此前实现每次新建局部空表,
    /// signal-prev 永不可达。
    #[tokio::test]
    async fn second_message_signals_in_flight_turn_abort_flag() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let hanging = Arc::new(HangingClient::default());
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());

        // 第一条消息 → turn1 启动并卡在 stream_chat(流挂起)。
        handle_inbound(
            inbound_msg("msg-1", "慢慢想"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg.clone(),
            HangingClient::factory(hanging.clone()),
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 等 turn1 真正进入 stream_chat(abort_rx 已被记录)——
        // fire-and-forget 下只能轮询。
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for turn1 to reach stream_chat"
            );
            if !hanging.abort_rxs.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 第二条消息(同 chat)→ 注册新 sender 时必须 signal 旧 sender。
        handle_inbound(
            inbound_msg("msg-2", "改答这个"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            HangingClient::factory(hanging.clone()),
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 断言:turn1 的 abort receiver 收到 true。取 msg-2 注册前的
        // receiver 克隆(msg-2 的 stream_chat 可能也已被调用)。
        //
        // 用 `borrow()` 而非 `has_changed()`:旧 turn 被 signal 后会走
        // "aborted" 路径退出并 drop 自己的 sender,此时 has_changed()
        // 返回 Err(RecvError)(通道关闭),但 borrow() 仍能读到最终值
        // true —— 这正是「signal 已发生」的证明。
        let first_rx = {
            let rxs = hanging.abort_rxs.lock().unwrap();
            rxs[0].clone()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for turn1 abort flag to be signaled"
            );
            if *first_rx.borrow() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// abort 注册竞态修复回归(review):注册在 `handle_inbound` 同步
    /// 路径完成 —— 两次 `handle_inbound` 返回后,abort_flags 里必须
    /// 已是第二条消息的 sender 且第一条的已被 signal,全程不依赖
    /// spawned turn task 的调度顺序(确定性断言,不轮询)。
    #[tokio::test]
    async fn abort_registration_is_synchronous_and_ordered() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let hanging = Arc::new(HangingClient::default());
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());

        handle_inbound(
            inbound_msg("msg-1", "第一条"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg.clone(),
            HangingClient::factory(hanging.clone()),
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 同步注册:handle_inbound 返回时表里必须已有条目(spawned
        // task 可能尚未被调度)。
        let first = {
            let flags = env.abort_flags.lock().await;
            assert_eq!(flags.len(), 1, "首条消息的 sender 必须已同步注册");
            flags.values().next().unwrap().clone()
        };
        let first_rx = first.subscribe();

        handle_inbound(
            inbound_msg("msg-2", "第二条"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            HangingClient::factory(hanging.clone()),
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 第二条返回时:旧 sender 已 signal(signal-prev),表里已换成
        // 新 sender —— 后到消息赢,与消息到达顺序一致。
        assert!(
            *first_rx.borrow(),
            "第二条消息注册后,第一条的 abort sender 必须已被 signal"
        );
        let second = {
            let flags = env.abort_flags.lock().await;
            assert_eq!(flags.len(), 1, "同一 conv 只能有一个在途条目");
            flags.values().next().unwrap().clone()
        };
        assert!(
            !Arc::ptr_eq(&first, &second),
            "abort_flags 里必须已是第二条消息的 sender"
        );
    }

    /// 在途来源登记(2026-09-06,任务 9):cfg.turn_origins 为 Some 时,
    /// abort 注册同点把 conv → TurnOrigin::Im 写入(桌面 host 回合
    /// 「不抢 IM 在途」的判定数据源);None 时不登记(测试/无联动)。
    #[tokio::test]
    async fn inbound_registers_im_turn_origin() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let origins: super::super::TurnOriginMap = Default::default();
        let cfg = TurnConfig {
            turn_origins: Some(origins.clone()),
            ..test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned())
        };
        handle_inbound(
            inbound_msg("msg-origin", "登记来源"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            scripted_factory(vec![vec![text("m1", "答"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        let key = session_key(super::super::ChannelKind::Feishu, "ou_test");
        let conv = env.sessions.lock().await.get(&key).expect("映射必须存在");
        assert_eq!(
            origins.lock().await.get(&conv),
            Some(&super::super::TurnOrigin::Im),
            "IM 回合必须在 abort 注册同点登记来源"
        );
    }

    /// 空 msg_id 跳过 dedup 回归(review):平台未下发 msgid 时 parse
    /// 层兜底空串;空串若进 dedup 缓存会把之后所有无 id 消息判重
    /// 丢弃(一条毒化全丢)。两条空 msg_id 消息都必须各自跑出 turn。
    #[tokio::test]
    async fn empty_msg_id_is_not_deduped() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let factory = {
            let responses = vec![
                vec![text("m1", "答一"), finish("m1")],
                vec![text("m2", "答二"), finish("m2")],
            ];
            let client: Arc<dyn LLMClient> = Arc::new(ScriptedLlmClient::new(responses));
            // 显式标注参数类型,理由同 scripted_factory。
            Arc::new(move |_cfg: &TurnConfig| client.clone()) as ClientFactory
        };
        for q in ["第一问", "第二问"] {
            handle_inbound(
                inbound_msg("", q),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
                factory.clone(),
                transport.clone(),
                None,
            )
            .await
            .unwrap();
        }
        // 两条空 msg_id 消息都必须产生终态(第二条不得被判重丢弃)。
        wait_for_finishes(&transport, 2, Duration::from_secs(10)).await;
    }

    /// IM 工具集按 Coding、Agent 与搜索配置精确装配，无记忆读写工具。
    #[test]
    fn im_tool_registry_matches_restricted_surface() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let sink: Arc<dyn crate::llm::agent_events::LlmEventSink> =
            Arc::new(crate::llm::agent_events::NullSink);

        // 与 build_im_tools 内部同一条件:三个 agent_home 都可用才注册
        // agent_config。测试环境有没有 agent 安装不确定,动态算期望值。
        let agent_config_expected = matches!(
            (
                crate::agents::config::agent_home("claude-code"),
                crate::agents::config::agent_home("kimi-code"),
                crate::agents::config::agent_home("codex"),
            ),
            (Ok(_), Ok(_), Ok(_))
        );
        let base_expected = || {
            let mut v: Vec<String> = [
                "probe_env",
                "run_shell",
                "list_dir",
                "terminal_read",
                "task_list",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            if agent_config_expected {
                v.push("agent_config".to_string());
            }
            v.sort();
            v
        };
        let sorted_names = |reg: &crate::llm::tool_registry::ToolRegistry| {
            let mut names: Vec<_> = reg
                .definitions(crate::llm::locale::Locale::ZhCn)
                .into_iter()
                .map(|d| d.name)
                .collect();
            names.sort();
            names
        };

        // coding 关:集合恰好 = 基础集(terminal_write / tavily 均不出现)。
        let cfg = test_cfg("/tmp/kaya-test-root".into());
        let reg = build_im_tools(&cfg, scrub.clone(), "conv-tools", sink.clone());
        assert_eq!(
            sorted_names(&reg),
            base_expected(),
            "coding_mode=false 时 IM 工具表必须逐字等于基础安全子集"
        );

        // coding 开:集合恰好 = 基础集 + terminal_write(多一个、仅一个)。
        let cfg_coding = TurnConfig {
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let reg = build_im_tools(&cfg_coding, scrub.clone(), "conv-tools", sink.clone());
        let mut expected = base_expected();
        expected.push("terminal_write".to_string());
        expected.sort();
        assert_eq!(
            sorted_names(&reg),
            expected,
            "coding_mode=true 时工具表必须恰好多 terminal_write"
        );

        // 共享标志每 turn 现读(2026-08-22 一致性修复):同一 cfg 运行中翻转
        // AtomicBool,重建工具表跟随 —— 渠道侧无需重启即与桌面开关一致。
        let cfg_live = TurnConfig {
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let reg = build_im_tools(&cfg_live, scrub.clone(), "conv-tools", sink.clone());
        assert!(
            !sorted_names(&reg).contains(&"terminal_write".to_string()),
            "初始 false 时不应注册 terminal_write"
        );
        cfg_live
            .coding_mode
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let reg = build_im_tools(&cfg_live, scrub.clone(), "conv-tools", sink.clone());
        assert!(
            sorted_names(&reg).contains(&"terminal_write".to_string()),
            "翻转为 true 后重建工具表必须注册 terminal_write"
        );

        // tavily 就绪(coding 关):集合恰好 = 基础集 + tavily_search /
        // tavily_extract(参照 fb2a342 被删旧测试的 tavily 段)。
        use crate::llm::search_config::{SearchProvidersConfig, TavilyConfig};
        let cfg_tavily = TurnConfig {
            search_cfg: Some(SearchProvidersConfig {
                tavily: Some(TavilyConfig {
                    api_key: "tvly-test".into(),
                    search_enabled: true,
                    extract_enabled: true,
                }),
            }),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let reg = build_im_tools(&cfg_tavily, scrub, "conv-tools", sink);
        let mut expected = base_expected();
        expected.push("tavily_search".to_string());
        expected.push("tavily_extract".to_string());
        expected.sort();
        assert_eq!(
            sorted_names(&reg),
            expected,
            "tavily 就绪时工具表只能是基础集 + 两个 tavily 工具"
        );
    }

    /// IM 解除内置工具上限裁剪后，峰值与扩展工具全部保留，definitions 与注册表逐字同步。
    #[test]
    fn im_tools_preserve_full_registry_without_builtin_cap_trimming() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        use crate::llm::search_config::{SearchProvidersConfig, TavilyConfig};
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let sink: Arc<dyn crate::llm::agent_events::LlmEventSink> =
            Arc::new(crate::llm::agent_events::NullSink);

        let cfg = TurnConfig {
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agent_registry: Some(crate::agents::state_registry::new_agent_state_registry()),
            search_cfg: Some(SearchProvidersConfig {
                tavily: Some(TavilyConfig {
                    api_key: "tvly-test".into(),
                    search_enabled: true,
                    extract_enabled: true,
                }),
            }),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let mut reg = build_im_tools(&cfg, scrub, "conv-tools", sink);
        for name in [
            "extra_a", "extra_b", "extra_c", "extra_d", "extra_e", "extra_f",
        ] {
            reg.register(Arc::new(DummyTool(name)));
        }
        assert!(reg.len() > crate::llm::yunhou_chat::MAX_BUILTIN_TOOLS);
        let defs = reg.definitions(crate::llm::locale::Locale::ZhCn);
        assert_eq!(defs.len(), reg.len());
        let def_names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            def_names,
            reg.names().iter().map(|s| s.as_str()).collect::<Vec<_>>()
        );
        for core in crate::llm::tool_registry::BUILTIN_CORE_TOOLS {
            if reg.get(core).is_some() {
                assert!(def_names.contains(core));
            }
        }
    }

    /// 2026-08-22 镜像对齐回归:terminal_read 必须读到 TurnConfig
    /// 注入的共享 history store(此前每次新建空 store,IM 侧永远答
    /// 「无 tab」)。
    #[test]
    fn im_terminal_read_uses_injected_shared_store() {
        let cfg = test_cfg("/tmp/kaya-test-root".into());
        let store = cfg.terminal_history.clone();
        // 与 pty_tauri 写入侧同 API:feed 一段画面进 tab "tab-x"。
        crate::pty::history::feed_test_screen(&store, "tab-x", "hello-from-shared-store");
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let sink: Arc<dyn crate::llm::agent_events::LlmEventSink> =
            Arc::new(crate::llm::agent_events::NullSink);
        let reg = build_im_tools(&cfg, scrub, "conv-tools", sink);
        // 校准点:ToolRegistry 没有 execute 方法,definitions() 的
        // ToolDefinition 也没有 id 字段 —— 走 reg.get(name) 取工具,
        // 再调 Tool::execute(args, abort_rx)(断言语义不变)。
        let tool = reg.get("terminal_read").expect("terminal_read 必须注册");
        let out = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(tool.execute(
                serde_json::json!({ "tab_id": "tab-x" }),
                crate::llm::tool_registry::dummy_abort_rx(),
                crate::llm::locale::Locale::ZhCn,
            ))
            .expect("terminal_read 执行失败");
        assert!(
            out.output.contains("hello-from-shared-store"),
            "terminal_read 必须读到注入的共享 store,实际输出: {}",
            out.output
        );
    }

    fn seed_native_memory(root: &std::path::Path) {
        let summary = root.join("codex/memories_v2");
        let domain = crate::agents::agent_host_root(root.parent().unwrap())
            .join("codex-memory/domains/shared");
        std::fs::create_dir_all(&summary).unwrap();
        std::fs::create_dir_all(&domain).unwrap();
        std::fs::write(summary.join("memory_summary.md"), "v1\n## User Profile\n## User preferences\nKAYA_FACT_synthetic\n## General Tips\n## What's in Memory\n").unwrap();
        std::fs::write(
            domain.join("memory-epochs.json"),
            r#"{"explicit-global":0}"#,
        )
        .unwrap();
    }

    fn contributions(root: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_dir(
            crate::agents::agent_host_root(root.parent().unwrap()).join("codex-memory/pending"),
        )
        .into_iter()
        .flatten()
        .flatten()
        .filter(|item| item.path().extension().is_some_and(|ext| ext == "json"))
        .map(|item| serde_json::from_slice(&std::fs::read(item.path()).unwrap()).unwrap())
        .collect()
    }

    fn clear_native_memory(root: &std::path::Path) {
        let (.., control) = crate::chat_runtime::codex_launch::desktop_runtime_root(root).unwrap();
        crate::memory::lease::ScopeAuthorityStore::open_or_init(
            &control,
            crate::memory::scope::GLOBAL_SCOPE_KEY,
        )
        .unwrap()
        .advance(true)
        .unwrap();
    }

    fn task_list_then_answer() -> ScriptedLlmClient {
        ScriptedLlmClient::new(vec![
            vec![
                StreamEvent::ToolCall {
                    message_id: "m1".into(),
                    tool_call_id: "call1".into(),
                    name: "task_list".into(),
                    args: serde_json::json!({}),
                },
                StreamEvent::Finish {
                    message_id: "m1".into(),
                    finish_reason: FinishReason::ToolCalls,
                    usage: None,
                },
            ],
            vec![
                text("m2", "<think>private reasoning</think>普通答复"),
                finish("m2"),
            ],
        ])
    }

    #[tokio::test]
    async fn memory_clear_while_preparing_im_request_blocks_stale_submission() {
        struct PauseOnRequest {
            ready: Arc<tokio::sync::Notify>,
            resume: Arc<tokio::sync::Notify>,
            client: ScriptedLlmClient,
        }
        #[async_trait]
        impl LLMClient for PauseOnRequest {
            async fn stream_chat(
                &self,
                request: ChatRequest,
                abort: watch::Receiver<bool>,
            ) -> Result<
                std::pin::Pin<
                    Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                >,
                LlmError,
            > {
                self.ready.notify_one();
                self.resume.notified().await;
                self.client.stream_chat(request, abort).await
            }
        }
        let env = setup_env().await;
        let root = env._dir.path().join(".kaya");
        seed_native_memory(&root);
        let transport = FakeTransport::new();
        let client = Arc::new(PauseOnRequest {
            ready: Default::default(),
            resume: Default::default(),
            client: ScriptedLlmClient::new(vec![vec![text("m1", "answer"), finish("m1")]]),
        });
        let factory_client = client.clone();
        handle_inbound(
            inbound_msg("turn", "please review the task list"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(root.to_string_lossy().into_owned()),
            Arc::new(move |_| factory_client.clone()),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), client.ready.notified())
            .await
            .unwrap();
        clear_native_memory(&root);
        client.resume.notify_one();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        assert!(client.client.take_requests().iter().all(|request| request
            .messages
            .iter()
            .all(|msg| !msg.content.contains("KAYA_FACT_synthetic"))));
        assert!(contributions(&root).is_empty());
    }

    #[tokio::test]
    async fn memory_clear_between_im_tool_steps_prevents_reuse_and_contribution() {
        struct ClearAfterRequest {
            root: std::path::PathBuf,
            client: ScriptedLlmClient,
        }
        #[async_trait]
        impl LLMClient for ClearAfterRequest {
            async fn stream_chat(
                &self,
                request: ChatRequest,
                abort: watch::Receiver<bool>,
            ) -> Result<
                std::pin::Pin<
                    Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                >,
                LlmError,
            > {
                let stream = self.client.stream_chat(request, abort).await?;
                let root = self.root.clone();
                let mut cleared = false;
                use futures::StreamExt;
                Ok(Box::pin(stream.inspect(move |event| {
                    if !cleared && matches!(event, Ok(StreamEvent::Finish { .. })) {
                        cleared = true;
                        clear_native_memory(&root);
                    }
                })))
            }
        }
        let env = setup_env().await;
        let root = env._dir.path().join(".kaya");
        seed_native_memory(&root);
        let transport = FakeTransport::new();
        let client = Arc::new(ClearAfterRequest {
            root: root.clone(),
            client: task_list_then_answer(),
        });
        let factory_client = client.clone();
        handle_inbound(
            inbound_msg("turn", "please review the task list"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(root.to_string_lossy().into_owned()),
            Arc::new(move |_| factory_client.clone()),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        let requests = client.client.take_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0]
            .messages
            .iter()
            .any(|m| m.content.contains("KAYA_FACT_synthetic")));
        assert!(!requests[1]
            .messages
            .iter()
            .any(|m| m.content.contains("KAYA_FACT_synthetic")));
        assert!(contributions(&root).is_empty());
    }

    #[tokio::test]
    async fn incomplete_im_answers_never_contribute_to_shared_memory() {
        for finish_reason in [Some(FinishReason::Aborted), Some(FinishReason::Error), None] {
            let env = setup_env().await;
            let root = env._dir.path().join(".kaya");
            seed_native_memory(&root);
            let transport = FakeTransport::new();
            let mut script = vec![text("m1", "partial answer")];
            if let Some(finish_reason) = finish_reason {
                script.push(StreamEvent::Finish {
                    message_id: "m1".into(),
                    finish_reason,
                    usage: None,
                });
            }
            handle_inbound(
                inbound_msg("turn", "please review the task list"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                test_cfg(root.to_string_lossy().into_owned()),
                scripted_factory(vec![script]),
                transport.clone(),
                None,
            )
            .await
            .unwrap();
            wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
            assert!(contributions(&root).is_empty());
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn im_shared_summary_is_request_only_and_contribution_excludes_tools_and_host_context() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let env = setup_env().await;
        let root = env._dir.path().join(".kaya");
        seed_native_memory(&root);
        let transport = FakeTransport::new();
        let client = Arc::new(task_list_then_answer());
        let client_for_factory: Arc<dyn LLMClient> = client.clone();
        let factory: ClientFactory = Arc::new(move |_| client_for_factory.clone());
        let prompt = "帮我记住:部署窗口是周五下午";
        handle_inbound(
            inbound_msg(
                "msg-user",
                &format!("[host] 运行中 agent 态势: injected\n\n{prompt}"),
            ),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(root.to_string_lossy().into_owned()),
            factory,
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        for req in &requests {
            assert_eq!(
                req.messages
                    .iter()
                    .filter(|m| m.role == Role::User && m.content.contains("KAYA_FACT_synthetic"))
                    .count(),
                1
            );
        }
        let request = &requests[0];
        assert!(request
            .messages
            .iter()
            .any(|msg| msg.role == Role::User && msg.content.contains(prompt)));
        assert!(request
            .tools
            .iter()
            .all(|tool| !tool.name.starts_with("memory_")));
        assert!(request
            .messages
            .iter()
            .all(|msg| msg.id != "memory-core-context"));
        assert!(transport.push_snapshot().is_empty());
        let conv = env.conversations.list().await;
        let stored = env.conversations.get(&conv[0].id).await.unwrap();
        assert!(!serde_json::to_string(&stored)
            .unwrap()
            .contains("KAYA_FACT_synthetic"));
        let items = contributions(&root);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["origin"], "im");
        assert_eq!(items[0]["user"], prompt);
        assert_eq!(items[0]["assistant"], "普通答复");
        assert!(!items[0].to_string().contains("KAYA_FACT_synthetic"));
        assert!(!root.join("memory").exists());
    }

    #[tokio::test]
    async fn only_human_im_turns_share_the_current_memory_generation() {
        for (kind, id, old_preference, shared) in [
            (ChannelKind::Feishu, "interaction-host-1", false, false),
            (ChannelKind::Feishu, "grant-resume-1", false, false),
            (ChannelKind::Remote, "msg-spa", false, false),
            (ChannelKind::Slack, "msg-old-off", true, true),
            (ChannelKind::Slack, "msg-slack", false, true),
            (ChannelKind::Wecom, "msg-wecom", false, true),
        ] {
            let env = setup_env().await;
            let root = env._dir.path().join(".kaya");
            seed_native_memory(&root);
            if old_preference {
                for path in ["memory", "codex-runtime/chat/memory"] {
                    std::fs::create_dir_all(root.join(path)).unwrap();
                    std::fs::write(
                        root.join(path).join("config.json"),
                        r#"{"enabled":false,"auto_memory_enabled":false}"#,
                    )
                    .unwrap();
                }
            }
            let transport = FakeTransport::new();
            let client = Arc::new(ScriptedLlmClient::new(vec![vec![
                text("m1", "answer"),
                finish("m1"),
            ]]));
            let client_for_factory: Arc<dyn LLMClient> = client.clone();
            let mut msg = inbound_msg(id, "check the launch date");
            msg.kind = kind;
            handle_inbound(
                msg,
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                test_cfg(root.to_string_lossy().into_owned()),
                Arc::new(move |_| client_for_factory.clone()),
                transport.clone(),
                None,
            )
            .await
            .unwrap();
            wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
            let requests = client.take_requests();
            assert_eq!(requests.len(), 1, "{id}");
            assert_eq!(
                requests[0]
                    .messages
                    .iter()
                    .any(|m| m.content.contains("KAYA_FACT_synthetic")),
                shared,
                "{id}"
            );
            assert_eq!(contributions(&root).len(), usize::from(shared), "{id}");
        }
    }

    /// 2026-09-07 修复回归锁(env 三端一致性 P0):IM turn 的 run_shell
    /// 必须携带 TurnConfig 注入的 env_snapshot —— 与桌面 chat 同源的那份
    /// boot 捕获 + Strict scrubbed 快照(llm_commands.rs 从 LLMState 取,
    /// channel_tauri.rs 装配 TurnConfig 时从同一 LLMState clone)。
    /// 此前 build_im_tools 硬编码 `env_snapshot: Arc::default()` 空 map:
    /// macOS 上 IM 远程入口的 run_shell 子进程只有 launchd 最小 PATH
    /// (/usr/bin:/bin:/usr/sbin:/sbin),brew/nvm/cargo 全部 command not
    /// found,与「IM 效果等同在 kaya chat 里发消息」的契约直接冲突。
    #[test]
    fn im_run_shell_tool_uses_cfg_env_snapshot() {
        let mut snap = std::collections::HashMap::new();
        snap.insert(
            "YH_IM_ENV_MARKER".to_string(),
            "marker-2026-09-07".to_string(),
        );
        let cfg = TurnConfig {
            env_snapshot: std::sync::Arc::new(snap),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tool = im_run_shell_tool(&cfg, &scrub);
        assert_eq!(
            tool.env_snapshot
                .get("YH_IM_ENV_MARKER")
                .map(String::as_str),
            Some("marker-2026-09-07"),
            "IM run_shell 必须注入 TurnConfig 的 env_snapshot(与桌面 chat 同源)"
        );
        // 同一 Arc(零拷贝共享),不是 reconstruct 出的第二份 —— 保证 scrub
        // 语义与桌面逐字节一致,不会出现「IM 拿到未 scrub 的 raw 版」分叉。
        assert!(
            std::sync::Arc::ptr_eq(&tool.env_snapshot, &cfg.env_snapshot),
            "IM run_shell 必须与 TurnConfig 共享同一个 env_snapshot Arc"
        );
    }

    /// IM 与远程回合的 run_shell 禁止读敏感子树。
    #[test]
    fn im_run_shell_tool_restricts_sensitive_reads() {
        let cfg = test_cfg("/tmp/kaya-test-root".into());
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tool = im_run_shell_tool(&cfg, &scrub);
        assert!(
            tool.policy_context.restrict_sensitive_reads,
            "IM/远程 run_shell 必须开启敏感子树读限制"
        );
        for path in [
            "memory/2026-10.jsonl",
            "codex/memories/MEMORY.md",
            "codex-runtime/chat/preferences.json",
        ] {
            let deny = crate::llm::policy::check_run_shell_policy(
                &format!("cat /tmp/kaya-test-root/{path}"),
                &tool.policy_context,
            );
            assert!(!deny.allowed, "IM 不得直读 {path}: {deny:?}");
        }
        let allow = crate::llm::policy::check_run_shell_policy(
            "cat /tmp/kaya-test-root/docs/PRODUCT.md",
            &tool.policy_context,
        );
        assert!(allow.allowed, "IM ctx 下读 docs 应放行: {allow:?}");
    }

    /// final review F1 回归(inbound 集成路径):同一 chat 的两轮 turn
    /// 各自持有**不同代次**,且每轮的全部出站更新(含 Start 直发)都
    /// 携带自己那轮的代次 —— transport 端的 `(chat_id, generation)`
    /// 守卫依赖这条契约。
    #[tokio::test]
    async fn two_turns_carry_distinct_generations() {
        let env = setup_env().await;
        let transport = FakeTransport::new();

        handle_inbound(
            inbound_msg("msg-1", "第一问"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m1", "答一"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;

        handle_inbound(
            inbound_msg("msg-2", "第二问"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m2", "答二"), finish("m2")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        wait_for_finishes(&transport, 2, Duration::from_secs(10)).await;

        // 按 Start 分组两轮的代次:必须存在两个不同的代次。
        let start_gens: std::collections::HashSet<u64> = transport
            .snapshot()
            .iter()
            .filter(|(_, t)| matches!(t.update, OutboundUpdate::Start))
            .map(|(_, t)| t.generation)
            .collect();
        assert_eq!(
            start_gens.len(),
            2,
            "两轮 turn 必须各有一个互不相同的代次: {start_gens:?}"
        );
        // 全部记录里没有代次为 0(保留值)的条目。
        assert!(
            !transport.snapshot().iter().any(|(_, t)| t.generation == 0),
            "0 是保留初始态,任何出站更新不得使用"
        );
    }

    // ─── v2.1.10 review R2(M-cap-1 同洞):IM turn panic 兜底 ──────────

    /// 端到端回归:run_chat_loop 在 IM 侧 panic(脚本耗尽的
    /// ScriptedLlmClient 在 stream_chat 里 panic)→ catch_unwind 兜底
    /// 补发 ChatFinished(error),ChannelEventSink 转成 Error 直发,
    /// writer 立即收尾 —— 不再等 FORCED_FINISH_AFTER(10min)且无日志。
    /// 若兜底被改回裸 spawn,本测试会在 wait_for_finishes 超时(10s
    /// 轮询不到任何终态),回归不会静默失效。
    #[tokio::test]
    async fn panicking_turn_emits_error_not_silence() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());
        let lifecycle = cfg.turn_lifecycle.clone();
        handle_inbound(
            inbound_msg("msg-panic", "触发 panic"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            scripted_factory(vec![]), // 脚本耗尽 → stream_chat 内 panic
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        let records = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        assert!(
            records.iter().any(
                |(_, t)| matches!(t.update, OutboundUpdate::Error(ref e) if e.contains("内部错误"))
            ),
            "panic 后必须收到 Error 收尾(通用文案,不含 panic payload): {records:?}"
        );
        assert!(
            !records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_))),
            "panic 路径不得发 Finish: {records:?}"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = lifecycle.snapshot();
                if !snapshot.turns.is_empty()
                    && snapshot
                        .turns
                        .iter()
                        .all(|turn| !turn.live && turn.ui_finished)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("真实IM任务完成后lease终态与UI终态均可查询");
    }

    /// panic 兜底 helper 的行为锁:残留 delta 先冲出、batch loop 被停、
    /// app_log 落一行 error(tag "channel",event im_turn_panic,不带
    /// panic payload)、sink 收到 ChatFinished(finish_reason="error" +
    /// 通用文案)。tempdir 注入 app_log 目录,不写真实 ~/.kaya。
    #[tokio::test]
    async fn im_turn_panic_fallback_emits_error_and_logs() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sink: Arc<dyn LlmEventSink> = ChannelEventSink::new(tx);
        let emitter = LlmEventEmitter::new();
        emitter.buffer_text("m1".into(), "半截输出".into()).await;
        let batch_handle = spawn_batch_loop(sink.clone(), emitter.clone(), "c_panic".into());
        let tmp = tempfile::tempdir().unwrap();

        im_turn_panic_fallback(
            sink.clone(),
            emitter,
            batch_handle.clone(),
            "c_panic".into(),
            tmp.path().to_path_buf(),
        )
        .await;

        // batch loop 已停(sender 关闭后轮询等 batch task 退出)。
        let deadline = Instant::now() + Duration::from_secs(2);
        while !batch_handle.is_closed() {
            assert!(
                Instant::now() < deadline,
                "batch loop must stop after panic fallback"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // app_log 落了一行 error,事件名 im_turn_panic。
        let log_path = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("app-") && n.ends_with(".jsonl"))
            })
            .expect("app_log 文件必须存在");
        let content = std::fs::read_to_string(log_path).unwrap();
        assert!(content.contains("im_turn_panic"), "got: {content}");
        assert!(content.contains("c_panic"), "got: {content}");
        assert!(content.contains("\"error\""), "got: {content}");
    }

    // ─── 2026-09-05 review:空文本拦截 / 合成 id 跳 dedup / 建映射即
    // flush / Start 失败兜底 ─────────────────────────────────────────

    /// 空文本拦截(任务 7):@机器人 剥完只剩空白(parse 层已剥)的消息
    /// 不起 LLM 回合、不建会话映射,回复一条引导文本(per-chat 冷却,
    /// 第二条同 chat 空消息不再提示)。
    #[tokio::test]
    async fn empty_text_is_intercepted_with_hint_and_no_turn() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let cfg = test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned());
        // 冷却门是进程级静态表:用独立 chat_id 防与其它用例互踩。
        let msg = InboundMessage {
            kind: super::super::ChannelKind::Feishu,
            chat_id: "ou_empty_case".into(),
            msg_id: "m-empty-1".into(),
            text: "   ".into(),
            sender: "ou_test_sender".into(),
        };
        handle_inbound(
            msg.clone(),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg.clone(),
            scripted_factory(vec![]), // 若误入 turn 会 panic(脚本为空)
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 引导文本经 push_text 发出(zh locale)。
        let pushes = transport.push_snapshot();
        assert_eq!(pushes.len(), 1, "空文本应回复一条引导: {pushes:?}");
        assert_eq!(pushes[0].0, "ou_empty_case");
        assert!(
            pushes[0].1.contains("有什么可以帮你"),
            "引导文案: {}",
            pushes[0].1
        );
        // 不起回合:无任何 send_update(Start / Finish 等)。
        assert!(
            transport.snapshot().is_empty(),
            "空文本不得起 LLM 回合: {:?}",
            transport.snapshot()
        );
        // 不建会话映射(空消息不污染会话)。
        let key = session_key(super::super::ChannelKind::Feishu, "ou_empty_case");
        assert!(env.sessions.lock().await.get(&key).is_none());

        // 冷却:同 chat 第二条空消息(不同 msg_id)不再提示。
        let msg2 = InboundMessage {
            msg_id: "m-empty-2".into(),
            ..msg
        };
        handle_inbound(
            msg2,
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            cfg,
            scripted_factory(vec![]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            transport.push_snapshot().len(),
            1,
            "冷却窗口内同 chat 不再提示"
        );
    }

    /// 合成 msg_id 跳过 dedup(任务 16):grant-resume-* /
    /// interaction-host-* 前缀的 id 天然唯一,不占窗口名额 —— 同 id
    /// 重复到达也照常起回合(它们每次新生成,重复只可能是测试构造)。
    #[tokio::test]
    async fn synthetic_msg_ids_bypass_dedup() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let factory = {
            let responses = vec![
                vec![text("m1", "答一"), finish("m1")],
                vec![text("m2", "答二"), finish("m2")],
            ];
            let client: Arc<dyn LLMClient> = Arc::new(ScriptedLlmClient::new(responses));
            Arc::new(move |_cfg: &TurnConfig| client.clone()) as ClientFactory
        };
        // 两条消息用**同一个**合成 id:平台 id 会被判重,合成 id 不会。
        // #12 修复保留了初始 abort_rx，连续背靠背投递时第二条会正确抢占尚未落地的第一条
        // host 回合（lazy_start 下未发 delta 即中止不会发 Start），因此先等第一条起跑再发
        // 同合成 id 的第二条，验证去重不会拦截重复合成 msg_id。
        for (idx, q) in ["第一问", "第二问"].into_iter().enumerate() {
            let msg = InboundMessage {
                kind: super::super::ChannelKind::Feishu,
                chat_id: "ou_test".into(),
                msg_id: "grant-resume-same".into(),
                text: q.into(),
                sender: "ou_test_sender".into(),
            };
            handle_inbound(
                msg,
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
                factory.clone(),
                transport.clone(),
                None,
            )
            .await
            .unwrap();
            let want_starts = idx + 1;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let starts = transport
                    .snapshot()
                    .iter()
                    .filter(|(_, t)| matches!(t.update, OutboundUpdate::Start))
                    .count();
                if starts >= want_starts {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "合成 msg_id 重复到达不得被判重拦下(应起第 {want_starts} 个回合): {:?}",
                    transport.snapshot()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    /// 建映射即 flush(任务 17):handle_inbound 新建映射后,sessions.json
    /// 在回合返回后不久即落盘(不等 30s 周期 flush,崩溃窗口压到最小)。
    #[tokio::test]
    async fn session_mapping_flushes_promptly_after_create() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let path = env._dir.path().join("sessions.json");
        assert!(!path.exists());
        handle_inbound(
            inbound_msg("msg-flush", "触发建映射"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m1", "答"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        // flush 是 spawn 出去的异步任务:轮询等文件出现。
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now() < deadline, "建映射后必须尽快落盘");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("feishu:ou_test"),
            "落盘内容含映射: {content}"
        );
    }

    /// Start 直发失败兜底(任务 20):Start 失败必须经 push_text 补发
    /// 一条错误提示 + 落 warn 级 app_log;回合照常跑完(LLM 不受
    /// 出站故障影响)。
    // HOME_ENV_LOCK 跨 await 持有是刻意的:串行化 process-global 的
    // set_var(HOME 重定向),防并行测试互踩。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn start_failure_falls_back_to_push_text_and_logs() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();
        let env = setup_env().await;

        /// Start 必失败、其余照常记录的 transport。
        #[derive(Default)]
        struct StartFailTransport {
            inner: FakeTransport,
        }
        #[async_trait]
        impl ChannelTransport for StartFailTransport {
            async fn send_update(
                &self,
                chat_id: &str,
                update: &TaggedUpdate,
            ) -> Result<(), String> {
                if matches!(update.update, OutboundUpdate::Start) {
                    return Err("mock 卡片创建失败".into());
                }
                self.inner.send_update(chat_id, update).await
            }
            async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
                self.inner.push_text(chat_id, text).await
            }
        }
        let transport = Arc::new(StartFailTransport::default());

        handle_inbound(
            inbound_msg("msg-start-fail", "你好"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m1", "答"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        // 回合照常收尾(Finish 经 writer 送达 —— FakeTransport 无代次
        // 守卫,记录即可;真实 transport 的守卫行为由 feishu.rs 测试锁)。
        let deadline = Instant::now() + Duration::from_secs(10);
        while transport.inner.snapshot().is_empty() {
            assert!(Instant::now() < deadline, "回合应继续推进");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // 补发提示:恰好一条,含「初始化失败」语义。
        let pushes = transport.inner.push_snapshot();
        assert_eq!(pushes.len(), 1, "Start 失败必须补发一条: {pushes:?}");
        assert!(
            pushes[0].1.contains("初始化失败"),
            "补发文案: {}",
            pushes[0].1
        );
        // warn 级 app_log 留痕。
        assert!(
            home.app_log_content().contains("im_start_failed"),
            "Start 失败必须落 app_log"
        );
    }

    // ─── 2026-09-29 复审 #1/#3:host 合成回合惰性 Start + must_reply ──────

    /// 合成 host 回合(interaction-host-*)确认静默 → 零出站消息
    /// (LazyStartTransport:Start 推迟到首个需要卡片的更新;空 Finish
    /// 在卡片从未建立时丢弃)。同时锁定复审 #3:IM 合成回合
    /// must_reply=true —— 首次静默触发一次纠偏 nudge 重试(第二请求
    /// 末尾是 nudge),重试仍静默则接受。
    // HOME_ENV_LOCK 跨 await 持有是刻意的(串行化 process-global 的
    // HOME 重定向):2026-09-29 复审第二轮 #5 起,接受静默路径会落
    // warn 级 app_log(写真实 ~/.kaya/logs),必须重定向隔离。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn synthetic_host_silent_turn_sends_zero_outbound() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![text("m1", "[silent]"), finish("m1")],
            vec![text("m2", "[silent]"), finish("m2")],
        ]));
        let factory: ClientFactory = {
            let c = client.clone();
            Arc::new(move |_cfg: &TurnConfig| c.clone())
        };
        handle_inbound(
            inbound_msg("interaction-host-test1", "[host] 等待确认通知"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            factory,
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        // 完成标志:第二请求已发出(must_reply 纠偏重试)且第二条
        // [silent] assistant 已落盘。host 回合零出站,wait_for_finishes
        // 等不到终态,只能以会话持久化为落定锚点。
        let conv_id = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if client.take_requests().len() >= 2 {
                    let metas = env.conversations.list().await;
                    if !metas.is_empty() {
                        let msgs = env.conversations.messages(&metas[0].id).await;
                        let silents = msgs
                            .iter()
                            .filter(|m| {
                                m.role == crate::llm::types::Role::Assistant
                                    && m.content == "[silent]"
                            })
                            .count();
                        if silents >= 2 {
                            break metas[0].id.clone();
                        }
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "must_reply 纠偏重试未发生或第二静默未落盘: reqs={} records={:?}",
                    client.take_requests().len(),
                    transport.snapshot()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        // nudge 落在第二请求末尾(test_cfg locale=ZhCn → 中文 nudge)。
        let reqs = client.take_requests();
        let last = reqs[1].messages.last().expect("第二请求必有 nudge");
        assert!(
            last.content.contains("不要只回复 [silent]"),
            "第二请求末尾必须是纠偏 nudge: {}",
            last.content
        );
        // 给 writer 一个排空窗口后断言零出站(LazyStartTransport 全程
        // 未补发 Start,空 Finish 被丢弃)。
        let _ = conv_id;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            transport.snapshot().is_empty(),
            "静默 host 回合不得有任何出站更新: {:?}",
            transport.snapshot()
        );
        assert!(
            transport.push_snapshot().is_empty(),
            "静默 host 回合不得有任何 push_text: {:?}",
            transport.push_snapshot()
        );
    }

    /// 合成 host 回合有可见内容:首个 Delta 触发惰性 Start(同代次),
    /// 顺序 Start → Delta… → Finish,与真实用户回合的出站形态一致。
    #[tokio::test]
    async fn synthetic_host_turn_with_text_lazy_starts_then_streams() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        handle_inbound(
            inbound_msg("interaction-host-test2", "[host] 状态汇报"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m1", "有变化:审批卡已回答"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        let records = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        let kinds: Vec<&str> = records
            .iter()
            .map(|(_, t)| match &t.update {
                OutboundUpdate::Start => "start",
                OutboundUpdate::Delta(_) => "delta",
                OutboundUpdate::Finish(_) => "finish",
                other => panic!("意外更新: {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds.first(),
            Some(&"start"),
            "首个出站更新必须是惰性补发的 Start: {kinds:?}"
        );
        assert_eq!(kinds.last(), Some(&"finish"));
        assert!(kinds.contains(&"delta"), "正文增量必须出站: {kinds:?}");
        // 惰性 Start 与后续更新同代次。
        let gens: std::collections::HashSet<u64> =
            records.iter().map(|(_, t)| t.generation).collect();
        assert_eq!(gens.len(), 1, "同 turn 全部更新必须同代次: {gens:?}");
        // 全文拼接正确(经节流合并,可能多条 Delta)。
        let body: String = records
            .iter()
            .filter_map(|(_, t)| match &t.update {
                OutboundUpdate::Delta(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(body, "有变化:审批卡已回答");
        // P2-②:host 合成回合落盘的用户消息必须带结构性 host- 前缀 id
        let metas = env.conversations.list().await;
        assert_eq!(metas.len(), 1);
        let msgs = env.conversations.messages(&metas[0].id).await;
        let user = msgs
            .iter()
            .find(|m| m.role == crate::llm::types::Role::User)
            .expect("用户消息必已落盘");
        assert!(
            user.id.starts_with("host-"),
            "host 合成回合用户消息必须是 host- 前缀 id: {}",
            user.id
        );
    }

    /// 真实用户消息回合维持 upfront Start 不变(复审 #1 的对照组:
    /// 非合成 msg_id → 非 host 回合,不包 LazyStartTransport)。
    #[tokio::test]
    async fn real_user_turn_keeps_upfront_start() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        handle_inbound(
            inbound_msg("om_real_user_1", "你好"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            scripted_factory(vec![vec![text("m1", "你好"), finish("m1")]]),
            transport.clone(),
            None,
        )
        .await
        .unwrap();
        let records = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
        assert!(
            matches!(
                records.first().map(|(_, t)| &t.update),
                Some(OutboundUpdate::Start)
            ),
            "真实用户回合必须 upfront Start: {:?}",
            records
        );
        // P2-② 对照组:真实用户消息维持 m_ 前缀(不进 host 剔除口径)。
        let metas = env.conversations.list().await;
        assert_eq!(metas.len(), 1);
        let msgs = env.conversations.messages(&metas[0].id).await;
        let user = msgs
            .iter()
            .find(|m| m.role == crate::llm::types::Role::User)
            .expect("用户消息必已落盘");
        assert!(
            user.id.starts_with("m_"),
            "真实用户消息必须维持 m_ 前缀 id: {}",
            user.id
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn early_abort_before_run_im_turn_starts_retains_true_and_skips_llm_request() {
        let env = setup_env().await;
        let transport = FakeTransport::new();
        let client = Arc::new(ScriptedLlmClient::new(vec![vec![
            text("m1", "must not run"),
            finish("m1"),
        ]]));
        let client_for_factory: Arc<dyn LLMClient> = client.clone();
        let factory: ClientFactory = Arc::new(move |_cfg: &TurnConfig| client_for_factory.clone());

        // 预先在共享会话里放入一条 Project A 消息，验证 IM handle_inbound 在 append_message
        // 之前冻结旧消息并把 IM 消息标为 Unbound。
        let conv_id = env.conversations.create().await;
        let proj_a = crate::memory::types::MemoryScope::Project("/repo/desktop_a".into());
        env.conversations
            .set_memory_scope(&conv_id, Some(proj_a.clone()))
            .await;
        env.conversations
            .append_message(
                &conv_id,
                crate::llm::types::Message {
                    turn_identity: None,
                    images: vec![],
                    id: "m_desktop_a".into(),
                    role: crate::llm::types::Role::User,
                    content: "desktop question in project A".into(),
                    reasoning: None,
                    tool_calls: None,
                    tool_call_id: None,
                    created_at: 1,
                },
            )
            .await;
        env.sessions.lock().await.put(
            &session_key(ChannelKind::Feishu, "ou_test"),
            conv_id.clone(),
        );

        handle_inbound(
            inbound_msg("msg-early-abort", "hello from IM"),
            env.sessions.clone(),
            env.conversations.clone(),
            env.dedup.clone(),
            env.abort_flags.clone(),
            test_cfg(env._dir.path().join(".kaya").to_string_lossy().into_owned()),
            factory,
            transport.clone(),
            None,
        )
        .await
        .unwrap();

        // 在 current_thread 下 spawned `run_im_turn` 尚未被 poll：立刻触发 abort，
        // 必须保留 `true`（不因 receiver=0 丢失）。
        {
            let flags = env.abort_flags.lock().await;
            let sender = flags.get(&conv_id).expect("abort flag must be registered");
            // 即使外部仍用 send(true)，因初始 abort_rx 未提前 drop 也必须成功；send_replace 同样置 true。
            assert!(
                sender.send(true).is_ok(),
                "initial abort_rx must stay alive before run_im_turn starts"
            );
            assert!(*sender.borrow(), "abort flag must retain true");
        }

        let records = wait_for_finishes(&transport, 1, Duration::from_secs(5)).await;
        assert!(
            records
                .iter()
                .any(|(_, t)| matches!(t.update, OutboundUpdate::Interrupted(_))),
            "early aborted IM turn must finish as Interrupted, got: {records:?}"
        );
        assert!(
            client.take_requests().is_empty(),
            "early aborted IM turn must not send any LLM request"
        );

        let conv = env.conversations.get(&conv_id).await.unwrap();
        assert_eq!(conv.scope_for_message("m_desktop_a"), Some(&proj_a));
        let im_msg = conv
            .messages
            .iter()
            .find(|m| m.content == "hello from IM")
            .expect("IM user message must exist");
        assert_eq!(
            conv.scope_for_message(&im_msg.id),
            Some(&crate::memory::types::MemoryScope::Unbound)
        );
    }

    type GrantDecisionRecord = (String, String, String, String, String, bool);

    struct StubInboundRemoteBridge {
        entry: crate::remote::peer_agent_access::RemoteAgentEntry,
        write_outcome: crate::remote::peer_agent_access::RemoteWriteOutcome,
        recorded_origin:
            std::sync::Mutex<Option<crate::remote::peer_agent_access::RemoteGrantOrigin>>,
        recorded_grant_decisions: std::sync::Mutex<Vec<GrantDecisionRecord>>,
    }

    impl StubInboundRemoteBridge {
        fn new(
            entry: crate::remote::peer_agent_access::RemoteAgentEntry,
            write_outcome: crate::remote::peer_agent_access::RemoteWriteOutcome,
        ) -> Self {
            Self {
                entry,
                write_outcome,
                recorded_origin: std::sync::Mutex::new(None),
                recorded_grant_decisions: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl crate::remote::peer_agent_access::RemoteAgentBridge for StubInboundRemoteBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            vec![self.entry.clone()]
        }
        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            if self.entry.pane_id == pane_id && device_id.is_none_or(|d| self.entry.device_id == d)
            {
                crate::remote::peer_agent_access::TargetResolution::Remote(Box::new(
                    self.entry.clone(),
                ))
            } else {
                crate::remote::peer_agent_access::TargetResolution::NotFound
            }
        }
        async fn read_screen(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "remote screen output".into(),
                truncated: false,
            })
        }
        async fn read_report(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Ok(crate::remote::peer_agent_access::RemoteReadOutput {
                text: "remote report output".into(),
                truncated: false,
            })
        }
        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteWriteOutcome,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            *self.recorded_origin.lock().unwrap() = Some(input.origin);
            Ok(self.write_outcome.clone())
        }
        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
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
            self.recorded_grant_decisions.lock().unwrap().push((
                device_id.to_owned(),
                grant_id.to_owned(),
                pane_id.to_owned(),
                agent_id.to_owned(),
                generation.to_owned(),
                approved,
            ));
            Ok(())
        }
    }

    #[tokio::test]
    async fn remote_bridge_injected_for_im_channels_and_disabled_for_spa_remote() {
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(StubInboundRemoteBridge::new(
            crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "r-pane".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: crate::agents::state_registry::AgentRunState::Busy,
                access_mode: crate::remote::peer_protocol::PeerAccessMode::Control,
                excerpt: "running".into(),
                cwd: Some("/srv/app".into()),
                project: None,
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
                updated_at_ms: 0,
            },
            crate::remote::peer_agent_access::RemoteWriteOutcome::Ok {
                duplicate_warning: None,
            },
        ));
        let cfg = TurnConfig {
            scrub_level: ScrubLevel::Strict,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agent_registry: Some(crate::agents::state_registry::new_agent_state_registry()),
            situation_fingerprints: Some(
                crate::llm::agent_situation::new_situation_fingerprint_store(),
            ),
            remote_bridge: Some(bridge.clone()),
            ..test_cfg("/tmp/kaya-test-root".into())
        };

        // Feishu 态势包含远程节点;ChannelKind::Remote (SPA) 保持单跳不包含远程节点
        let feishu_prompt = situation_text_for(&cfg, "conv-feishu", "hello", ChannelKind::Feishu);
        assert!(feishu_prompt.contains("Node B") && feishu_prompt.contains("r-pane"));
        let spa_prompt = situation_text_for(&cfg, "conv-spa", "hello", ChannelKind::Remote);
        assert_eq!(spa_prompt, "hello");

        let sink: Arc<dyn crate::llm::agent_events::LlmEventSink> =
            Arc::new(crate::llm::agent_events::RecordingSink::new());
        let reg = build_im_tools_with_remote(
            &cfg,
            Arc::new(Mutex::new(ScrubLevel::Strict)),
            "conv-feishu",
            sink.clone(),
            true,
            Some(
                crate::remote::peer_agent_access::RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-feishu".into(),
                    chat_id: "oc_1".into(),
                },
            ),
        );
        let (_, abort_rx) = watch::channel(false);
        let state_out = reg
            .get("agent_state")
            .unwrap()
            .execute(serde_json::json!({}), abort_rx.clone(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(state_out.output.contains("r-pane"));
        let read_out = reg
            .get("terminal_read")
            .unwrap()
            .execute(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b}),
                abort_rx.clone(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(read_out.output.contains("remote screen output"));
        let write_out = reg
            .get("terminal_write")
            .unwrap()
            .execute(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b, "text": "ok\n"}),
                abort_rx,
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(write_out.output.contains("Node B"));
        assert!(matches!(
            *bridge.recorded_origin.lock().unwrap(),
            Some(crate::remote::peer_agent_access::RemoteGrantOrigin::Feishu {
                ref conversation_id,
                ref chat_id,
            }) if conversation_id == "conv-feishu" && chat_id == "oc_1"
        ));

        // SPA (allow_remote = false) 不注入远程能力
        let spa_reg = build_im_tools_with_remote(
            &cfg,
            Arc::new(Mutex::new(ScrubLevel::Strict)),
            "conv-spa",
            sink,
            false,
            None,
        );
        let (_, abort_rx) = watch::channel(false);
        let spa_read = spa_reg
            .get("terminal_read")
            .unwrap()
            .execute(
                serde_json::json!({"tab_id": "r-pane"}),
                abort_rx,
                Locale::ZhCn,
            )
            .await;
        assert!(spa_read.is_err());
    }

    #[tokio::test]
    async fn remote_need_grant_supported_on_feishu_and_rejected_on_slack_and_wecom() {
        use crate::llm::tool_registry::{DeniedStage, ToolError};
        use crate::remote::peer_agent_access::{
            RemoteAgentEntry, RemoteGrantOrigin, RemoteWriteOutcome,
        };
        use crate::remote::peer_protocol::PeerAccessMode;

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let need_grant = RemoteWriteOutcome::NeedGrant {
            grant_id: "grant-im-1".into(),
            device_id: dev_b.into(),
            device_name: "Node B".into(),
            pane_id: "r-pane".into(),
            agent_id: "claude-code".into(),
            generation: "gen-1".into(),
            preview: "pytest".into(),
        };
        let make_bridge = |outcome| {
            Arc::new(StubInboundRemoteBridge::new(
                RemoteAgentEntry {
                    device_id: dev_b.into(),
                    device_name: "Node B".into(),
                    pane_id: "r-pane".into(),
                    agent_id: "claude-code".into(),
                    generation: "gen-1".into(),
                    state: crate::agents::state_registry::AgentRunState::Busy,
                    access_mode: PeerAccessMode::Control,
                    excerpt: "running".into(),
                    cwd: Some("/srv/app".into()),
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    instance_number: Some(1),
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                    updated_at_ms: 0,
                },
                outcome,
            ))
        };

        // 1. 飞书支持跨机授权卡闭环：传入 RemoteGrantOrigin::Feishu，NeedGrant 发出带远端字段的授权卡
        let feishu_bridge = make_bridge(need_grant.clone());
        let cfg_feishu = TurnConfig {
            scrub_level: ScrubLevel::Strict,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agent_registry: Some(crate::agents::state_registry::new_agent_state_registry()),
            situation_fingerprints: Some(
                crate::llm::agent_situation::new_situation_fingerprint_store(),
            ),
            remote_bridge: Some(feishu_bridge.clone()),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let (tx_feishu, mut rx_feishu) = tokio::sync::mpsc::unbounded_channel();
        let feishu_channel_sink =
            ChannelEventSink::with_tab_titles(tx_feishu, cfg_feishu.tab_titles.clone());
        let feishu_reg = build_im_tools_with_remote(
            &cfg_feishu,
            Arc::new(Mutex::new(ScrubLevel::Strict)),
            "feishu:oc_1",
            feishu_channel_sink,
            true,
            Some(RemoteGrantOrigin::Feishu {
                conversation_id: "feishu:oc_1".into(),
                chat_id: "oc_1".into(),
            }),
        );
        let (_, abort_rx) = watch::channel(false);
        let ok = feishu_reg
            .get("terminal_write")
            .unwrap()
            .execute(
                serde_json::json!({"tab_id": "r-pane", "device_id": dev_b, "text": "pytest\n"}),
                abort_rx,
                Locale::ZhCn,
            )
            .await
            .expect("Feishu NeedGrant should succeed with grant card");
        assert_eq!(
            ok.metadata.unwrap()["grantRequested"],
            serde_json::json!(true)
        );
        let mut feishu_saw_card = false;
        while let Ok(tagged) = rx_feishu.try_recv() {
            if matches!(tagged.update, OutboundUpdate::GrantRequest { .. }) {
                feishu_saw_card = true;
            }
        }
        assert!(feishu_saw_card, "飞书必须发出跨机授权卡片");

        // 2. Slack / 企微等不支持续跑闭环的渠道：remote_origin = None 且使用 NonFeishuRemoteGrantFilterSink
        //    NeedGrant 必须干净拒绝并指引桌面端/飞书审批，绝不能发出死授权卡片
        for kind in [ChannelKind::Slack, ChannelKind::Wecom] {
            let im_bridge = make_bridge(need_grant.clone());
            let cfg_im = TurnConfig {
                scrub_level: ScrubLevel::Strict,
                coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                agent_registry: Some(crate::agents::state_registry::new_agent_state_registry()),
                situation_fingerprints: Some(
                    crate::llm::agent_situation::new_situation_fingerprint_store(),
                ),
                remote_bridge: Some(im_bridge.clone()),
                ..test_cfg("/tmp/kaya-test-root".into())
            };
            let (tx_im, mut rx_im) = tokio::sync::mpsc::unbounded_channel();
            let filtered_sink: Arc<dyn LlmEventSink> = Arc::new(NonFeishuRemoteGrantFilterSink {
                inner: ChannelEventSink::with_tab_titles(tx_im, cfg_im.tab_titles.clone()),
            });
            let remote_origin = (kind == ChannelKind::Feishu).then(|| RemoteGrantOrigin::Feishu {
                conversation_id: "im:1".into(),
                chat_id: "1".into(),
            });
            assert!(remote_origin.is_none());
            let im_reg = build_im_tools_with_remote(
                &cfg_im,
                Arc::new(Mutex::new(ScrubLevel::Strict)),
                "slack:C1",
                filtered_sink.clone(),
                true,
                remote_origin,
            );
            let (_, abort_rx) = watch::channel(false);
            let err = im_reg
                .get("terminal_write")
                .unwrap()
                .execute(
                    serde_json::json!({"tab_id": "r-pane", "device_id": dev_b, "text": "pytest\n"}),
                    abort_rx,
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    ToolError::Denied {
                        stage: DeniedStage::Safety,
                        ref reason,
                    } if reason.contains("desktop app") && reason.contains("Feishu")
                ),
                "{kind:?} should deny cleanly directing to desktop/Feishu, got {err:?}"
            );
            assert_eq!(
                *im_bridge.recorded_grant_decisions.lock().unwrap(),
                vec![(
                    dev_b.to_string(),
                    "grant-im-1".to_string(),
                    "r-pane".to_string(),
                    "claude-code".to_string(),
                    "gen-1".to_string(),
                    false,
                )],
                "{kind:?} 拒绝 NeedGrant 时必须同步向 B 端取消孤儿授权"
            );

            // 纵深防御：即使有人直接向 NonFeishuRemoteGrantFilterSink 发射远端 Grant 事件也被拦掉
            filtered_sink.emit(LlmEvent::TuiControlGrantRequested {
                conversation_id: "slack:C1".into(),
                tab_id: "r-pane".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                ts: 1,
                grant_id: Some("grant-leak".into()),
                device_id: Some(dev_b.into()),
                device_name: Some("Node B".into()),
                generation: Some("gen-1".into()),
                preview: Some("pytest".into()),
            });
            let mut saw_remote_card = false;
            while let Ok(tagged) = rx_im.try_recv() {
                if matches!(tagged.update, OutboundUpdate::GrantRequest { .. }) {
                    saw_remote_card = true;
                }
            }
            assert!(!saw_remote_card, "{kind:?} 绝不能发出跨机死授权卡");

            // 本机授权请求仍正常透传
            filtered_sink.emit(LlmEvent::TuiControlGrantRequested {
                conversation_id: "slack:C1".into(),
                tab_id: "local-pane".into(),
                agent_id: "claude-code".into(),
                pid: 42,
                ts: 2,
                grant_id: None,
                device_id: None,
                device_name: None,
                generation: None,
                preview: None,
            });
            let mut saw_local_card = false;
            while let Ok(tagged) = rx_im.try_recv() {
                if matches!(tagged.update, OutboundUpdate::GrantRequest { .. }) {
                    saw_local_card = true;
                }
            }
            assert!(saw_local_card, "{kind:?} 本机授权卡仍需正常发出");
        }
    }

    #[test]
    fn situation_text_for_scrubs_remote_fields_at_cfg_scrub_level() {
        use crate::remote::peer_agent_access::RemoteAgentEntry;
        use crate::remote::peer_protocol::PeerAccessMode;

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let api_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        let base_min = crate::llm::scrub::scrub_text(email, ScrubLevel::Minimal);
        assert!(!base_min.had_redactions);
        let base_strict = crate::llm::scrub::scrub_text(email, ScrubLevel::Strict);
        assert!(base_strict.text.contains("[REDACTED:email]"));

        let bridge = Arc::new(StubInboundRemoteBridge::new(
            RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: format!("Node B {email}"),
                pane_id: "r-pane".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: crate::agents::state_registry::AgentRunState::Busy,
                access_mode: PeerAccessMode::Control,
                excerpt: format!("KEY={api_secret} user={email}"),
                cwd: Some("/srv/app".into()),
                project: None,
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
                updated_at_ms: 0,
            },
            crate::remote::peer_agent_access::RemoteWriteOutcome::Ok {
                duplicate_warning: None,
            },
        ));

        let cfg_min = TurnConfig {
            scrub_level: ScrubLevel::Minimal,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agent_registry: Some(crate::agents::state_registry::new_agent_state_registry()),
            situation_fingerprints: Some(
                crate::llm::agent_situation::new_situation_fingerprint_store(),
            ),
            remote_bridge: Some(bridge.clone()),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let prompt_min = situation_text_for(&cfg_min, "conv-min", "status", ChannelKind::Slack);
        assert!(!prompt_min.contains(api_secret), "{prompt_min}");
        assert!(prompt_min.contains(email), "{prompt_min}");

        let cfg_strict = TurnConfig {
            scrub_level: ScrubLevel::Strict,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            agent_registry: Some(crate::agents::state_registry::new_agent_state_registry()),
            situation_fingerprints: Some(
                crate::llm::agent_situation::new_situation_fingerprint_store(),
            ),
            remote_bridge: Some(bridge),
            ..test_cfg("/tmp/kaya-test-root".into())
        };
        let prompt_strict =
            situation_text_for(&cfg_strict, "conv-strict", "status", ChannelKind::Slack);
        assert!(!prompt_strict.contains(api_secret), "{prompt_strict}");
        assert!(!prompt_strict.contains("sk-ant-api03"), "{prompt_strict}");
        assert!(!prompt_strict.contains(email), "{prompt_strict}");
        assert!(
            prompt_strict.contains("[REDACTED:anthropic-key]"),
            "{prompt_strict}"
        );
        assert!(
            prompt_strict.contains("[REDACTED:email]"),
            "{prompt_strict}"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn inbound_revocation_gate_blocks_session_append_abort_hijack_and_turn_spawn() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let _home = TestHomeGuard::new();

        // 1) 入口已撤销：零 dedup 污染、零会话、零消息、零 turn
        {
            let env = setup_env().await;
            let (tx, rx) = watch::channel(true);
            let gate = InboundRevocationGate::new(rx, Some(Arc::new(FastMutex::new(tx))), None);
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();
            let res = handle_inbound(
                inbound_msg("msg-early", "hello"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                scripted_factory(vec![]),
                transport.clone(),
                None,
            )
            .await;
            assert_eq!(res.unwrap_err(), "remote_shutdown");
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.conversations.list().await.is_empty());
            assert!(env.abort_flags.lock().await.is_empty());
            assert!(
                env.dedup.lock().await.insert_new("msg-early"),
                "入口早退不得污染 dedup 窗口"
            );
        }

        // 2) 在 sessions.lock() 等待期间撤销：create_if 不得留孤儿会话或映射
        {
            let env = setup_env().await;
            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            let gate = InboundRevocationGate::new(rx, Some(shutdown_gate.clone()), None);
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            let sess_guard = env.sessions.lock().await;
            let sessions_c = env.sessions.clone();
            let convs_c = env.conversations.clone();
            let dedup_c = env.dedup.clone();
            let aborts_c = env.abort_flags.clone();
            let task = tokio::spawn(async move {
                handle_inbound(
                    inbound_msg("msg-sess", "hello"),
                    sessions_c,
                    convs_c,
                    dedup_c,
                    aborts_c,
                    cfg,
                    scripted_factory(vec![]),
                    transport,
                    None,
                )
                .await
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            shutdown_gate.lock().send(true).unwrap();
            drop(sess_guard);

            assert_eq!(task.await.unwrap().unwrap_err(), "remote_shutdown");
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.conversations.list().await.is_empty());
        }

        // 3) append_message_if 入口撤销后不追加消息、不抢 abort_flags。
        {
            let env = setup_env().await;
            let key = session_key(ChannelKind::Feishu, "chat-1");
            env.sessions.lock().await.put(&key, "conv-append".into());
            let (prev_tx, prev_rx) = watch::channel(false);
            let prev_tx = Arc::new(prev_tx);
            env.abort_flags
                .lock()
                .await
                .insert("conv-append".into(), prev_tx.clone());

            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            // 入口(1)、dedup 提交(2)、sessions 内(3)、步骤 4 前(4) 放行，第 5 次在 append_message_with_guard 的 lock_if_live 翻 false
            let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let checks_c = checks.clone();
            let gate = InboundRevocationGate::new(
                rx,
                Some(shutdown_gate),
                Some(Arc::new(move || {
                    checks_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 4
                })),
            );
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            let res = handle_inbound(
                inbound_msg("msg-append", "hello world"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                scripted_factory(vec![]),
                transport.clone(),
                None,
            )
            .await;
            assert_eq!(res.unwrap_err(), "remote_shutdown");
            assert!(
                env.conversations.messages("conv-append").await.is_empty(),
                "append_message_if 拦截后不得追加任何消息"
            );
            assert!(
                !*prev_rx.borrow(),
                "append_message_if 拦截后不得 signal 既有 prev abort sender"
            );
            assert!(Arc::ptr_eq(
                env.abort_flags.lock().await.get("conv-append").unwrap(),
                &prev_tx
            ));
            assert!(transport.snapshot().is_empty());
        }

        // 4) 等待 abort_flags.lock() 期间撤销，不影响原任务、不启动新回合。
        {
            let env = setup_env().await;
            let key = session_key(ChannelKind::Feishu, "chat-1");
            env.sessions.lock().await.put(&key, "conv-abort".into());
            let (prev_tx, prev_rx) = watch::channel(false);
            let prev_tx = Arc::new(prev_tx);
            env.abort_flags
                .lock()
                .await
                .insert("conv-abort".into(), prev_tx.clone());

            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            let gate = InboundRevocationGate::new(rx, Some(shutdown_gate.clone()), None);
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            let abort_guard = env.abort_flags.lock().await;
            let sessions_c = env.sessions.clone();
            let convs_c = env.conversations.clone();
            let dedup_c = env.dedup.clone();
            let aborts_c = env.abort_flags.clone();
            let transport_c = transport.clone();
            let task = tokio::spawn(async move {
                handle_inbound(
                    inbound_msg("msg-abort", "do not hijack"),
                    sessions_c,
                    convs_c,
                    dedup_c,
                    aborts_c,
                    cfg,
                    scripted_factory(vec![]),
                    transport_c,
                    None,
                )
                .await
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            shutdown_gate.lock().send(true).unwrap();
            drop(abort_guard);

            assert_eq!(task.await.unwrap().unwrap_err(), "remote_shutdown");
            assert!(
                !*prev_rx.borrow(),
                "撤销后不得 signal 既有在途 turn 的 prev abort sender"
            );
            assert!(
                Arc::ptr_eq(
                    env.abort_flags.lock().await.get("conv-abort").unwrap(),
                    &prev_tx
                ),
                "撤销后不得劫持覆盖 abort_flags"
            );
            assert!(transport.snapshot().is_empty());
        }

        // 5) 在途回合撤销后立即中止。
        {
            struct BlockingLlmClient {
                started: Arc<tokio::sync::Notify>,
            }
            #[async_trait]
            impl LLMClient for BlockingLlmClient {
                async fn stream_chat(
                    &self,
                    _req: ChatRequest,
                    _abort_rx: watch::Receiver<bool>,
                ) -> Result<
                    std::pin::Pin<
                        Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                    >,
                    LlmError,
                > {
                    self.started.notify_one();
                    Ok(Box::pin(futures::stream::pending()))
                }
            }

            let env = setup_env().await;
            let key = session_key(ChannelKind::Feishu, "chat-1");
            env.sessions.lock().await.put(&key, "conv-inflight".into());

            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            let gate = InboundRevocationGate::new(rx, Some(shutdown_gate.clone()), None);
            let root = env._dir.path().join(".kaya");
            seed_native_memory(&root);
            let mut cfg = test_cfg(root.to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();
            let started = Arc::new(tokio::sync::Notify::new());
            let client: Arc<dyn LLMClient> = Arc::new(BlockingLlmClient {
                started: started.clone(),
            });
            let clients: ClientFactory = Arc::new(move |_cfg: &TurnConfig| client.clone());

            handle_inbound(
                inbound_msg("msg-inline", "顺便记住我喜欢 rust，帮我看下当前状态"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                clients,
                transport.clone(),
                None,
            )
            .await
            .unwrap();

            started.notified().await;
            shutdown_gate.lock().send(true).unwrap();

            // 等 abort_flags 释放（run_chat_loop 被 watcher 立刻中止退出）
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if env.abort_flags.lock().await.is_empty() {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "revocation watcher must abort in-flight turn"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(contributions(&root).is_empty());
        }
    }

    #[tokio::test]
    async fn inbound_revocation_protects_dedup_and_holds_shutdown_gate_across_conv_create_and_append(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1) 在等待 dedup.lock().await 期间撤销：返回 remote_shutdown 且零 dedup 污染、零会话/消息
        {
            let env = setup_env().await;
            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            let gate = InboundRevocationGate::new(rx, Some(shutdown_gate.clone()), None);
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            let dedup_guard = env.dedup.lock().await;
            let sessions_c = env.sessions.clone();
            let convs_c = env.conversations.clone();
            let dedup_c = env.dedup.clone();
            let aborts_c = env.abort_flags.clone();
            let task = tokio::spawn(async move {
                handle_inbound(
                    inbound_msg("msg-dedup-blocked", "hello"),
                    sessions_c,
                    convs_c,
                    dedup_c,
                    aborts_c,
                    cfg,
                    scripted_factory(vec![]),
                    transport,
                    None,
                )
                .await
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            shutdown_gate.lock().send(true).unwrap();
            drop(dedup_guard);

            assert_eq!(task.await.unwrap().unwrap_err(), "remote_shutdown");
            assert!(
                env.dedup.lock().await.insert_new("msg-dedup-blocked"),
                "等待 dedup 期间撤销不得污染 dedup 窗口"
            );
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.conversations.list().await.is_empty());
        }

        // 2) 入口放行后、dedup 提交前翻转为失活：返回 remote_shutdown 且零 dedup 污染
        {
            let env = setup_env().await;
            let (_tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(_tx));
            let checks = Arc::new(AtomicUsize::new(0));
            let checks_c = checks.clone();
            let gate = InboundRevocationGate::new(
                rx,
                Some(shutdown_gate),
                Some(Arc::new(move || {
                    checks_c.fetch_add(1, Ordering::SeqCst) < 1
                })),
            );
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            let res = handle_inbound(
                inbound_msg("msg-dedup-toctou", "hello"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                scripted_factory(vec![]),
                transport,
                None,
            )
            .await;
            assert_eq!(res.unwrap_err(), "remote_shutdown");
            assert_eq!(checks.load(Ordering::SeqCst), 2);
            assert!(
                env.dedup.lock().await.insert_new("msg-dedup-toctou"),
                "dedup 提交前撤销不得污染 dedup 窗口"
            );
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.conversations.list().await.is_empty());
        }

        // 3) 互斥证明：在 create_with_guard 的 inner.insert 与 append_message_with_guard 的
        //    conv.messages.push 瞬间，shutdown_gate 互斥锁必须仍处于被持有状态（try_lock() == None）。
        {
            let env = setup_env().await;
            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            let create_hits = Arc::new(AtomicUsize::new(0));
            let append_hits = Arc::new(AtomicUsize::new(0));

            let gate_c1 = shutdown_gate.clone();
            let create_hits_c = create_hits.clone();
            env.conversations
                .set_before_create_insert_hook(Arc::new(move || {
                    assert!(
                        gate_c1.try_lock().is_none(),
                        "create_with_guard 写 inner.insert 时必须仍持有 shutdown_gate"
                    );
                    create_hits_c.fetch_add(1, Ordering::SeqCst);
                }));

            let gate_c2 = shutdown_gate.clone();
            let append_hits_c = append_hits.clone();
            env.conversations
                .set_before_append_push_hook(Arc::new(move || {
                    // 仅对用户消息追加断言（assistant 回合落盘不走 inbound_gate）
                    if append_hits_c.fetch_add(1, Ordering::SeqCst) == 0 {
                        assert!(
                            gate_c2.try_lock().is_none(),
                            "append_message_with_guard 写 conv.messages.push 时必须仍持有 shutdown_gate"
                        );
                    }
                }));

            let gate = InboundRevocationGate::new(rx, Some(shutdown_gate.clone()), None);
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            handle_inbound(
                inbound_msg("msg-mutex-proof", "hello"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                scripted_factory(vec![vec![text("m1", "ok"), finish("m1")]]),
                transport.clone(),
                None,
            )
            .await
            .unwrap();

            let _ = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
            assert_eq!(create_hits.load(Ordering::SeqCst), 1);
            assert!(append_hits.load(Ordering::SeqCst) >= 1);
            assert!(
                shutdown_gate.try_lock().is_some(),
                "handle_inbound 返回后不得泄漏 shutdown_gate 锁"
            );
        }

        // 4) create_with_guard 提交前翻转为失活：零会话、零映射、零持久化且 hook 不触发
        {
            let env = setup_env().await;
            let (tx, rx) = watch::channel(false);
            let shutdown_gate = Arc::new(FastMutex::new(tx));
            let create_hits = Arc::new(AtomicUsize::new(0));
            let create_hits_c = create_hits.clone();
            env.conversations
                .set_before_create_insert_hook(Arc::new(move || {
                    create_hits_c.fetch_add(1, Ordering::SeqCst);
                }));

            // 入口(1)、dedup(2)、sessions 内前置检查(3) 放行，第 4 次在 create_with_guard 内 lock_if_live 翻 false
            let checks = Arc::new(AtomicUsize::new(0));
            let checks_c = checks.clone();
            let gate = InboundRevocationGate::new(
                rx,
                Some(shutdown_gate),
                Some(Arc::new(move || {
                    checks_c.fetch_add(1, Ordering::SeqCst) < 3
                })),
            );
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.inbound_gate = Some(gate);
            let transport = FakeTransport::new();

            let res = handle_inbound(
                inbound_msg("msg-create-denied", "hello"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                scripted_factory(vec![]),
                transport,
                None,
            )
            .await;
            assert_eq!(res.unwrap_err(), "remote_shutdown");
            assert_eq!(checks.load(Ordering::SeqCst), 4);
            assert_eq!(create_hits.load(Ordering::SeqCst), 0);
            assert!(env.sessions.lock().await.conv_ids().is_empty());
            assert!(env.conversations.list().await.is_empty());
        }
    }

    #[tokio::test]
    async fn expected_conversation_id_atomically_rejects_mismatched_or_missing_session() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let counting_factory =
            |responses: Vec<Vec<StreamEvent>>| -> (ClientFactory, Arc<AtomicUsize>) {
                let calls = Arc::new(AtomicUsize::new(0));
                let calls_c = calls.clone();
                let client: Arc<dyn LLMClient> = Arc::new(ScriptedLlmClient::new(responses));
                let factory: ClientFactory = Arc::new(move |_cfg: &TurnConfig| {
                    calls_c.fetch_add(1, Ordering::SeqCst);
                    client.clone()
                });
                (factory, calls)
            };

        // 1) sessions[key] 已切换为 "conv-new"，expected="conv-old" -> conversation_changed，零副作用零 LLM 调用
        {
            let env = setup_env().await;
            let key = session_key(ChannelKind::Feishu, "ou_test");
            env.sessions.lock().await.put(&key, "conv-new".into());
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.expected_conversation_id = Some("conv-old".into());
            let (clients, llm_calls) = counting_factory(vec![]);
            let transport = FakeTransport::new();

            let res = handle_inbound(
                inbound_msg("grant-resume-mismatch", "resume old"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                clients,
                transport.clone(),
                None,
            )
            .await;
            assert_eq!(res.unwrap_err(), "conversation_changed");
            assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
            assert!(env.conversations.list().await.is_empty());
            assert!(env.conversations.messages("conv-old").await.is_empty());
            assert!(env.conversations.messages("conv-new").await.is_empty());
            assert_eq!(
                env.sessions.lock().await.get(&key).as_deref(),
                Some("conv-new")
            );
            assert!(transport.snapshot().is_empty());
        }

        // 2) sessions[key] 缺失（None），expected="conv-old" -> conversation_changed，绝不新建会话
        {
            let env = setup_env().await;
            let key = session_key(ChannelKind::Feishu, "ou_test");
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.expected_conversation_id = Some("conv-old".into());
            let (clients, llm_calls) = counting_factory(vec![]);
            let transport = FakeTransport::new();

            let res = handle_inbound(
                inbound_msg("grant-resume-missing", "resume missing"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                clients,
                transport.clone(),
                None,
            )
            .await;
            assert_eq!(res.unwrap_err(), "conversation_changed");
            assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
            assert!(env.conversations.list().await.is_empty());
            assert!(env.sessions.lock().await.get(&key).is_none());
            assert!(transport.snapshot().is_empty());
        }

        // 3) 正向基线：sessions[key] == "conv-old" -> 正常放行并完成回合
        {
            let env = setup_env().await;
            let key = session_key(ChannelKind::Feishu, "ou_test");
            env.sessions.lock().await.put(&key, "conv-old".into());
            let mut cfg = test_cfg(env._dir.path().to_string_lossy().into_owned());
            cfg.expected_conversation_id = Some("conv-old".into());
            let (clients, llm_calls) =
                counting_factory(vec![vec![text("m1", "已续跑"), finish("m1")]]);
            let transport = FakeTransport::new();

            handle_inbound(
                inbound_msg("grant-resume-match", "resume matched"),
                env.sessions.clone(),
                env.conversations.clone(),
                env.dedup.clone(),
                env.abort_flags.clone(),
                cfg,
                clients,
                transport.clone(),
                None,
            )
            .await
            .unwrap();
            let _ = wait_for_finishes(&transport, 1, Duration::from_secs(10)).await;
            assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
            let msgs = env.conversations.messages("conv-old").await;
            assert!(
                msgs.iter()
                    .any(|m| m.role == Role::User && m.content.contains("resume matched")),
                "匹配时应把用户消息写入 conv-old: {msgs:?}"
            );
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn im_and_remote_spa_reject_explicit_local_agy_reads_and_avoid_remote_collision() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};
        use crate::llm::tool_registry::ToolError;
        use crate::pty::history::feed_test_screen;
        use crate::pty::TerminalHistoryEntry;
        use std::sync::atomic::AtomicBool;

        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let home = TestHomeGuard::new();

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(StubInboundRemoteBridge::new(
            crate::remote::peer_agent_access::RemoteAgentEntry {
                device_id: dev_b.into(),
                device_name: "Node B".into(),
                pane_id: "shared-agy-tab".into(),
                agent_id: "claude-code".into(),
                generation: "gen-1".into(),
                state: AgentRunState::Busy,
                access_mode: crate::remote::peer_protocol::PeerAccessMode::Observe,
                excerpt: "working".into(),
                cwd: Some("/srv/app".into()),
                project: None,
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
                updated_at_ms: 0,
            },
            crate::remote::peer_agent_access::RemoteWriteOutcome::Ok {
                duplicate_warning: None,
            },
        ));

        let registry = new_agent_state_registry();
        for tab in ["local-agy-only", "shared-agy-tab"] {
            seed(
                &registry,
                tab,
                ANTIGRAVITY_CLI_ID,
                AgentRunState::Running,
                String::new(),
                vec![],
                None,
            );
        }

        let cfg = TurnConfig {
            scrub_level: ScrubLevel::Strict,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            agent_registry: Some(registry),
            situation_fingerprints: Some(
                crate::llm::agent_situation::new_situation_fingerprint_store(),
            ),
            remote_bridge: Some(bridge),
            ..test_cfg(home.tmp.join(".kaya").to_string_lossy().into_owned())
        };
        feed_test_screen(
            &cfg.terminal_history,
            "local-agy-only",
            "LOCAL_AGY_ONLY_SECRET",
        );
        {
            let mut e = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            e.feed(b"\x1b[?1049hLOCAL_SHARED_AGY_SECRET");
            cfg.terminal_history
                .lock()
                .unwrap()
                .insert("shared-agy-tab".into(), Arc::new(std::sync::Mutex::new(e)));
        }

        let term_dir = home.tmp.join(".kaya/terminal");
        std::fs::create_dir_all(&term_dir).unwrap();
        std::fs::write(term_dir.join("local-agy-only.log"), "AGY_ONLY_LOG_SECRET\n").unwrap();
        std::fs::write(
            term_dir.join("shared-agy-tab.log"),
            "AGY_SHARED_LOG_SECRET\n",
        )
        .unwrap();

        let sink: Arc<dyn crate::llm::agent_events::LlmEventSink> =
            Arc::new(crate::llm::agent_events::NullSink);

        // 1) IM (allow_remote = true): 本机 AGY 显式 tab_id 拒读；同名碰撞时直达远端协作 tab。
        let im_reg = build_im_tools_with_remote(
            &cfg,
            Arc::new(Mutex::new(ScrubLevel::Strict)),
            "conv-im-agy",
            sink.clone(),
            true,
            None,
        );
        let (_, abort_rx) = watch::channel(false);
        for tool_name in ["terminal_read", "agent_report"] {
            let err = im_reg
                .get(tool_name)
                .unwrap()
                .execute(
                    serde_json::json!({"tab_id": "local-agy-only"}),
                    abort_rx.clone(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::TargetNotFound(_)),
                "IM {tool_name} must reject local AGY: {err:?}"
            );
            assert!(!err.to_string().contains("SECRET"), "{err}");
        }
        let im_remote_screen = im_reg
            .get("terminal_read")
            .unwrap()
            .execute(
                serde_json::json!({"tab_id": "shared-agy-tab"}),
                abort_rx.clone(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(im_remote_screen.output.contains("remote screen output"));
        assert!(!im_remote_screen.output.contains("SECRET"));

        let im_remote_report = im_reg
            .get("agent_report")
            .unwrap()
            .execute(
                serde_json::json!({"tab_id": "shared-agy-tab"}),
                abort_rx.clone(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(im_remote_report.output.contains("remote report output"));
        assert!(!im_remote_report.output.contains("SECRET"));

        // 2) Remote SPA (allow_remote = false): 同样严禁读取本机 AGY（含显式 tab_id）。
        let spa_reg = build_im_tools_with_remote(
            &cfg,
            Arc::new(Mutex::new(ScrubLevel::Strict)),
            "conv-spa-agy",
            sink,
            false,
            None,
        );
        for tab in ["local-agy-only", "shared-agy-tab"] {
            for tool_name in ["terminal_read", "agent_report"] {
                let err = spa_reg
                    .get(tool_name)
                    .unwrap()
                    .execute(
                        serde_json::json!({"tab_id": tab}),
                        abort_rx.clone(),
                        Locale::En,
                    )
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, ToolError::TargetNotFound(_)),
                    "SPA {tool_name}({tab}) must reject local AGY: {err:?}"
                );
                assert!(!err.to_string().contains("SECRET"), "{err}");
            }
        }
    }
}
