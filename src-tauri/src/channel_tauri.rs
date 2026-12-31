// IM channel 桌面接线(Task 7,spec:
// docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//
// 把 kaya-core `channels` 核心接到桌面 app:三个 Tauri 命令
// `channel_start` / `channel_stop` / `channel_status`,由前端开关
// 显式调用(setup 不自动启动 —— spec 约定,凭据在 Settings 配好
// 之前没有可启动的实例)。
//
// 职责边界(与 llm_commands.rs 同思路):本文件是薄壳层 —— wire
// struct、keychain secret 读取、TurnConfig 组装、provider 构建、
// 准入过滤包装、bot task 生命周期管理;真正的入站管线
// (guard → 会话映射 → agent loop → 出站)全部在 kaya-core
// `channels::inbound::handle_inbound`。
//
// wire format 是 snake_case(无 rename_all),与全仓约定一致;
// `channel_args_deserializes_js_payload` tripwire 锁死这条不变量。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex as StdMutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use tokio::sync::{broadcast, mpsc, watch, Mutex};

use kaya_core::channels::events_sink::{
    spawn_writer_with_grant_hook, RemoteGrantCardHook, RemoteGrantCardMeta, SinkItem,
};
use kaya_core::channels::feishu::{
    build_lark_client, run_feishu_bot_with_client_live, FeishuConfig, FeishuTransport,
};
use kaya_core::channels::slack::{run_slack_bot_live, SlackConfig, SlackTransport};
use kaya_core::channels::wecom::{
    new_shared, run_wecom_bot_with_shared, WecomConfig, WecomTransport,
};
use kaya_core::channels::{
    dedup::MsgIdDedup,
    grant_fingerprint_issued_at, handle_inbound,
    inbound::InboundRevocationGate,
    next_generation,
    notice::{notice_cooldown_ok, unsupported_type_hint},
    outbound::{ChannelTransport, OutboundUpdate},
    parse_grant_decision, session_key,
    session_map::SessionMap,
    tab_display, CardAction, ChannelEventSink, ChannelKind, GrantDecision, InboundMessage,
    LivenessTracker, SharedTabTitles, TurnOriginMap, UnsupportedContent, WsInbound,
};
// Task 11(2026-08-22):飞书扫码即连 Device Flow 一键创建应用。
use kaya_core::channels::feishu_provision::{
    start_device_authorization, try_poll_device_authorization, DeviceAuthStart, ProvisionPolling,
    ProvisionResult,
};
use kaya_core::llm::agent_events::LlmEventSink;
use kaya_core::llm::client::LLMClient;
use kaya_core::llm::locale::Locale;
use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::llm::state::LLMState;
use kaya_core::remote::peer_agent_access::{
    GenerationPinnedRemoteBridge, PinnedRemoteTarget, RemoteAgentBridge, RemoteGrantOrigin,
};
use kaya_core::remote::peer_protocol::{PeerErrorCode, PeerGrantResolution};

use crate::auth_state::EntitlementSnapshot;
use crate::auth_tauri::{AuthState, ChatPrincipal};
// Task 9(2026-08-22 飞书 → 桌面反向):镜像 chat 的 IM turn 事件经
// TauriLlmEventSink 扇出到 WebView(与桌面 llm_chat 同一个 sink 实现)。
use crate::llm_commands::TauriLlmEventSink;
use crate::peer_tauri::bridge::RemoteGrantResolvedNotice;

// `inbound::{ClientFactory, TurnConfig}` 经 mod.rs re-export 引用,
// 单独 use 保持调用点短(与 kaya-core 内部测试同款写法)。
use kaya_core::channels::{ClientFactory, TurnConfig};

/// conv_id → 该 conv 当前在途 turn 的 abort sender 共享表
/// (`handle_inbound` 参数同型)。2026-08-22 镜像对齐:与桌面
/// LLMState.abort_flags 共享同一实例(同型),channel_start 直接
/// clone;channel_stop 只定向 abort 本渠道 sessions 里的 conv,
/// 不碰桌面条目(2026-08-23 review Fix:镜像迁移写入 sessions 的
/// 桌面 conv 登记在 RuntimeHandle.mirror_convs,stop_inner 跳过)。
type AbortFlags = Arc<Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>;

/// bot 主循环 future:run_feishu_bot_with_client / run_wecom_bot_with_shared
/// 两种实现按 kind 分支后统一成同一 Box 类型喂给 wrapper task。
type BotFut = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

// ─── Wire types ────────────────────────────────────────────────────────────

/// `channel_start` 入参。snake_case 无 rename_all;secret 由 Rust 侧按
/// kind 从 keychain 取(key 名见 [`secret_key_for`]),不经前端传回。
#[derive(Debug, Deserialize)]
pub struct ChannelStartArgs {
    pub kind: String, // "feishu" | "wecom" | "slack"
    /// 飞书 App ID / 企微 BotID;slack 不需要(凭据全部走 keychain),
    /// 前端传空串即可。
    pub app_id: String,
    /// 准入 allowlist(飞书 open_id「ou_」前缀 / 企微 userid),非空强制。
    #[serde(default)]
    pub allowlist: Vec<String>,
    pub model: String,
    #[serde(default)]
    pub reasoning_model: Option<String>,
    pub thinking_enabled: bool,
    /// BYOK;空串 = 用内置 yunhou(refresher 闭包仿 llm_commands.rs)。
    /// Phase 3 Task 5:provider_id 存在时本字段与 base_url 一律忽略
    /// (凭据由 Rust 从 keychain 解析),前端整键省略 —— `#[serde(default)]`
    /// 兜底空串(空串 = 内置路径,与省略前语义一致)。
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    /// 统一模型库 provider id(Phase 3 Task 5,同 ChatOptions.provider_id):
    /// 存在 = 走统一 resolver(库解析 endpoint + 凭据;wire 的 api_key /
    /// base_url 被忽略)。`#[serde(default)]` 兜底老 client → None。
    #[serde(default)]
    pub provider_id: Option<String>,
    /// "zh-CN" | "en",其余值兜底 ZhCn([`parse_locale`])。
    pub locale: String,
    /// coding 模式总闸初值:channel_start 时写入 Inner 共享标志;此后
    /// 运行中以 `channel_set_coding_mode` 扳动为准(下一 IM turn 生效),
    /// `#[serde(default)]` 兜底 = false,fail closed。
    #[serde(default)]
    pub coding_mode: bool,
    /// 桌面 → 飞书镜像开关(Task 6 消费)。默认 false:镜像是全项目
    /// 唯一「对话内容出本机」路径,必须显式 opt-in。
    #[serde(default)]
    pub mirror_enabled: bool,
}

/// `channel_status` 出参。running = 此刻有存活的 channel 实例。
/// mirror_target(2026-08-26 B1)= 镜像目标 chat 已知(last_chat 为
/// Some):前端据此区分「开关开了但绑定未建立」的静默状态(全新装机
/// 没有已验证的镜像目标时等待准入消息)。
///
/// 2026-09-06(任务 8)观测字段:
/// - `last_frame_at` / `last_inbound_at`:飞书 / Slack WS 接收侧活性
///   快照(unix 秒;None = 尚无 / wecom 无此观测),区分「连不上」与
///   「连上了但平台不推事件」;
/// - `dropped_not_allowlisted`:进程级累计的非准入丢弃数(消息 +
///   不支持类型两路)—— 「渠道在跑但陌生人消息没反应」的量化观测。
#[derive(Debug, Serialize)]
pub struct ChannelStatusPayload {
    pub running: bool,
    pub kind: Option<String>,
    pub last_error: Option<String>,
    pub mirror_target: bool,
    pub last_frame_at: Option<i64>,
    pub last_inbound_at: Option<i64>,
    pub dropped_not_allowlisted: u64,
}

/// `channel_sync_tasks` 入参(Task 3,2026-08-22):前端 store.tasks 的
/// title/completed/in_progress/folder 投影快照(2026-09-21 跨 Agent
/// ToDoList v50 重设计:folder 投影随待办清单还原恢复),与 `ChatArgs.tasks`
/// 同一 `TaskItem` 类型(llm_commands.rs 同源)。`#[serde(default)]`
/// 兜底空 payload → 空清单。
#[derive(Deserialize)]
pub struct SyncTasksArgs {
    #[serde(default)]
    pub tasks: Vec<kaya_core::llm::tools::task_list::TaskItem>,
}

/// `channel_sync_todos` 入参(v2.4.0,2026-09-23,Task 8):前端
/// store.todoList 的投影快照,与 SyncTasksArgs 同构(`#[serde(default)]`
/// 兜底空 payload → 空表)。
#[derive(Deserialize)]
pub struct SyncTodosArgs {
    #[serde(default)]
    pub todos: Vec<kaya_core::llm::tools::task_queue::QueueItem>,
}

/// `channel_set_mirror` 入参(Task 6,2026-08-22):镜像开关即时切换。
/// `enabled` 必填 —— 缺省兜底会掩盖前端 payload 漂移(开关语义没有
/// 合理默认值)。
#[derive(Debug, Deserialize)]
pub struct SetMirrorArgs {
    pub enabled: bool,
}

/// `channel_set_coding_mode` 入参:enabled 必填(无 serde default),
/// 缺失反序列化失败(fail closed,与 mirror 的显式传参约定一致)。
#[derive(Deserialize)]
pub struct SetCodingModeArgs {
    pub enabled: bool,
}

/// `channel_set_tab_titles` 入参(2026-09-06,任务 6;2026-10-01 升级):
/// 前端把 pane 展示标签的全量快照推过来 —— 2026-10-01 起推送值是
/// agentIdentity 的组合可辨识标签(实例 ID + 项目/cwd 尾段,前端已
/// 清洗),不再是裸 pane 标题。`titles` 是 `[tab_id, label]` 二元组
/// 数组(wire 上即 `[["<tab_id>","<label>"], ...]`,serde 元组形态)。
/// Rust 侧整表替换(快照语义,与 shared_tasks 一致);host 通知 /
/// 注入文本 / 授权卡片 detail 的 tab 展示名据此取(见 [`tab_display`])。
#[derive(Debug, Deserialize)]
pub struct SetTabTitlesArgs {
    #[serde(default)]
    pub titles: Vec<(String, String)>,
}

// ─── 飞书扫码即连(Task 11,2026-08-22)wire types ─────────────────────────

/// `channel_provision_feishu_start` 出参:verification_url 由前端渲染成
/// 二维码(snake_case 无 rename_all,tripwire 测试锁死 key 名)。
#[derive(Debug, Serialize)]
pub struct ProvisionStartPayload {
    pub verification_url: String,
}

/// `channel_provision_feishu_status` 出参。state ∈ "idle"(从未发起)|
/// "pending"(等待扫码)| "done"(应用已创建、secret 已写 Keychain)|
/// "error"(终态失败)。secret 绝不出现在本 payload。
#[derive(Clone, Debug, Serialize)]
pub struct ProvisionStatusPayload {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for ProvisionStatusPayload {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            app_id: None,
            open_id: None,
            error: None,
        }
    }
}

// ─── State ─────────────────────────────────────────────────────────────────

/// 单个存活 channel 实例的运行时句柄(v1 同时只支持一个实例:重复
/// start 隐式 stop 旧实例 —— spec「多渠道并行」留待后续任务)。
struct RuntimeHandle {
    kind: String,
    /// shutdown 同步撤销叶锁（#18）：包裹 `watch::Sender<bool>`，严格遵守叶锁纪律（严禁跨 `.await`
    /// 持有，严禁在锁内反向获取 `sessions`/`conversations`/`abort_flags`）。`stop_handle` 在锁内发
    /// `true`、`bump_session_binding_epoch` 在锁内递增 `session_binding_epoch`，与
    /// `InboundRevocationGate::lock_if_live()` / `commit_if_live()` 原子线性化。
    session_revocation_gate: Arc<StdMutex<watch::Sender<bool>>>,
    /// 与 wrapper task 共享的 receiver 句柄:`same_channel` 身份比对用
    /// —— bot 退出时只清理「仍是当前实例」的 runtime 条目,防止旧实例
    /// 的收尾竞态误删 restart 后的新实例。
    shutdown_rx: watch::Receiver<bool>,
    /// 当前登录账号代际（与 `AuthState::account_epoch` 共享）：登出/切号时单调递增。
    account_epoch: Arc<AtomicU64>,
    /// 本渠道会话绑定代际：凡修改 `sessions` 均经 `bump_session_binding_epoch` 在
    /// `session_revocation_gate` 锁内递增。
    session_binding_epoch: Arc<AtomicU64>,
    abort_flags: AbortFlags,
    /// 本实例的会话映射句柄(channel_start 第 9 步存入):stop 时按
    /// `conv_ids()` 定向 abort 本渠道 turn,不碰共享 abort 表里桌面
    /// 发起的条目(2026-08-22 镜像对齐);Task 6 的镜像迁移也要用。
    sessions: Arc<Mutex<SessionMap>>,
    /// 桌面镜像绑定的 conv 集合(review Fix,2026-08-23):镜像迁移会把
    /// 桌面 conv_id 写进 sessions(mirror_on_turn_start 的 put),此后
    /// `conv_ids()` 包含桌面会话,stop_inner 无脑遍历会 abort 桌面在途
    /// turn。凡经 mirror_on_turn_start 绑定/确认的桌面 conv 都登记在此
    /// (含 Keep 分支:进程重启后内存集合为空而磁盘绑定仍在,首个桌面
    /// turn 重新登记),stop_inner 跳过它们。条目只增不删:被 Migrate
    /// 顶掉的旧 conv 已不在 sessions 里,自然不会被遍历到。
    ///
    /// 固有取舍(2026-08-23 review,不改行为):跳过按 conv 粒度生效,
    /// 镜像 conv 上**在途的 IM turn**(同一 conv 被 IM 侧复用时)停
    /// 渠道同样不会被 abort —— LLM 调用白烧 token,出站推送因
    /// transport 已停静默失败。这是保护桌面 turn 的代价,可接受。
    ///
    /// 已知边界(2026-08-23 round-3 review,接受为 documented
    /// limitation):登记以 mirror_on_turn_start 走到 insert 为前提 ——
    /// 镜像开关关闭期间、或重启后没有可信目标导致 last_chat 未
    /// 初始化(尚无准入入站消息)时,磁盘已绑定桌面 conv 的在途桌面
    /// turn 不在本集合内,stop_inner 仍会 abort 它。触发需「特定开关
    /// 状态 + turn 在途 + 停渠道」叠加,概率低。
    ///
    /// 2026-09-06(任务 5,H6):Arc 化 —— interaction host 注入的
    /// 「镜像 conv 复查」在 spawn 出去的 dispatch task 里做(注册前
    /// 最后一刻),需要共享句柄而不是快照(集合只增不删,晚到的登记
    /// 必须可见)。
    mirror_convs: Arc<StdMutex<std::collections::HashSet<String>>>,
    /// 本实例的出站 transport(Task 6,2026-08-22):镜像 sink 装配
    /// (build_mirror_sink)与「已开启新会话」通知推送共用;与 bot
    /// 共享同一连接(feishu 复用 tenant_access_token 缓存)。
    transport: Arc<dyn ChannelTransport>,
    /// 本实例的语言快照(Task 16,2026-08-22 P3):channel_start 按
    /// args.locale 原样存入("zh-CN" / "en"),主动通知文案按它出
    /// zh/en(英文判定统一走 `locale_is_en`)。locale 为
    /// 启动期快照:运行中改语言需重启渠道生效(2026-08-22 起
    /// coding_mode 已是共享标志不受此限,勿再类比)。
    locale: String,
    /// interaction host 注入上下文(2026-08-28):watcher waiting/idle
    /// 事件合成 host 消息走 `handle_inbound` 所需的全部共享句柄,
    /// channel_start 第 8 步组装(详见 [`InteractionInjectCtx`])。
    inject: InteractionInjectCtx,
    /// interaction host 注入去重(2026-08-28):(chat_key, tab_id) →
    /// 已注入/已登记延迟的事件指纹(kind + agent_id + excerpt)。
    /// resolved / busy / agent_exited 到达时按 tab 清除(状态作废,
    /// 下一段新状态允许再报;已登记的延迟注入靠指纹比对自然放弃)。
    /// 随实例重建,无需跨重启清理。
    interaction_inject_fp: Arc<StdMutex<HashMap<(String, String), String>>>,
    /// 延迟注入登记(dkey = chat#tab#事件指纹,2026-08-28):同 key 已有
    /// 等待中的 deferred task → 不重复 spawn;task 退出时自行移除(含
    /// 渠道 stop/restart 的放弃路径)。key 带指纹(review Important-1):
    /// 同 (chat, tab) 等待期间到达的**不同指纹**事件(闸 3 已放行并覆写
    /// 指纹表)各挂自己的 task,旧 task 醒来指纹失配自然放弃(最新事件
    /// 赢)—— 若 key 只到 (chat, tab),后者会被 insert false 静默吞掉
    /// (不注入也不 push),覆写的指纹还挡后续相同事件。与
    /// deferred_resume_keys 同款语义,但 notify 路径没有 dispatch task
    /// 可托管,故放实例句柄里。
    interaction_deferred: Arc<Mutex<std::collections::HashSet<String>>>,
    /// 延迟通知登记表(2026-10-07,IM 镜像降噪 ②):tab_id → 待发的
    /// watcher 通知。镜像 conv 上的 waiting/idle 事件不再即发 push_text
    /// —— 桌面 host 回合(codingMode 自动回合 / 时机询问)大概率即将
    /// 到达并经镜像扇出,通知与回合镜像双发是「IM 比桌面密」的来源
    /// 之一;改为登记 NOTIFY_DEFER(5s)延迟任务,llm_chat 消费点
    /// ([`ChannelState::consume_pending_notify`])到达即取消,回合没来
    /// (前端冷却 / 预检 busy / host_turn_skipped)才补发。随实例重建,
    /// stop_handle 清表中止。
    pending_notify: Arc<StdMutex<HashMap<String, PendingNotify>>>,
    /// per-chat 合成回合串行锁表(2026-09-06,H3/H6 修复):同一 chat
    /// 的补回合(卡片批准 grant-resume / interaction host 注入)一个
    /// 落定(abort 注册完成)再跑下一个 —— 修复「两张不同 tab 的授权
    /// 卡都在在途回合期间批准,两个 deferred task 在同一轮询窗口都判
    /// Fire → 两个补回合 signal-prev 互踢掉一个」。grant-resume 路径
    /// 由 dispatch task 持有克隆;interaction 路径由注入 plan 携带。
    turn_serializer: Arc<ConvSerialize>,
    /// 飞书 / Slack(2026-09-20 起)接收侧活性观测(2026-09-06,
    /// channel_status 新字段数据源):LivenessTracker 跨重连存活,
    /// channel_start 时 clone 给 bot 循环(run_feishu_bot_with_client_live
    /// / run_slack_bot_live),本句柄留一份读快照。wecom 无 WS 帧观测,
    /// 恒 None。
    liveness: Option<LivenessTracker>,
    /// 跨机飞书授权卡待决上下文表：原生 IM 回合、桌面镜像回合与回调分发共用同一份，
    /// 由 `FeishuRemoteGrantCardHook` 在发卡前预登记并在收到平台 `message_id` 后回填。
    remote_pending: RemoteCardPendingMap,
    /// 跨机飞书授权卡登记时捕获的 `(account_epoch, binding_epoch)` 伴生表，与 `remote_pending` 共键共剪枝。
    remote_card_epochs: RemoteCardEpochMap,
    /// 跨机授权早于平台返回 `message_id` 完成结算时的短 TTL 暂存表（上限 256，TTL 120s），
    /// 供 `FeishuRemoteGrantCardHook::on_sent` 立即补发卡片终态 PATCH。
    early_resolved_cards: EarlyResolvedCardsMap,
    /// bot wrapper task 的 JoinHandle。stop 时 detach(drop 即可):
    /// shutdown + abort 在途 turn 已足够优雅退出,退出结果由 wrapper
    /// 自己记进 last_error。
    join: tokio::task::JoinHandle<()>,
}

/// 在严格叶锁 `gate` 内递增会话绑定代际，与 `InboundRevocationGate::lock_if_live()` /
/// `commit_if_live()` 原子线性化；严禁跨 `.await` 持有 `gate`。
fn bump_session_binding_epoch(
    binding_epoch: &AtomicU64,
    gate: &StdMutex<watch::Sender<bool>>,
) -> u64 {
    let _g = gate.lock();
    binding_epoch.fetch_add(1, Ordering::SeqCst) + 1
}

/// interaction host 注入上下文(2026-08-28):watcher 检出 waiting/idle
/// 事件时,把事件合成一条 host 消息注入活跃 IM 会话(走 `handle_inbound`
/// 起一轮 turn),让 IM 驱动的会话里 LLM 能感知「tab X 的 agent 在等你
/// 决策/跑完了」—— 与桌面 coding 模式 host 回合(codingMode.ts)对齐的
/// 语义:kaya 只报告和询问,不擅自代办。
///
/// 只收集 `handle_inbound` 必需的句柄;刻意**不含** AppHandle 与
/// allowlist:
/// - 注入消息在进程内合成,不是平台入站的外部消息 —— allowlist 是
///   「外部 sender 准入」安全不变量,这里没有 sender 可准入;也不经
///   dispatch_inbound 的外部消息路径(那会顺带改写 last_chat,而合成
///   消息不代表用户在新 chat 里说了话)。
/// - mirror_ui 扇出(WebView)需要 AppHandle,而 watcher 调用点
///   (interaction_watch_tauri.rs)只持 ChannelState;注入目标又排除了
///   桌面托管的镜像 conv(见 try_inject_interaction),桌面面板本就不
///   展示这些 IM 自有 conv,v1 不扇出。
struct InteractionInjectCtx {
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    cfg: TurnConfig,
    clients: ClientFactory,
}

#[derive(Default)]
struct Inner {
    runtime: Mutex<Option<RuntimeHandle>>,
    /// 最近一次连接任务的非优雅退出错误(bot wrapper task 写入,status
    /// 读走)。parking_lot 无毒化问题,适合跨 task 共享。
    /// B4(2026-08-26):提升为 Arc 共享 —— 同一槽 clone 进 bot 重连
    /// 循环(feishu/wecom run 入口的 `last_error` 参数,类型即
    /// kaya-core `ConnErrorSlot`),连接级错误实时写入、连接成功清零;
    /// wrapper 的终态写入与新实例启动清零语义不变(行号随批次漂移,
    /// 以 wrapper 函数体内的 same_channel 块为准)。
    last_error: Arc<StdMutex<Option<String>>>,
    /// 桌面 → IM 镜像开关即时状态(Task 6,2026-08-22):channel_start
    /// 按 args.mirror_enabled 快照,运行中由 channel_set_mirror 扳动,
    /// 下一 turn 生效(快照语义与 coding_mode 一致)。默认 false —
    /// 镜像是全项目唯一「对话内容出本机」路径,必须显式 opt-in。
    mirror_enabled: AtomicBool,
    /// coding 模式总闸共享标志(2026-08-22 一致性修复):channel_start 按
    /// args.coding_mode 写入,并把同一 Arc 注入 TurnConfig;运行中由
    /// channel_set_coding_mode 扳动,下一 IM turn 生效(快照语义与桌面
    /// llm_chat 一致)。derive(Default) 即 false — fail closed。
    coding_mode: Arc<AtomicBool>,
    /// 只有当前渠道的受保护记录或准入入站才能确定收件人。
    last_chat: StdMutex<Option<String>>,
    /// 跨实例串行恢复与写入，避免上一实例的异步保存覆盖新绑定。
    mirror_io: Mutex<()>,
    mirror_path: StdMutex<Option<std::path::PathBuf>>,
    mirror_persisted: StdMutex<Option<String>>,
    /// 任务清单共享快照(2026-08-22 镜像对齐):注入 TurnConfig 供
    /// build_im_tools 消费;Task 3 由 channel_sync_tasks 写入实际值,
    /// 在此之前 derive(Default) 给空表。
    pub shared_tasks: Arc<std::sync::RwLock<Vec<kaya_core::llm::tools::task_list::TaskItem>>>,
    /// v2.4.0(2026-09-23,Task 8):跨 Agent ToDoList 共享快照,注入
    /// TurnConfig 供态势块「待办 N 条」计数;由 channel_sync_todos
    /// 写入实际值,在此之前 derive(Default) 给空表。
    pub shared_todos: Arc<std::sync::RwLock<Vec<kaya_core::llm::tools::task_queue::QueueItem>>>,
    // ── 飞书扫码即连(Task 11,2026-08-22)────────────────────────────────
    /// 最新 provision 状态快照(后台 poll task 写,status 命令读)。
    provision_status: StdMutex<ProvisionStatusPayload>,
    /// 扫码会话代际号:每次 start +1;旧 poll task 醒来自检发现被新
    /// start 取代(generation 不匹配)即静默退出,防止旧会话覆盖新状态。
    provision_generation: AtomicU64,
    // ── 主动通知冷却(Task 16,2026-08-22 P3)───────────────────────────
    /// per (tab_id, kind) 的通知冷却表:watcher 每种状态迁移只推一条,
    /// 窗口内重复事件静默吞掉(窗口见 NotifyCooldown::window_for)。
    notify_cooldown: StdMutex<NotifyCooldown>,
    // ── 2026-09-06 接线层修复批次 ────────────────────────────────────
    /// 非准入 sender 入站丢弃计数(任务 8,channel_status 观测):消息与
    /// Unsupported 两路共用;进程级累计(跨渠道重启不清零,观测语义
    /// 即「自进程启动以来」)。
    dropped_not_allowlisted: AtomicU64,
    /// tab 展示名表(任务 6):tab_id → 前端推送的展示标签(2026-10-01
    /// 起为组合标签:实例 ID + 项目/cwd 尾段),由前端经
    /// `channel_set_tab_titles` 推送全量快照;notify / host 注入文本 /
    /// IM 授权卡片 detail 的展示名据此取(缺失回退 tab id 前 8 位,见
    /// kaya_core `tab_display`)。Arc 共享:注入 TurnConfig 与镜像 sink
    /// 的 ChannelEventSink(授权卡片在 kaya-core 侧组装,要读同一张表)。
    tab_titles: SharedTabTitles,
    /// 在途回合来源登记表(任务 9):与 LLMState.abort_flags 同生命周期
    /// 的伴生表 —— 桌面 llm_chat 注册 Desktop,IM handle_inbound 注册
    /// Im;host 自动回合据此「不抢 IM 在途回合」。ChannelState 恒被
    /// manage(lib.rs setup),是桌面/渠道两侧都拿得到的天然共享点。
    turn_origins: TurnOriginMap,
    /// channel_start 的 in-flight 互斥(任务 2):「stop 旧实例 → 装入
    /// runtime 条目」的变更段全程持锁,两次并发 start 串行化(此前
    /// stop_inner 后到 :2450 才装条目,并发 start 会产生停不掉的孤儿
    /// bot)。tokio Mutex:变更段含 await(sessions load 等)。
    starting: Mutex<()>,
    /// start 进行中收到的 stop 登记位(任务 2):channel_stop 发现
    /// starting 被占时不等待(避免 stop 挂在 keychain 弹窗级延迟上),
    /// 置位后立即返回;start 落定(装入 runtime 条目)后在锁尾
    /// 消费该位并立即执行 stop_inner。
    pending_stop: AtomicBool,
}

/// Tauri managed state。包一层 Arc<Inner> 让 bot wrapper task 能持有
/// 与 command 相同的内部句柄(Tauri `State<'_, _>` 不能 move 进
/// 'static task)。
#[derive(Clone, Default)]
pub struct ChannelState {
    inner: Arc<Inner>,
}

impl ChannelState {
    pub fn new() -> Self {
        Self::default()
    }

    /// shared_tasks 访问器(Task 3,2026-08-22):inner 字段私有,
    /// llm_commands.rs 的 llm_chat 顺带写快照时经此方法拿句柄。
    pub fn inner_shared_tasks(
        &self,
    ) -> Arc<std::sync::RwLock<Vec<kaya_core::llm::tools::task_list::TaskItem>>> {
        self.inner.shared_tasks.clone()
    }

    /// tab 展示名表访问器(2026-10-01):remote_tauri 装配 TurnConfig
    /// 时经此拿共享句柄(与 IM 渠道同一张表)。
    pub fn inner_tab_titles(&self) -> SharedTabTitles {
        self.inner.tab_titles.clone()
    }

    /// 在途回合来源表访问器(2026-09-06,任务 9):llm_chat 注册
    /// Desktop 来源 / host 回合查在途来源都经此拿共享句柄。
    pub fn turn_origins(&self) -> TurnOriginMap {
        self.inner.turn_origins.clone()
    }

    /// llm_chat 入口调用(Task 6/Task 7,2026-08-22):mirror 开 +
    /// channel 运行中 → 解析/迁移绑定。绑定 conv ≠ 本 conv(典型:
    /// kaya 端新建 session)→ 原子迁移 sessions 条目 + flush + 往 IM
    /// 推「已开启新会话」通知(即发即弃,失败不阻断镜像)。返回
    /// Some = 本 conv 应当镜像到该 chat;None = 镜像关 / 未运行 /
    /// 还没有已知 chat(从未有准入通过的入站消息)。
    ///
    /// 锁序:runtime(tokio Mutex)→ sessions(tokio Mutex),与
    /// stop_inner 一致(stop_inner 也是先 runtime 后 sessions,且
    /// 不反向持锁),不会形成锁序环。
    ///
    /// 原子性(fix round 1):bound 读取 → decide_migration 判定 → put
    /// → flush 收进**同一次** sessions 锁的 guard 作用域 —— 两个 conv
    /// 并发起 turn 时,后到者在锁内重新读到已迁移的 bound,判定为
    /// Keep(同 conv)或 Migrate(异 conv,后者胜是确定性结果),不会
    /// 双方都按旧 bound 重复迁移、重复推通知。通知 push_text 依旧
    /// spawn 到锁外(即发即弃,不占锁)。
    ///
    /// Task 7(2026-08-22)起由 llm_chat 入口每 turn 调用;2026-08-23
    /// review Fix #1 起调用点在 abort flag 注册**之前**(见
    /// llm_commands.rs 步骤 2.5),保证下方 mirror_convs 登记先于
    /// 本 turn 的 abort flag 可见。
    pub async fn will_mirror_turn(&self) -> bool {
        let on = self.inner.mirror_enabled.load(Ordering::Relaxed);
        on && self.inner.last_chat.lock().is_some() && self.inner.runtime.lock().await.is_some()
    }
    pub async fn mirror_on_turn_start(&self, conv_id: &str) -> Option<MirrorBinding> {
        // 关镜像不断绑定:直接 None,sessions 条目保留(重开时 Keep)。
        if !self.inner.mirror_enabled.load(Ordering::Relaxed) {
            return None;
        }
        let rt = self.inner.runtime.lock().await;
        let handle = rt.as_ref()?;
        let chat_key = self.inner.last_chat.lock().clone()?;
        // get → 判定 → put → flush 一把锁(fix round 1,见头注释)。
        // 2026-09-06(任务 7,镜像迁移语义):Migrate 时先删掉「当前绑定
        // 到本 conv 的**旧 chat**」的映射(此前只 put 新 chat → 旧 chat
        // 残留,两个 chat 并入同一 conv、跨 chat signal-prev 互踢);
        // 旧 chat 下次发言走 Bind 建新 conv。removed_old = Some 表示这次
        // Migrate 只是「换 chat 说话」(通知文案 accordingly,见
        // mirror_notice_text),None 是真正的「新会话」。
        let mut migrated_from: Option<String> = None;
        let migration = {
            let mut sessions = handle.sessions.lock().await;
            let bound = sessions.get(&chat_key);
            let migration = decide_migration(bound.as_deref(), conv_id);
            match migration {
                Migration::Keep => {}
                Migration::Migrate | Migration::Bind => {
                    if let Migration::Migrate = migration {
                        if let Some(old_key) = sessions.find_chat_for_conv(conv_id) {
                            if old_key != chat_key {
                                sessions.remove(&old_key);
                                migrated_from = Some(old_key);
                            }
                        }
                    }
                    sessions.put(&chat_key, conv_id.to_string());
                    // 严格遵守锁序 sessions -> session_revocation_gate（叶锁，绝不跨 .await）：
                    // 在 flush.await 之前立即线性化推进绑定代际，确保在途授权帧与续跑提交点立即可见。
                    bump_session_binding_epoch(
                        &handle.session_binding_epoch,
                        &handle.session_revocation_gate,
                    );
                    if let Err(e) = sessions.flush().await {
                        eprintln!("[channel] mirror 迁移落盘失败: {e}");
                    }
                }
            }
            migration
        };
        // 登记桌面镜像 conv(review Fix 2026-08-23,见 RuntimeHandle
        // .mirror_convs 注释):三个分支都登记 —— Keep 也不能省,进程
        // 重启后内存集合为空而磁盘绑定仍在,靠首个桌面 turn 重新登记。
        // llm_chat 在注册本 turn 的 abort flag **之前**调用本方法
        // (2026-08-23 review Fix #1),故不变量成立:stop_inner 看到某
        // conv 的 abort flag 时,mirror_convs 必已含该 conv(若它是
        // 镜像 conv),不会误 abort 桌面在途 turn。
        handle.mirror_convs.lock().insert(conv_id.to_string());
        if let Migration::Keep = migration {
            return Some(MirrorBinding {
                chat_key,
                channel_instance: handle.session_binding_epoch.clone(),
            });
        }
        // 通知推送(即发即弃;失败不阻断镜像):迁移 = kaya 端新
        // 建了 session,首次绑定 = 桌面会话首次镜像到本聊天。
        // 文案按渠道 locale 快照出 zh/en(review Fix 2:原先硬编码中文,
        // 与 notify_text 同款 inline match)。
        // 2026-09-06(任务 7):Migrate 细分两种文案 —— migrated_from
        // 有值 = 只是换 chat 说话(「镜像绑定已切换到本会话」),无值
        // = 真正的新会话(「已开启新会话」)。
        let chat_id = chat_id_of(&chat_key).unwrap_or(&chat_key).to_string();
        let notice = mirror_notice_text(&handle.locale, &migration, migrated_from.is_some());
        let transport = handle.transport.clone();
        tokio::spawn(async move {
            let _ = transport.push_text(&chat_id, &notice).await;
        });
        Some(MirrorBinding {
            chat_key,
            channel_instance: handle.session_binding_epoch.clone(),
        })
    }

    /// IM 镜像降噪 ②(2026-10-07):llm_chat 的 watcher host 回合
    /// (ChatArgs.interaction_notice)确认扇出到镜像后调用,取消 notify()
    /// 为同一 (tab, kind) 事件登记的延迟通知 —— 同一事件只留回合镜像
    /// (UserEcho 摘要 + 回复卡),不再「通知 + 镜像」双发。kind 不匹配
    /// (waiting 回合不该吃掉 idle 通知)/ 无 pending / 渠道未运行 →
    /// false(no-op)。
    pub async fn consume_pending_notify(&self, tab_id: &str, kind: &str) -> bool {
        let rt = self.inner.runtime.lock().await;
        let Some(handle) = rt.as_ref() else {
            return false;
        };
        let mut map = handle.pending_notify.lock();
        let matched = map.get(tab_id).is_some_and(|p| p.kind == kind);
        if matched {
            if let Some(p) = map.remove(tab_id) {
                p.abort.abort();
            }
        }
        matched
    }

    /// 当前实例的 transport(镜像 sink / 通知推送用)。None = 未运行。
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn current_transport(&self) -> Option<Arc<dyn ChannelTransport>> {
        self.inner
            .runtime
            .lock()
            .await
            .as_ref()
            .map(|h| h.transport.clone())
    }

    /// 镜像开关即时状态。dispatch_inbound(Task 9)镜像判定与测试调用。
    pub fn mirror_enabled(&self) -> bool {
        self.inner.mirror_enabled.load(Ordering::Relaxed)
    }

    /// coding 模式总闸的共享 Arc(2026-09-15,远程访问 1-D):远程
    /// TurnConfig 注入同一个 Arc —— 桌面扳动 coding 开关(前端经
    /// channel_set_coding_mode 即时写入)下一远程 turn 生效,与 IM
    /// turn 的语义完全一致(快照语义,不是 turn 中断);远程 snapshot
    /// 帧的 coding_mode 投影也读这个 Arc。
    pub fn shared_coding_mode(&self) -> Arc<AtomicBool> {
        self.inner.coding_mode.clone()
    }

    /// 当前镜像 chat 的 session_key(Task 9 dispatch 镜像判定;
    /// Task 15 通知推送目标)。
    pub fn mirror_chat_key(&self) -> Option<String> {
        self.inner.last_chat.lock().clone()
    }

    /// 测试注入镜像开关(不经过 Tauri command 层)。
    #[cfg(test)]
    fn set_mirror_enabled_for_test(&self, enabled: bool) {
        self.inner.mirror_enabled.store(enabled, Ordering::Relaxed);
    }

    /// 测试装配带运行中镜像与可选会话绑定的 `ChannelState`（不依赖真实平台网关）。
    #[cfg(test)]
    pub(crate) async fn new_mirrored_for_test(
        dir: &std::path::Path,
        chat_key: &str,
        bound_conv: Option<&str>,
        transport: Arc<dyn ChannelTransport>,
    ) -> Self {
        let state = Self::new();
        state.set_mirror_enabled_for_test(true);
        let mut map = SessionMap::load(dir.join("sessions.json")).await;
        if let Some(conv_id) = bound_conv {
            map.put(chat_key, conv_id.to_string());
        }
        let (shutdown, shutdown_rx) = watch::channel(false);
        *state.inner.last_chat.lock() = Some(chat_key.to_string());
        let test_turn_cfg = kaya_core::channels::inbound::TurnConfig {
            turn_lifecycle: Arc::new(Default::default()),
            model: "test-model".into(),
            reasoning_model: None,
            thinking_enabled: false,
            api_key: "test-key".into(),
            base_url: "http://localhost:9".into(),
            locale: kaya_core::llm::locale::Locale::ZhCn,
            scrub_level: kaya_core::llm::scrub::ScrubLevel::Strict,
            trusted_root: dir.join(".kaya").to_string_lossy().into_owned(),
            search_cfg: None,
            coding_mode: Arc::new(AtomicBool::new(false)),
            terminal_history: kaya_core::pty::new_terminal_history_store(),
            terminal_writers: kaya_core::pty::TerminalWriterStore::new(),
            control_grants: kaya_core::llm::control_grants::new_control_grant_store(),
            config_edit_grants: kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
            shared_tasks: Arc::new(std::sync::RwLock::new(Vec::new())),
            tab_titles: kaya_core::channels::new_shared_tab_titles(),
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
        };
        struct TestHangingClient;
        #[async_trait::async_trait]
        impl LLMClient for TestHangingClient {
            async fn stream_chat(
                &self,
                _request: kaya_core::llm::client::ChatRequest,
                _abort: watch::Receiver<bool>,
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
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        let inject = InteractionInjectCtx {
            conversations: kaya_core::llm::conversation::ConversationStore::new_persistent(
                dir.join("convs-dummy"),
            )
            .await,
            dedup: Arc::new(Mutex::new(kaya_core::channels::dedup::MsgIdDedup::new(64))),
            cfg: test_turn_cfg,
            clients: Arc::new(|_| Arc::new(TestHangingClient)),
        };
        *state.inner.runtime.lock().await = Some(RuntimeHandle {
            kind: chat_key.split_once(':').expect("channel:chat").0.into(),
            session_revocation_gate: Arc::new(StdMutex::new(shutdown)),
            shutdown_rx,
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            abort_flags: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(map)),
            mirror_convs: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            transport,
            locale: "zh-CN".into(),
            inject,
            interaction_inject_fp: Arc::new(StdMutex::new(HashMap::new())),
            interaction_deferred: Arc::new(Mutex::new(std::collections::HashSet::new())),
            pending_notify: Arc::new(StdMutex::new(HashMap::new())),
            turn_serializer: Arc::new(ConvSerialize::default()),
            liveness: None,
            remote_pending: Arc::new(StdMutex::new(HashMap::new())),
            remote_card_epochs: Arc::new(StdMutex::new(HashMap::new())),
            early_resolved_cards: Arc::new(StdMutex::new(HashMap::new())),
            join: tokio::spawn(async {}),
        });
        state
    }

    /// interaction 事件 → 飞书主动通知(Task 16,2026-08-22 P3),watcher
    /// 事件循环在 `app.emit("tui:interaction", …)` 之后**直接 await**
    /// 调用(事件循环本身是 async;State 不用 move 进 'static task,
    /// `try_state` 的借用只到调用点为止)。内部做:mirror 开关检查 →
    /// kind 过滤(waiting/idle/agent_appeared/agent_exited)→ per
    /// (tab, kind) 冷却 → 文案(zh/en 按渠道 locale 快照)→ push_text
    /// (**spawn 即发即弃**,网络耗时绝不拖慢 watcher 2s 轮询节奏)。
    /// 全部失败静默(eprintln 边界日志),绝不影响 watcher 主链路。
    pub async fn notify_interaction(&self, payload: &TuiInteractionPayloadView) {
        self.inner.notify(payload).await;
    }
}

impl Inner {
    /// 通知核心逻辑(2026-08-22 P3)。顺序:mirror 开关 → 运行中检查 →
    /// kind 过滤 / 文案 → per (tab, kind) 冷却 → push_text(目标 =
    /// 当前镜像 chat)。每一层失败都只是 return / eprintln —— 通知是
    /// 「锦上添花」旁路,任何异常都不得影响 watcher 与 IM 主链路。
    ///
    /// 2026-08-28 host 注入:waiting / idle 且 coding 总闸开时,优先把
    /// 事件合成 host 消息注入绑定会话([`Inner::try_inject_interaction`]),
    /// 注入成功(含已登记延迟、指纹去重命中)即**不再 push** —— 同一事件
    /// 既 push 文本又起 LLM 回合是双倍打扰,而注入后 LLM 的回复会自然
    /// 发给 IM 用户;注入不了的:无绑定会话维持原 push 行为,桌面托管的
    /// 镜像 conv 自 2026-10-07(降噪 ②)起走 DeferPush —— 登记
    /// NOTIFY_DEFER 延迟通知,桌面 host 回合经镜像扇出到达即取消
    /// (consume_pending_notify),不再「通知 + 回合镜像」双发。
    /// busy / resolved 不注入(控制爆炸半径),push 语义不变。
    ///
    /// 立即注入路径不占 watcher 轮询节奏(review Important-2):闸判定
    /// 都是短临界区,真正重的 dispatch(handle_inbound 同步段含会话落盘
    /// I/O)由调用方 drop(runtime 锁)后 spawn 即发即弃,与下方 push
    /// 路径及 CardGrantResume dispatch task 同款模式。
    async fn notify(&self, view: &TuiInteractionPayloadView) {
        if view.agent_id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID {
            return;
        }
        // 镜像是全项目唯一「对话内容出本机」路径:开关关 → 绝不外推。
        if !self.mirror_enabled.load(Ordering::Relaxed) {
            return;
        }
        let rt = self.runtime.lock().await;
        let Some(handle) = rt.as_ref() else {
            return; // 渠道未运行
        };
        // 注入指纹清理(2026-08-28,必须在 kind 文案过滤**之前**):
        // resolved(菜单解除)/ busy(画面转忙)/ agent_exited(agent
        // 退出)到达 = 该 tab 此前报告的 waiting/idle 已作废,清掉注入
        // 去重指纹 —— 下一段新状态(即使画面摘要恰好相同)允许再报;
        // 已登记的延迟注入 fire 前发现指纹被清即放弃(Resolved 语义:
        // 菜单已解除就不补)。已知边角(接受):镜像开关关闭期间到达的
        // 这三类事件走不到这里(上面早退),残留指纹要等下一次状态作废
        // 类事件才清 —— 窗口内有冷却闸兜底,影响可忽略。
        if matches!(view.kind.as_str(), "resolved" | "busy" | "agent_exited") {
            handle
                .interaction_inject_fp
                .lock()
                .retain(|(_, tab), _| tab != &view.tab_id);
        }
        // kind 过滤内建在 notify_text(busy / resolved 等返回空串)。
        // 2026-09-06(任务 6):tab 展示名 = 前端推送的 pane 标题,缺失
        // 回退 id 前 8 位(此前是裸 UUID,用户无从辨认);冷却与注入
        // 去重仍按原始 tab_id(标题改名不影响去重语义)。
        let tab_label = tab_display(&self.tab_titles.read(), &view.tab_id);
        let text = notify_text(
            &handle.locale,
            &view.kind,
            &tab_label,
            &view.agent_id,
            &view.excerpt,
        );
        if text.is_empty() {
            return;
        }
        let Some(chat_key) = self.last_chat.lock().clone() else {
            return; // 还没有已知 chat(从未有准入通过的入站消息)
        };
        // per (tab, kind) 冷却:同 tab 同状态在窗口内只推一条,避免
        // agent 反复进入 waiting(如菜单闪烁)把 IM 刷成通知风暴。
        // 冷却是 push / 注入共用的一道闸(单点消费):一个事件无论走哪条
        // 路径,窗口内都不再来第二次。
        if !self.notify_cooldown.lock().should_fire(
            &view.tab_id,
            &view.kind,
            std::time::Instant::now(),
        ) {
            return;
        }
        // host 注入(2026-08-28):coding 模式共享总闸关时不注入,落回 push
        // (与桌面 codingMode.ts 判闸对齐:模式开关本身就是用户授权)。
        if matches!(view.kind.as_str(), "waiting" | "idle")
            && self.coding_mode.load(Ordering::Relaxed)
        {
            match self
                .try_inject_interaction(handle, &chat_key, view, &text)
                .await
            {
                // 已登记延迟 / 去重命中:不再 push(见头注释)。
                InjectDecision::Consumed => return,
                // 立即注入(review Important-2):闸 1-4 已过、句柄已克隆进
                // plan —— 先 drop runtime 锁再 spawn 即发即弃(对齐下方
                // push 路径),handle_inbound 的同步段(dedup / guard /
                // sessions / 会话落盘 I/O)不占 watcher 2s 轮询节奏。
                InjectDecision::DispatchNow(plan) => {
                    drop(rt);
                    spawn_interaction_dispatch(*plan);
                    return;
                }
                // 镜像 conv(2026-10-07,降噪 ②):不立即 push —— 登记
                // NOTIFY_DEFER 延迟通知;桌面 host 回合经镜像扇出到达
                // (llm_chat 调 consume_pending_notify)即取消,回合没来
                // 才补发。同一事件只留一条触达。
                InjectDecision::DeferPush => {
                    let pending = handle.pending_notify.clone();
                    let transport = handle.transport.clone();
                    let channel_kind = handle.kind.clone();
                    let tab_id = view.tab_id.clone();
                    let kind = view.kind.clone();
                    let chat_id = chat_id_of(&chat_key).unwrap_or(&chat_key).to_string();
                    drop(rt); // 延迟任务即发即弃,不占 watcher 轮询节奏
                    schedule_deferred_notify(
                        pending,
                        transport,
                        channel_kind,
                        tab_id,
                        kind,
                        chat_id,
                        text,
                        NOTIFY_DEFER,
                    );
                    return;
                }
                // 注入不了 → 落回原 push。
                InjectDecision::Push => {}
            }
        }
        let chat_id = chat_id_of(&chat_key).unwrap_or(&chat_key).to_string();
        let transport = handle.transport.clone();
        // R1 W2 节流键复合化需要渠道标识(detail.kind),锁内取出。
        let channel_kind = handle.kind.clone();
        drop(rt); // 网络推送不持 runtime 锁
                  // push 即发即弃(spawn 独立 task):notify_interaction 在 watcher
                  // 事件循环里直接 await,网络耗时绝不能占 2s 轮询的节奏;失败
                  // 不上抛。2026-08-31 review W2-4:失败除 stderr 外落 app_log
                  // (节流)—— Windows GUI 构建 stderr 无人接收,通知静默丢失
                  // 在该平台零观测。
        tokio::spawn(async move {
            if let Err(e) = transport.push_text(&chat_id, &text).await {
                eprintln!("[channel] interaction notify push failed: {e}");
                kaya_core::channels::log_channel_warn(
                    "interaction_notify_push_failed",
                    "interaction_notify_push_failed",
                    serde_json::json!({ "kind": channel_kind, "error": e }),
                )
                .await;
            }
        });
    }

    /// waiting / idle 事件 → 合成 host 消息注入活跃 IM 会话(2026-08-28)。
    /// 返回 [`InjectDecision`]:Consumed = 事件已被注入路径消费(已登记
    /// 延迟 / 指纹去重命中),调用方不再 push;Push = 注入不了,落回原
    /// push 行为;DispatchNow = 闸已过、立即注入所需的句柄已克隆进 plan,
    /// 调用方 drop(runtime 锁)后 spawn 即发即弃(review Important-2:
    /// dispatch 不持 runtime 锁 await)。
    ///
    /// 「绑定到该 tab 的活跃 IM 会话」的简化判定(有什么现成的用什么):
    /// Rust 侧没有 tab ↔ 会话的逐 tab 绑定状态(桌面 agentTarget 是前端
    /// 内存态,这里不可见),v1 渠道又是单活跃 chat —— 故目标取
    /// `last_chat`(与通知 push 同一目标)映射到的会话,事件来自哪个 tab
    /// 都报进这个会话(与桌面所有 tab 事件报进当前聊天会话同款语义)。
    ///
    /// 注入闸(按序):
    /// 1. chat_key 在 sessions 里有绑定会话(无 → 落 push);
    /// 2. 绑定 conv **不是**桌面托管的镜像 conv(mirror_convs):镜像 conv
    ///    由桌面 coding host 回合链路(codingMode.ts)负责感知,同一事件
    ///    两边各起一回合会 signal-prev 互踢。2026-10-07(降噪 ②)起这里
    ///    返回 DeferPush:通知改登记 NOTIFY_DEFER 延迟待发,桌面 host
    ///    回合经镜像扇出到达(llm_chat 消费 pending_notify)即取消,
    ///    不再「通知 push + 回合镜像」双发;回合没来(冷却 / busy /
    ///    host_turn_skipped)到点补发,不漏。
    /// 3. (chat, tab, 事件指纹) 去重:指纹 = kind + agent_id + excerpt,
    ///    已注入/已登记过 → 吞掉(事件 LLM 已知晓或即将知晓,再 push 同样
    ///    是双倍打扰);
    /// 4. 目标 conv 有在途回合(abort_flags 有条目)→ 登记延迟注入,等在
    ///    途回合结束再补(参照 CardGrantResume 的 deferred resume);否则
    ///    返回 DispatchNow 立即注入。
    ///
    /// 消费检测的取舍(参照 has_write_since 的思路,但没有现成台账):
    /// terminal_read 没有「读台账」可查,在途回合是否已自行看到画面无从
    /// 判定 —— 简化为**总是补**,host 文本里写明事件发生时间,宁多勿漏
    /// (多补的代价只是 LLM 再报告一次,漏报则是用户对 agent 状态零感知)。
    ///
    /// 已知竞态(review Minor-3,确认接受):闸 4 / deferred Fire 的
    /// abort_flags 检查与 dispatch 内 handle_inbound 注册新回合 abort
    /// 之间有窗口,窗口内到达的真实用户消息会被注入 signal 掉一个回合
    /// —— 详见 dispatch_interaction_host 头注释。
    async fn try_inject_interaction(
        &self,
        handle: &RuntimeHandle,
        chat_key: &str,
        view: &TuiInteractionPayloadView,
        fallback_text: &str,
    ) -> InjectDecision {
        // 闸 1:绑定会话。
        let Some(conv) = handle.sessions.lock().await.get(chat_key) else {
            return InjectDecision::Push; // 无绑定会话 → 维持 push
        };
        // 闸 2:桌面托管的镜像 conv 不注入(见头注释)。2026-10-07
        // (降噪 ②):不再落立即 push —— 同一事件前端 codingMode /
        // 时机询问会起 host 回合并经镜像扇出,这里登记延迟通知等消费。
        if handle.mirror_convs.lock().contains(&conv) {
            return InjectDecision::DeferPush;
        }
        // 渠道 kind 解析失败 = 实例句柄损坏,fail closed 落 push。
        let Ok(kind) = parse_channel_kind(&handle.kind) else {
            return InjectDecision::Push;
        };
        let Some(chat_id) = chat_id_of(chat_key).map(str::to_string) else {
            return InjectDecision::Push;
        };
        // 闸 3:指纹去重(检查与登记同一把锁,防并发双注入)。
        let fp = interaction_fingerprint(view);
        let fp_key = (chat_key.to_string(), view.tab_id.clone());
        {
            let mut fps = handle.interaction_inject_fp.lock();
            if fps.get(&fp_key).map(String::as_str) == Some(fp.as_str()) {
                return InjectDecision::Consumed; // 同指纹已注入/已登记:吞掉,不再 push
            }
            fps.insert(fp_key.clone(), fp.clone());
        }
        let text = interaction_host_text(
            &handle.locale,
            view,
            &tab_display(&self.tab_titles.read(), &view.tab_id),
        );
        // 闸 4:在途回合 → 延迟;否则立即注入(返回 plan 由调用方 spawn)。
        if handle.abort_flags.lock().await.contains_key(&conv) {
            // dkey 带事件指纹(review Important-1):等待期间到达的**不同
            // 指纹**事件(闸 3 已放行并覆写指纹表)必须能登记自己的
            // deferred task —— 若 key 只到 (chat, tab),后者 insert 返回
            // false 被静默吞掉(不注入也不 push),覆写的指纹还挡后续相同
            // 事件。带指纹后:同指纹重复事件仍被闸 3 / insert 去重;不同
            // 指纹各挂一个 task,旧 task 醒来发现指纹失配 → DropResolved
            // (最新事件赢,过期状态不补)。
            let dkey = format!("{chat_key}#{}#{fp}", view.tab_id);
            if handle
                .interaction_deferred
                .lock()
                .await
                .insert(dkey.clone())
            {
                let sessions = handle.sessions.clone();
                let abort_flags = handle.abort_flags.clone();
                let fps = handle.interaction_inject_fp.clone();
                let deferred_keys = handle.interaction_deferred.clone();
                let inject = InteractionInjectCtx {
                    conversations: handle.inject.conversations.clone(),
                    dedup: handle.inject.dedup.clone(),
                    cfg: handle.inject.cfg.clone(),
                    clients: handle.inject.clients.clone(),
                };
                let transport = handle.transport.clone();
                // 生命周期挂钩(同 deferred resume):本实例 stop/restart
                // (stop_inner 发 shutdown)时等待中的注入必须放弃 —— 已停止
                // 实例不得再经旧 transport 外发消息或跑 LLM turn。
                let shutdown = handle.shutdown_rx.clone();
                // 2026-09-06(任务 4/5):串行锁表与镜像复查句柄随 plan 走
                // (Fire 后 spawn 的 dispatch task 里做最后一刻复查);
                // shutdown 再克隆一份给 dispatch plan(本 task 的那份已
                // move 给 deferred_interaction_should_fire)。
                let shutdown_for_dispatch = handle.shutdown_rx.clone();
                let mirror_convs = handle.mirror_convs.clone();
                let serializer = handle.turn_serializer.clone();
                let chat_key_owned = chat_key.to_string();
                let tab_id = view.tab_id.clone();
                // Minor-5:登记时的目标 conv,Fire 时与 should_fire 实际
                // 解析到的 conv 比对,app_log 记 conv_changed。
                let registered_conv = conv.clone();
                let fallback = fallback_text.to_string();
                tokio::spawn(async move {
                    let (verdict, fired_conv) = deferred_interaction_should_fire(
                        &sessions,
                        &abort_flags,
                        &fps,
                        &chat_key_owned,
                        &tab_id,
                        &fp,
                        DEFERRED_INTERACT_MAX_WAIT,
                        shutdown,
                    )
                    .await;
                    deferred_keys.lock().await.remove(&dkey);
                    let mut log = serde_json::json!({
                        "event": if verdict == DeferredInteractVerdict::Fire { "interaction_inject_fired" } else { "interaction_inject_dropped" },
                        "reason": verdict.as_log_str(),
                        "tab_id": tab_id,
                    });
                    // Fire 时目标 conv 相对登记时是否已变化(等待期间镜像
                    // 迁移/换绑,should_fire 每 tick 重解析):documented
                    // limitation 维持(见 should_fire 头注释),字段仅供排障。
                    if let Some(fired) = &fired_conv {
                        log["conv_changed"] = serde_json::json!(fired != &registered_conv);
                    }
                    let _ = kaya_core::app_log::io::append_line("channel", "info", log).await;
                    match verdict {
                        DeferredInteractVerdict::Fire => {
                            spawn_interaction_dispatch(InteractionDispatch {
                                kind,
                                chat_id,
                                host_text: text,
                                fallback_text: fallback,
                                sessions,
                                inject,
                                abort_flags,
                                transport,
                                mirror_convs,
                                serializer,
                                shutdown: shutdown_for_dispatch,
                            });
                        }
                        // 指纹被清/被更新 = 状态已作废或有更新事件接管,
                        // 指纹表不归我们动;其余放弃路径(超时/停止/绑定
                        // 丢失)事件从未报告过,摘掉自己登记的指纹,允许
                        // 相同事件将来重试 —— 只摘值仍是本指纹的条目
                        // (等待期间可能有更新事件覆盖)。
                        DeferredInteractVerdict::DropResolved => {}
                        _ => {
                            let mut fps = fps.lock();
                            if fps.get(&fp_key).map(String::as_str) == Some(fp.as_str()) {
                                fps.remove(&fp_key);
                            }
                        }
                    }
                });
            }
            return InjectDecision::Consumed;
        }
        // 立即路径:句柄全部克隆进 plan,调用方 drop(runtime 锁)后
        // spawn 即发即弃(不占 watcher 2s 轮询节奏,见 notify)。
        InjectDecision::DispatchNow(Box::new(InteractionDispatch {
            kind,
            chat_id,
            host_text: text,
            fallback_text: fallback_text.to_string(),
            sessions: handle.sessions.clone(),
            inject: InteractionInjectCtx {
                conversations: handle.inject.conversations.clone(),
                dedup: handle.inject.dedup.clone(),
                cfg: handle.inject.cfg.clone(),
                clients: handle.inject.clients.clone(),
            },
            abort_flags: handle.abort_flags.clone(),
            transport: handle.transport.clone(),
            mirror_convs: handle.mirror_convs.clone(),
            serializer: handle.turn_serializer.clone(),
            shutdown: handle.shutdown_rx.clone(),
        }))
    }
}

/// watcher interaction 事件的通知视图(Task 16,2026-08-22 P3):只带
/// 通知需要的四个字段,避免 channel_tauri 反向依赖
/// interaction_watch_tauri 的 `TuiInteractionPayload`(其 kind 是
/// &'static str、还带菜单 options 字段,跨模块借用得不偿失)。
pub struct TuiInteractionPayloadView {
    /// watcher payload 的 kind 字符串(interaction_watch_tauri.rs 的
    /// match 逐臂构造):"waiting" | "resolved" | "idle" | "busy" |
    /// "agent_appeared" | "agent_exited" | "status_update"(2026-09-20
    /// 第七种)。通知只消费其中四种(见 [`notify_text`];status_update
    /// 与其余未知 kind 同走 fail-closed 空文本路径,不推送)。
    pub kind: String,
    pub tab_id: String,
    pub agent_id: String,
    /// 终端画面摘要;watcher 侧 emit 前已过 scrub_text(同一管道),
    /// 这里直接引用安全。
    pub excerpt: String,
}

/// per (tab_id, kind) 通知冷却表(Task 16,2026-08-22 P3)。key 是
/// (tab, kind) 二元组 —— 同 tab 的不同状态(如 waiting → idle)各自
/// 独立计时,互不误伤。条目只增不清:单渠道实例生命周期内 tab 数有界,
/// 泄漏可忽略;channel 重启即新开 Inner 自然清空。
#[derive(Default)]
struct NotifyCooldown {
    last: HashMap<(String, String), std::time::Instant>,
}

impl NotifyCooldown {
    /// 冷却窗口:waiting 60s(等输入是用户最该被提醒的,窗口最短
    /// 有界)/ idle 300s(「跑完了」不紧急,长窗口防空闲抖动反复报)/
    /// 上线、退出 30s(一次性事件,短窗口只防 ps 去抖期重复)。
    fn window_for(kind: &str) -> Duration {
        match kind {
            "waiting" => Duration::from_secs(60),
            "idle" => Duration::from_secs(300),
            _ => Duration::from_secs(30),
        }
    }

    /// 窗口外(或首次)→ 记录本次时间并放行;窗口内 → 拦截。
    fn should_fire(&mut self, tab: &str, kind: &str, now: std::time::Instant) -> bool {
        let key = (tab.to_string(), kind.to_string());
        match self.last.get(&key) {
            Some(prev) if now.duration_since(*prev) < Self::window_for(kind) => false,
            _ => {
                self.last.insert(key, now);
                true
            }
        }
    }
}

/// 通知文案(Task 16,2026-08-22 P3)。locale 是渠道启动时的语言快照
/// (RuntimeHandle.locale),英文判定统一走 [`locale_is_en`],其余中文。
/// 返回空串 = 该 kind 不通知(busy / resolved / 未知值 fail closed)。
///
/// kind 映射(interaction_watch_tauri.rs 事件循环的 payload 构造):
/// waiting(等输入)/ idle(空闲完成)/ agent_appeared(前台 agent
/// 上线)/ agent_exited(agent 退出)。excerpt 非空时追加一行引用。
fn notify_text(locale: &str, kind: &str, tab: &str, agent: &str, excerpt: &str) -> String {
    let en = locale_is_en(locale);
    let base = match (en, kind) {
        (false, "waiting") => format!("tab『{tab}』的 {agent} 在等你输入"),
        // 2026-09-01:idle 是启发式判定(静止 + 画面模式),措辞与桌面
        // hostIdle 的「似乎」对齐,不把启发式结论说成事实。
        (false, "idle") => format!("tab『{tab}』的 {agent} 似乎已完成当前任务(画面空闲)"),
        (false, "agent_appeared") => format!("tab『{tab}』的 {agent} 已上线"),
        (false, "agent_exited") => format!("tab『{tab}』的 {agent} 已退出"),
        (true, "waiting") => format!("{agent} in tab '{tab}' is waiting for your input"),
        (true, "idle") => format!(
            "{agent} in tab '{tab}' appears to have finished the current task (screen idle)"
        ),
        (true, "agent_appeared") => format!("{agent} came online in tab '{tab}'"),
        (true, "agent_exited") => format!("{agent} in tab '{tab}' exited"),
        _ => return String::new(), // busy / resolved / 未知 kind 不通知
    };
    if excerpt.is_empty() {
        base
    } else {
        format!("{base}\n> {excerpt}")
    }
}

/// 镜像迁移/绑定通知文案(review Fix 2,2026-08-22):locale 是渠道
/// 启动时的语言快照(RuntimeHandle.locale),英文判定统一走
/// [`locale_is_en`] —— 与 [`notify_text`] 同款。
/// Migrate = kaya 端新建了 session;其余(Bind)= 桌面会话首次镜像。
///
/// 2026-09-06(任务 7):Migrate 再细分 —— `switched` = true 表示本次
/// 迁移只是「换 chat 说话」(本 conv 此前绑在别的 chat,旧映射已随
/// 迁移删除),文案说「镜像绑定已切换到本会话」;false 是真正的
/// 新会话,维持「已开启新会话」。
fn mirror_notice_text(locale: &str, migration: &Migration, switched: bool) -> String {
    let en = locale_is_en(locale);
    match (en, migration, switched) {
        (false, Migration::Migrate, true) => "kaya 镜像绑定已切换到本会话,继续在当前上下文对话。",
        (false, Migration::Migrate, false) => "kaya 已开启新会话,后续消息进入新上下文。",
        (false, _, _) => "kaya 桌面会话已镜像到本聊天。",
        (true, Migration::Migrate, true) => {
            "kaya mirror binding has switched to this chat; the conversation continues in the current context."
        }
        (true, Migration::Migrate, false) => {
            "kaya started a new session; subsequent messages continue in the new context."
        }
        (true, _, _) => "kaya desktop session is now mirrored to this chat.",
    }
    .to_string()
}

/// 卡片决议确认文案(review Fix 2,2026-08-22):「✅ 已批准 /
/// 🚫 已拒绝」的 zh/en 双语版,en 文案与授权卡片按钮(Approve/Deny)
/// 对齐。locale 语义同 [`notify_text`] / [`mirror_notice_text`]。
fn card_confirm_text(locale: &str, allow: bool) -> &'static str {
    match (locale_is_en(locale), allow) {
        (false, true) => "✅ 已批准",
        (false, false) => "🚫 已拒绝",
        (true, true) => "✅ Approved",
        (true, false) => "🚫 Denied",
    }
}

/// 批准后自动补回合的载荷(2026-08-23 修复「飞书卡片授权不生效」)。
/// grant 已写入共享 store,但发起授权请求的那个 IM turn 早已结束
/// (工具返回 host marker → LLM 收场 → ChatFinished → writer 退出),
/// 不向会话追加新消息,agent loop 永远不知道要重试 —— 用户看到的就是
/// 「点了批准没反应」。桌面端同款修复是 controlGrants.ts 的
/// auto-resume(2026-08-17);IM 侧由 dispatch_card_action 返回本载荷,
/// 调用方合成一条 host 入站消息走 dispatch_inbound 补一轮 turn。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardGrantResume {
    pub chat_id: String,
    pub sender: String,
    pub text: String,
    /// TerminalWrite 决议携带 (tab_id, 决议时刻):延迟补回合据此识别
    /// 「在途回合已自行消费授权」(决议时刻之后该 tab 有成功写入 →
    /// 不再补)。ConfigEdit 无等价写入台账,恒为 None(在途回合结束
    /// 即补,重复补的代价只是 LLM 答一句「已修改过」)。
    pub write_watch: Option<(String, std::time::Instant)>,
    /// 远程终端写入授权的独立标识（`(device_id, grant_id)`），用于按 grant 独立去重，
    /// 避免同 chat 并发多笔远程授权互相吞掉。
    pub remote_grant_id: Option<String>,
    /// 原发起授权请求的对话 ID；续跑前核验当前 chat 绑定的会话仍为同一对话，
    /// 防止 `/new` 或会话切换后误将续跑注入到新对话。
    pub expected_conversation_id: Option<String>,
    /// 远程授权续跑的目标代际钉死信息；非 None 时在发起续跑回合前将
    /// `cfg.remote_bridge` 包装为 `GenerationPinnedRemoteBridge`。
    pub remote_target_pin: Option<PinnedRemoteTarget>,
    /// 发卡/登记时捕获的账号代际；续跑前与 `InboundRevocationGate` 提交点均须复验一致。
    pub captured_account_epoch: Option<u64>,
    /// 发卡/登记时捕获的会话绑定代际（若记录）。
    pub captured_binding_epoch: Option<u64>,
}

fn remote_grant_resume_text(
    locale: &str,
    grant_id: &str,
    device_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
) -> String {
    if locale_is_en(locale) {
        format!(
            "[host] The user has just approved sending input to remote instance (grant_id: {grant_id}, device_id: {device_id}, tab_id: \"{pane_id}\", agent_id: {agent_id}, generation: {generation}) via the IM grant card. Retry the write ONLY for this exact target instance (do not redirect to another device or generation); if the screen may have changed since, use terminal_read to confirm before acting."
        )
    } else {
        format!(
            "[host] 用户已在 IM 授权卡片上批准你向远程实例（grant_id: {grant_id}, device_id: {device_id}, tab_id:「{pane_id}」, agent_id: {agent_id}, generation: {generation}）发送输入。请仅针对该精确目标实例重试刚才因未授权被暂停的写入（不得改发到其他设备或代次）；若期间画面可能已变化，先用 terminal_read 确认再继续。"
        )
    }
}

fn conversation_reset_resume_dropped_text(locale: &str) -> &'static str {
    if locale_is_en(locale) {
        "⚠️ The conversation was reset or switched, so the prior authorization continuation was skipped instead of running in the new conversation."
    } else {
        "⚠️ 当前会话已重置或切换，已跳过旧授权的自动续跑，不会注入到新会话中。"
    }
}

const REMOTE_CARD_PENDING_MAX: usize = 256;
const EARLY_RESOLVED_CARDS_MAX: usize = 256;
const EARLY_RESOLVED_CARDS_TTL: Duration = Duration::from_secs(120);

fn remote_grant_summary(
    agent_id: &str,
    pane_id: &str,
    device_id: &str,
    generation: &str,
) -> String {
    format!("remote terminal_write {agent_id} @ {pane_id} ({device_id}, gen={generation})")
}

#[derive(Debug, Clone)]
pub(crate) struct PendingRemoteCardContext {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub chat_id: Option<String>,
    pub expected_conversation_id: Option<String>,
    pub open_message_id: Option<String>,
    pub operator_open_id: String,
    pub summary: String,
    pub created_at: std::time::Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct EarlyResolvedCardEntry {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub chat_id: Option<String>,
    pub resolved_text: String,
    pub recorded_at: std::time::Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapturedCardEpochs {
    pub account_epoch: u64,
    pub binding_epoch: u64,
}

pub(crate) type RemoteCardPendingMap = Arc<StdMutex<HashMap<String, PendingRemoteCardContext>>>;
pub(crate) type RemoteCardEpochMap = Arc<StdMutex<HashMap<String, CapturedCardEpochs>>>;
pub(crate) type EarlyResolvedCardsMap = Arc<StdMutex<HashMap<String, EarlyResolvedCardEntry>>>;

fn remote_pending_key(device_id: &str, grant_id: &str) -> String {
    format!("{device_id}:{grant_id}")
}

fn record_early_resolved_card_locked(
    early: &mut HashMap<String, EarlyResolvedCardEntry>,
    pending_key: String,
    entry: EarlyResolvedCardEntry,
) {
    let now = entry.recorded_at;
    early.retain(|_, v| now.saturating_duration_since(v.recorded_at) <= EARLY_RESOLVED_CARDS_TTL);
    while early.len() >= EARLY_RESOLVED_CARDS_MAX {
        let Some(oldest) = early
            .iter()
            .min_by_key(|(_, v)| v.recorded_at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        early.remove(&oldest);
    }
    early.insert(pending_key, entry);
}

#[cfg(test)]
fn record_pending_remote_card(
    map: &RemoteCardPendingMap,
    pending_key: String,
    ctx: PendingRemoteCardContext,
) {
    let mut guard = map.lock();
    let now = std::time::Instant::now();
    guard.retain(|_, v| now.saturating_duration_since(v.created_at) <= Duration::from_secs(3600));
    while guard.len() >= REMOTE_CARD_PENDING_MAX {
        let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, v)| v.created_at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        guard.remove(&oldest);
    }
    guard.insert(pending_key, ctx);
}

/// 飞书跨机授权卡发送生命周期钩子（原生 IM 回合与桌面镜像回合共用）：
/// 1. `on_sending`: 在发出 HTTP 请求前把卡片上下文预登记进 `remote_pending`（保留已有点击态）；
/// 2. `on_sent`: 按全局锁序（先 `remote_pending` 后 `early_resolved_cards`）检查早到结算：
///    命中精确五元组即刻移除并异步 PATCH 卡片终态，否则回填 `open_message_id`；
/// 3. `on_send_failed`: 仅在匹配五元组且尚未点击/无 `open_message_id` 时清理预登记条目。
struct FeishuRemoteGrantCardHook {
    remote_pending: RemoteCardPendingMap,
    remote_card_epochs: RemoteCardEpochMap,
    early_resolved_cards: EarlyResolvedCardsMap,
    transport: Arc<dyn ChannelTransport>,
    account_epoch: Arc<AtomicU64>,
    session_binding_epoch: Arc<AtomicU64>,
}

#[cfg(test)]
impl FeishuRemoteGrantCardHook {
    fn for_test(
        remote_pending: RemoteCardPendingMap,
        early_resolved_cards: EarlyResolvedCardsMap,
        transport: Arc<dyn ChannelTransport>,
    ) -> Self {
        Self {
            remote_pending,
            remote_card_epochs: Arc::new(StdMutex::new(HashMap::new())),
            early_resolved_cards,
            transport,
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl RemoteGrantCardHook for FeishuRemoteGrantCardHook {
    fn on_sending(&self, chat_id: &str, meta: &RemoteGrantCardMeta) {
        let key = remote_pending_key(&meta.device_id, &meta.grant_id);
        let captured = CapturedCardEpochs {
            account_epoch: self.account_epoch.load(Ordering::SeqCst),
            binding_epoch: self.session_binding_epoch.load(Ordering::SeqCst),
        };
        // 严格锁序：先 remote_pending，后 remote_card_epochs。
        let mut guard = self.remote_pending.lock();
        let mut epochs_guard = self.remote_card_epochs.lock();
        let now = std::time::Instant::now();
        guard.retain(|k, v| {
            let keep = now.saturating_duration_since(v.created_at) <= Duration::from_secs(3600);
            if !keep {
                epochs_guard.remove(k);
            }
            keep
        });
        if let Some(existing) = guard.get_mut(&key) {
            if existing.grant_id == meta.grant_id
                && existing.device_id == meta.device_id
                && existing.pane_id == meta.pane_id
                && existing.agent_id == meta.agent_id
                && existing.generation == meta.generation
            {
                if existing.chat_id.is_none() {
                    existing.chat_id = Some(chat_id.to_owned());
                }
                if existing.expected_conversation_id.is_none() {
                    existing.expected_conversation_id = meta.conversation_id.clone();
                }
                epochs_guard.entry(key).or_insert(captured);
                return;
            }
        }
        while guard.len() >= REMOTE_CARD_PENDING_MAX {
            let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            guard.remove(&oldest);
            epochs_guard.remove(&oldest);
        }
        epochs_guard.insert(key.clone(), captured);
        guard.insert(
            key,
            PendingRemoteCardContext {
                grant_id: meta.grant_id.clone(),
                device_id: meta.device_id.clone(),
                pane_id: meta.pane_id.clone(),
                agent_id: meta.agent_id.clone(),
                generation: meta.generation.clone(),
                chat_id: Some(chat_id.to_owned()),
                expected_conversation_id: meta.conversation_id.clone(),
                open_message_id: None,
                operator_open_id: String::new(),
                summary: remote_grant_summary(
                    &meta.agent_id,
                    &meta.pane_id,
                    &meta.device_id,
                    &meta.generation,
                ),
                created_at: now,
            },
        );
    }

    fn on_sent(&self, chat_id: &str, meta: &RemoteGrantCardMeta, message_id: String) {
        let key = remote_pending_key(&meta.device_id, &meta.grant_id);
        // 严格锁序：先 remote_pending，再 remote_card_epochs，后 early_resolved_cards
        // （与 resolve_remote_card_notice_with_early 一致）。
        let early_resolved_text = {
            let mut pending = self.remote_pending.lock();
            let mut epochs = self.remote_card_epochs.lock();
            let mut early = self.early_resolved_cards.lock();
            let now = std::time::Instant::now();
            early.retain(|_, v| {
                now.saturating_duration_since(v.recorded_at) <= EARLY_RESOLVED_CARDS_TTL
            });
            let early_matches = early.get(&key).is_some_and(|entry| {
                entry.grant_id == meta.grant_id
                    && entry.device_id == meta.device_id
                    && entry.pane_id == meta.pane_id
                    && entry.agent_id == meta.agent_id
                    && entry.generation == meta.generation
                    && entry.chat_id.as_deref().is_none_or(|c| c == chat_id)
            });
            if early_matches {
                let entry = early.remove(&key).expect("early_matches checked");
                if pending.get(&key).is_some_and(|ctx| {
                    ctx.grant_id == meta.grant_id
                        && ctx.device_id == meta.device_id
                        && ctx.pane_id == meta.pane_id
                        && ctx.agent_id == meta.agent_id
                        && ctx.generation == meta.generation
                }) {
                    pending.remove(&key);
                    epochs.remove(&key);
                }
                Some(entry.resolved_text)
            } else {
                if let Some(ctx) = pending.get_mut(&key) {
                    if ctx.grant_id == meta.grant_id
                        && ctx.device_id == meta.device_id
                        && ctx.pane_id == meta.pane_id
                        && ctx.agent_id == meta.agent_id
                        && ctx.generation == meta.generation
                        && ctx.chat_id.as_deref().is_none_or(|c| c == chat_id)
                    {
                        ctx.open_message_id = Some(message_id.clone());
                    }
                }
                None
            }
        };
        if let Some(resolved_text) = early_resolved_text {
            let transport = self.transport.clone();
            let chat_id = chat_id.to_owned();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = transport
                        .resolve_card_action(&chat_id, &message_id, &resolved_text)
                        .await
                    {
                        kaya_core::channels::log_channel_warn(
                            "remote_card_early_resolve_patch_failed",
                            "remote_card_early_resolve_patch_failed",
                            serde_json::json!({ "error": e }),
                        )
                        .await;
                    }
                });
            }
        }
    }

    fn on_send_failed(&self, chat_id: &str, meta: &RemoteGrantCardMeta) {
        let key = remote_pending_key(&meta.device_id, &meta.grant_id);
        let mut pending = self.remote_pending.lock();
        let mut epochs = self.remote_card_epochs.lock();
        let should_remove = pending.get(&key).is_some_and(|ctx| {
            ctx.grant_id == meta.grant_id
                && ctx.device_id == meta.device_id
                && ctx.pane_id == meta.pane_id
                && ctx.agent_id == meta.agent_id
                && ctx.generation == meta.generation
                && ctx.chat_id.as_deref().is_none_or(|c| c == chat_id)
                && ctx.operator_open_id.is_empty()
                && ctx.open_message_id.is_none()
        });
        if should_remove {
            pending.remove(&key);
            epochs.remove(&key);
        }
    }
}

fn peer_error_code_str(code: PeerErrorCode) -> &'static str {
    match code {
        PeerErrorCode::AccessDenied => "access_denied",
        PeerErrorCode::OutOfScope => "out_of_scope",
        PeerErrorCode::StaleInstance => "stale_instance",
        PeerErrorCode::Busy => "busy",
        PeerErrorCode::BadRequest => "bad_request",
        PeerErrorCode::Ambiguous => "ambiguous",
        PeerErrorCode::Internal => "internal",
    }
}

fn remote_grant_resolution_text(
    locale: &str,
    resolution: &PeerGrantResolution,
    summary: &str,
) -> (String, bool) {
    let en = locale_is_en(locale);
    match resolution {
        PeerGrantResolution::Approved => (
            format!("{}:{summary}", card_confirm_text(locale, true)),
            true,
        ),
        PeerGrantResolution::ApprovedAndExecuted => (
            if en {
                format!("✅ Approved & executed:{summary}")
            } else {
                format!("✅ 已批准并执行:{summary}")
            },
            false,
        ),
        PeerGrantResolution::Denied => (
            format!("{}:{summary}", card_confirm_text(locale, false)),
            false,
        ),
        PeerGrantResolution::Expired => (
            if en {
                format!("⚠️ Remote authorization expired:{summary}")
            } else {
                format!("⚠️ 远程授权请求已过期:{summary}")
            },
            false,
        ),
        PeerGrantResolution::WriteFailed {
            code: PeerErrorCode::Ambiguous,
        } => (
            if en {
                format!(
                    "⚠️ Remote write outcome uncertain ({}) — input may have already been delivered; inspect the remote screen before acting and do NOT blindly retry: {summary}",
                    peer_error_code_str(PeerErrorCode::Ambiguous)
                )
            } else {
                format!(
                    "⚠️ 远程写入结果不确定（{}）— 输入可能已送达远端，请先查看远端画面再决定下一步，切勿盲目重试：{summary}",
                    peer_error_code_str(PeerErrorCode::Ambiguous)
                )
            },
            false,
        ),
        PeerGrantResolution::WriteFailed { code } => (
            if en {
                format!(
                    "⚠️ Remote write failed ({}):{summary}",
                    peer_error_code_str(*code)
                )
            } else {
                format!("⚠️ 远程写入失败({}):{summary}", peer_error_code_str(*code))
            },
            false,
        ),
    }
}

/// 补回合 host 文案(zh/en,locale 语义同 [`card_confirm_text`])。
/// 内容对齐桌面 controlGrants auto-resume 的 hostGranted 与
/// configEditGrants 的 configEditHostGranted:告知授权已落定,请重试
/// 刚才因未授权被暂停的操作。
fn card_resume_text(locale: &str, decision: &GrantDecision) -> String {
    let en = locale_is_en(locale);
    match decision {
        GrantDecision::TerminalWrite {
            tab_id, agent_id, ..
        } => {
            if en {
                format!("[host] The user has just approved sending input to tab \"{tab_id}\" ({agent_id}) via the IM grant card. Retry the write that was paused for authorization; if the screen may have changed since, use terminal_read to confirm before acting.")
            } else {
                format!("[host] 用户已在 IM 授权卡片上批准你向 tab「{tab_id}」({agent_id})发送输入。请重试刚才因未授权被暂停的写入;若期间画面可能已变化,先用 terminal_read 确认再继续。")
            }
        }
        GrantDecision::RemoteTerminalWrite {
            grant_id,
            device_id,
            pane_id,
            agent_id,
            generation,
            ..
        } => remote_grant_resume_text(locale, grant_id, device_id, pane_id, agent_id, generation),
        GrantDecision::ConfigEdit { agent_id, keys, .. } => {
            if en {
                format!(
                    "[host] The user has just approved your edit to {agent_id}'s config (keys: {}) via the IM grant card. Retry the edit that was paused for authorization.",
                    keys.join(", ")
                )
            } else {
                format!(
                    "[host] 用户已在 IM 授权卡片上批准你修改 {agent_id} 的配置(键:{})。请重试刚才因未授权被暂停的修改。",
                    keys.join(", ")
                )
            }
        }
    }
}

/// 一次 turn 开始时的镜像解析结果(Task 6,2026-08-22)。Some = 本
/// conv 应当镜像到该 chat(Task 7 据此装配 FanoutSink)。
#[derive(Clone, Debug)]
pub struct MirrorBinding {
    /// session_key 复合键(「feishu:oc_x」),split 后取 chat_id 用。
    pub chat_key: String,
    /// 每次 channel_start 都会创建新的计数器，以 Arc 身份区分渠道实例。
    channel_instance: Arc<AtomicU64>,
}

/// 非飞书 IM 渠道（如 Slack / 企微）没有跨机授权卡续跑闭环；
/// 镜像出口同样过滤携带跨机字段的 `TuiControlGrantRequested`，避免发出无法完成确认/续跑的死授权卡片，
/// 同时放行本机终端授权卡。
struct NonFeishuRemoteGrantFilterSink {
    inner: Arc<dyn kaya_core::llm::agent_events::LlmEventSink>,
}

impl kaya_core::llm::agent_events::LlmEventSink for NonFeishuRemoteGrantFilterSink {
    fn emit(&self, event: kaya_core::llm::events::LlmEvent) {
        if matches!(
            &event,
            kaya_core::llm::events::LlmEvent::TuiControlGrantRequested {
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

/// 普通回合只在用户消息提交后装配；host 回合提前装配，按可见内容惰性建卡。
/// 开关、渠道实例或收件人已变化时跳过本轮镜像。
pub async fn build_mirror_sink(
    state: &ChannelState,
    binding: &MirrorBinding,
    lazy_start: bool,
) -> Option<Arc<dyn kaya_core::llm::agent_events::LlmEventSink>> {
    // 2026-08-23 review:binding 在 llm_chat 步骤 2.5 解析、emit 时才
    // 消费,中间隔着 prefetch(秒级)—— 窗口内镜像开关被关时应尊重
    // 即时开关状态,不向 IM 扇出(镜像是对话内容出本机的唯一路径,
    // 开关语义从严)。旧路径(emit 时解析 binding)天然带此语义,
    // 步骤 2.5 上移后在这里补回。
    if !state.mirror_enabled() {
        return None;
    }
    let (
        kind,
        transport,
        remote_pending,
        remote_card_epochs,
        early_resolved_cards,
        account_epoch,
        session_binding_epoch,
    ) = {
        let rt = state.inner.runtime.lock().await;
        let handle = rt.as_ref()?;
        // 预取期间可能更换渠道或收到另一条准入消息，不能沿用旧目标。
        if !state.mirror_enabled()
            || !Arc::ptr_eq(&binding.channel_instance, &handle.session_binding_epoch)
            || state.mirror_chat_key().as_ref() != Some(&binding.chat_key)
            || !binding.chat_key.starts_with(&format!("{}:", handle.kind))
        {
            return None;
        }
        (
            handle.kind.clone(),
            handle.transport.clone(),
            handle.remote_pending.clone(),
            handle.remote_card_epochs.clone(),
            handle.early_resolved_cards.clone(),
            handle.account_epoch.clone(),
            handle.session_binding_epoch.clone(),
        )
    };
    let chat_id = chat_id_of(&binding.chat_key)?.to_string();
    let (tx, rx) = mpsc::unbounded_channel();
    if !lazy_start {
        // Start 与回显、正文和终态共用同代次 FIFO。桌面提交不等待 IM 网络，
        // writer 则必须等 Start 登记完成，避免后续更新被渠道的代次守卫丢弃。
        tx.send(SinkItem {
            update: OutboundUpdate::Start,
            remote_grant_meta: None,
        })
        .ok()?;
    }
    let raw_sink: Arc<dyn kaya_core::llm::agent_events::LlmEventSink> =
        ChannelEventSink::with_tab_titles(tx, state.inner.tab_titles.clone());
    let is_feishu = parse_channel_kind(&kind) == Ok(ChannelKind::Feishu);
    let sink: Arc<dyn kaya_core::llm::agent_events::LlmEventSink> = if is_feishu {
        raw_sink
    } else {
        Arc::new(NonFeishuRemoteGrantFilterSink { inner: raw_sink })
    };
    let grant_hook: Option<Arc<dyn RemoteGrantCardHook>> = if is_feishu {
        Some(Arc::new(FeishuRemoteGrantCardHook {
            remote_pending,
            remote_card_epochs,
            early_resolved_cards,
            transport: transport.clone(),
            account_epoch,
            session_binding_epoch,
        }))
    } else {
        None
    };
    let generation = next_generation();
    let transport: Arc<dyn ChannelTransport> = if lazy_start {
        Arc::new(kaya_core::channels::outbound::LazyStartTransport::new(
            transport, generation,
        ))
    } else {
        transport
    };
    spawn_writer_with_grant_hook(
        transport,
        chat_id,
        generation,
        rx,
        Duration::from_secs(1),
        grant_hook,
    );
    Some(sink)
}

// ─── 纯函数 helper(单测覆盖) ──────────────────────────────────────────────

/// per-chat 合成回合串行锁表(2026-09-06,H3/H6 修复)。
///
/// 背景(H3):卡片批准补回合的去重 key 是 (chat, tab) —— 两张不同
/// tab 的授权卡都在在途回合期间批准时,两个 deferred task 会在同一
/// 轮询窗口都判 Fire,两个补回合经 handle_inbound signal-prev 互踢
/// 掉一个(用户点了两次批准,一次静默无效)。修法:同一 chat 的补
/// 回合 / interaction host 注入**一个落定再跑下一个** —— Fire 路径
/// 先拿本表的 per-chat 锁,锁内复查在途(上一个补回合的 dispatch
/// 已同步完成 abort 注册,这里必然能读到)再 dispatch,dispatch
/// 全程持锁。
///
/// 条目只增不删:单实例生命周期内 chat 数有界(v1 单活跃 chat),
/// 每条目只是一对 Arc,泄漏可忽略;渠道重启即新开实例自然清空。
#[derive(Default)]
struct ConvSerialize {
    locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl ConvSerialize {
    /// 取某 chat(session_key 复合键)的串行锁;无则创建。
    fn lock_for(&self, chat_key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock();
        locks
            .entry(chat_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

/// 卡片回调幂等去重(2026-09-06,任务 3a):回调重投 / 双击只生效
/// 一次(确认文本也只发一次)。key 优先平台回调令牌(event.token,
/// 每次回调唯一);缺失时回退 (open_message_id, fingerprint) 复合
/// —— 同一张卡的同一按钮复合不变(双击/重投去重),LLM 重试重新
/// 发的卡片是新 message_id,不误伤「批准后再次请求」的正当回调。
#[derive(Default)]
pub(crate) struct CardActionDedup {
    seen: HashMap<String, std::time::Instant>,
}

/// 回调去重窗口(5 分钟):平台重投在秒级,双击在毫秒内,5 分钟
/// 足够覆盖且不会误伤「同一授权 5 分钟后重发新卡」。
const CARD_ACTION_DEDUP_WINDOW: Duration = Duration::from_secs(5 * 60);
/// 表防御性封顶:回调体量极小,超限整表清零重计(同 WARN_THROTTLE 先例)。
const CARD_ACTION_DEDUP_CAP: usize = 256;

impl CardActionDedup {
    /// 组装去重 key(token 优先;否则 open_message_id + fingerprint)。
    fn key_for(action: &CardAction) -> String {
        match &action.token {
            Some(t) => format!("tok:{t}"),
            None => format!(
                "fp:{}:{}",
                action.open_message_id.as_deref().unwrap_or("-"),
                action.fingerprint
            ),
        }
    }

    /// 首次见放行并登记;窗口内重复返回 false(纯判定注入 now 可单测,
    /// 照 warn_throttle_should_fire 先例)。顺带清过期条目防表膨胀。
    fn check_and_record(&mut self, key: &str, now: std::time::Instant) -> bool {
        self.seen
            .retain(|_, t| now.duration_since(*t) < CARD_ACTION_DEDUP_WINDOW);
        if self.seen.contains_key(key) {
            return false;
        }
        if self.seen.len() >= CARD_ACTION_DEDUP_CAP {
            self.seen.clear();
        }
        self.seen.insert(key.to_string(), now);
        true
    }
}

// tab 展示名(任务 6)的实现在 kaya_core::channels::tab_display
// (2026-10-01 收编:授权卡片 detail 组装在 kaya-core,同一回退语义
// 只留一份 —— 前端推送标签优先,缺失回退 tab id 前 8 位);本文件经
// 顶部 use 引入,通知 / host 注入文本的调用点不变。

/// kind 字符串 → 渠道枚举。未知值拒绝(fail closed,不猜)。
/// 有意只收 feishu / wecom / slack(IM 渠道启动需要平台凭据,
/// remote 无 bot 可启动;与 ChannelKind::from_str 不是同一契约)。
fn parse_channel_kind(kind: &str) -> Result<ChannelKind, String> {
    match kind {
        "feishu" => Ok(ChannelKind::Feishu),
        "wecom" => Ok(ChannelKind::Wecom),
        "slack" => Ok(ChannelKind::Slack),
        other => Err(format!(
            "unknown channel kind: {other:?} (expected \"feishu\" | \"wecom\" | \"slack\")"
        )),
    }
}

/// keychain account 名(secret_tauri.rs `ALLOWED_SECRET_KEYS` 白名单项,
/// 与前端 src/lib/secrets.ts 的常量一一对应)。
fn secret_key_for(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Feishu => "channel_feishu_app_secret",
        ChannelKind::Wecom => "channel_wecom_secret",
        ChannelKind::Slack => "channel_slack_bot_token",
        // remote 无 channel secret;channel_start 的 kind 只经
        // parse_channel_kind 构造(feishu|wecom|slack),不可达。
        ChannelKind::Remote => unreachable!("remote channel has no secret key"),
    }
}

/// Slack 的 app-level token(xapp-…,Socket Mode 连接凭证)。bot token 走
/// secret_key_for 主通道;这个 key 只在 channel_start 的 slack 分支读取。
pub(crate) const SLACK_APP_TOKEN_KEY: &str = "channel_slack_app_token";

/// locale 字符串是否英文(review Fix,2026-08-23 统一判定):wire 约定
/// "zh-CN" | "en";宽松匹配 `starts_with("en")` 兼容 "en-US" 等变体。
/// 此前 parse_locale 只认精确 "en" 而通知/卡片区各文案用
/// `starts_with("en")`,"en-US" 会在两处得出不同语言 —— 统一走本函数。
fn locale_is_en(locale: &str) -> bool {
    locale.starts_with("en")
}

/// locale wire 值解析:英文([`locale_is_en`])→ En,其余(含 "zh-CN" /
/// 空串 / 未知值)兜底 `Locale::default()` = ZhCn(与 ChatOptions.locale
/// 缺省语义一致)。
fn parse_locale(s: &str) -> Locale {
    if locale_is_en(s) {
        Locale::En
    } else {
        Locale::ZhCn
    }
}

/// 准入判定:sender 必须逐字出现在 allowlist(spec §3.3;平台 id 本身
/// 大小写敏感,不做归一化)。抽纯函数便于单测。
fn sender_allowed(allowlist: &[String], sender: &str) -> bool {
    allowlist.iter().any(|a| a == sender)
}

/// 镜像绑定迁移判定(Task 6,2026-08-22):bound = sessions 里该 chat
/// 当前绑定的 conv,current = 本 turn 的 conv。抽纯函数让迁移矩阵
/// 可离线单测(真异步路径由 mirror_on_turn_start 的 runtime 测试覆盖)。
#[derive(Debug, PartialEq, Eq)]
enum Migration {
    /// 绑定到别的 conv → 原子迁移到本 conv + 通知「已开启新会话」。
    Migrate,
    /// 已绑定本 conv → 不动。
    Keep,
    /// 尚无绑定 → 建立绑定 + 通知「已镜像到本聊天」。
    Bind,
}

fn decide_migration(bound: Option<&str>, current: &str) -> Migration {
    match bound {
        None => Migration::Bind,
        Some(b) if b == current => Migration::Keep,
        Some(_) => Migration::Migrate,
    }
}

/// 从 session_key 复合键(「渠道:chat_id」)取 chat_id 段(fix round 1
/// Minor-1:mirror_on_turn_start 与 build_mirror_sink 统一走这里,
/// 不再一处 unwrap_or 兜底、一处 `?`)。chat_id 本身不含「:」。
fn chat_id_of(chat_key: &str) -> Option<&str> {
    chat_key.split(':').nth(1)
}

/// sessions 映射落盘路径(spec:`~/.kaya/channels/sessions.json`)。
/// 抽纯函数 + tripwire 测试:2026-08-22 曾把 `.kaya` 漏掉,sessions.json
/// 落到 `~/channels/` 逃出 ~/.kaya 隐私边界 —— 这条测试锁死路径形状。
/// pub(crate)(2026-09-15,远程 1-D):remote_tauri 与 IM 共用同一张
/// sessions.json(remote: 前缀隔离),路径解析不复制第二份。
pub(crate) fn sessions_path_for(home: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(format!(
        "{}/.kaya/channels/sessions.json",
        home.trim_end_matches('/')
    ))
}

/// Slack 没有 app_id，须一并绑定实际 bot 凭据。任何换号、换 bot 或调整准入
/// 名单均不继承其他身份的目标。字段按长度分隔，文件名和日志不含原文。
fn mirror_path_for(
    home: &str,
    account: [u8; 32],
    kind: ChannelKind,
    app_id: &str,
    secret: &str,
    allowlist: &[String],
) -> Option<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    if secret.trim().is_empty() || allowlist.is_empty() {
        return None;
    }
    let mut hash = Sha256::new().chain_update(account);
    for value in [kind.as_str(), app_id, secret]
        .into_iter()
        .chain(allowlist.iter().map(String::as_str))
    {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    kaya_core::channels::mirror_target::binding_path(
        std::path::Path::new(home),
        hash.finalize().into(),
    )
}

async fn initial_mirror_chat(path: Option<&std::path::Path>, kind: &str) -> Option<String> {
    let key = kaya_core::channels::mirror_target::load_mirror_chat(path?).await?;
    let (prefix, id) = key.split_once(':')?;
    (prefix == kind && !id.trim().is_empty() && !id.contains(':')).then_some(key)
}

/// 飞书平台侧只读自检(2026-08-22 排障,channel_start 7.5 调用):
/// 用启动凭据打两个 API,把「WS 连上但收不到事件」的候选根因暴露出来。
///
/// 1. `bot/v3/info` → 在线身份(应用名 / bot open_id):发消息发给了
///    旧扫码建的**别的** bot 时,这里显示的名字能对上号;
/// 2. `im/v1/chats` → `im:message` 权限是否开通:未开通时错误码
///    (99991672 类)直接打出来,省得用户猜。
///
/// 隐私约定:secret 只进 token 请求 body;tenant_access_token 与 secret
/// 一律不打日志(只打 code / msg / app_name / open_id)。任何一步失败
/// 仅记录后返回,不向上传播。
/// 2026-09-06(任务 8):输出从纯 stderr 升级为 stderr + app_log 双写
/// (probe_note)—— Windows GUI 构建 stderr 无人接收,probe 是该
/// 平台上「连上但收不到事件」的唯一观测。
async fn probe_feishu_platform(app_id: &str, app_secret: &str) {
    probe_feishu_platform_at("https://open.feishu.cn/open-apis", app_id, app_secret).await;
}

async fn probe_feishu_platform_at(base: &str, app_id: &str, app_secret: &str) {
    // 应用级代理(2026-10-30):REST 自检出口走代理感知构造器;运行态
    // 不可用 → 记录固定文案后返回(fail closed,不静默直连)。
    let make_http = || {
        kaya_core::net::proxy_reqwest::build_reqwest12_for(
            kaya_core::net::proxy::ProxyScope::Channels,
            reqwest::Client::builder().timeout(Duration::from_secs(15)),
        )
    };
    let http = match make_http() {
        Ok(h) => h,
        Err(_) => {
            probe_note(
                "build",
                kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE,
            )
            .await;
            return;
        }
    };
    // 1. tenant_access_token(响应里的 token 绝不落日志)。
    let tok: serde_json::Value = match http
        .post(format!("{base}/auth/v3/tenant_access_token/internal"))
        .json(&serde_json::json!({"app_id": app_id, "app_secret": app_secret}))
        .send()
        .await
    {
        Ok(r) => r.json().await.unwrap_or_default(),
        Err(e) => {
            probe_note("token", &format!("token request failed: {e}")).await;
            return;
        }
    };
    let tok_code = tok.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if tok_code != 0 {
        probe_note(
            "token",
            &format!(
                "tenant_access_token failed: code={} msg={:?}",
                tok_code,
                tok.get("msg").and_then(|m| m.as_str()).unwrap_or_default()
            ),
        )
        .await;
        return;
    }
    let Some(token) = tok.get("tenant_access_token").and_then(|t| t.as_str()) else {
        probe_note("token", "token response missing tenant_access_token").await;
        return;
    };
    // 前一个HTTP/日志等待结束后重新选择出口,不能跨探测步骤冻结代理。
    let http = match make_http() {
        Ok(http) => http,
        Err(_) => {
            probe_note(
                "build",
                kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE,
            )
            .await;
            return;
        }
    };
    // 2. 在线身份:核对「用户发消息的那个 bot」是不是本应用。
    match http
        .get(format!("{base}/bot/v3/info"))
        .bearer_auth(token)
        .send()
        .await
    {
        Ok(r) => {
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            probe_note(
                "bot_info",
                &format!(
                    "bot identity code={} app_name={:?} bot_open_id={:?}",
                    v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1),
                    v.pointer("/bot/app_name")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default(),
                    v.pointer("/bot/open_id")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default(),
                ),
            )
            .await;
        }
        Err(e) => probe_note("bot_info", &format!("bot/v3/info request failed: {e}")).await,
    }
    // 前一个HTTP/日志等待结束后重新选择出口,不能跨探测步骤冻结代理。
    let http = match make_http() {
        Ok(http) => http,
        Err(_) => {
            probe_note(
                "build",
                kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE,
            )
            .await;
            return;
        }
    };
    // 3. im:message 权限探测:code != 0 即权限未开通(或范围不符)。
    match http
        .get(format!("{base}/im/v1/chats?page_size=1"))
        .bearer_auth(token)
        .send()
        .await
    {
        Ok(r) => {
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            probe_note(
                "im_scope",
                &format!(
                    "im/v1/chats code={} msg={:?} (code=0 表示 im:message 权限已开通)",
                    v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1),
                    v.get("msg").and_then(|m| m.as_str()).unwrap_or_default(),
                ),
            )
            .await;
        }
        Err(e) => probe_note("im_scope", &format!("im/v1/chats request failed: {e}")).await,
    }
}

/// probe 输出统一出口(2026-09-06,任务 8):stderr + app_log 双写
/// (此前只 eprintln,Windows GUI 构建零观测)。probe 每次 start 至多
/// 一次,量小不节流;落盘失败静默(日志绝不能影响启动主链路)。
async fn probe_note(step: &str, detail: &str) {
    eprintln!("[channel] feishu probe: {step}: {detail}");
    let _ = kaya_core::app_log::io::append_line(
        "channel",
        "info",
        serde_json::json!({ "event": "feishu_probe", "step": step, "detail": detail }),
    )
    .await;
}

/// 入站 dispatch:准入过滤 + `handle_inbound` 接线。从 channel_start 的
/// 循环体抽出(final review F3②)—— allowlist 是安全不变量(spec §3.3),
/// 独立成函数让「陌生 sender 在任何副作用之前被拦下」可离线单测:
/// 名单外消息直接丢弃(只记 sender 长度,不可信字符串不入日志),不建
/// conversation、不进 LLM、不写会话映射。
/// handle_inbound 的错误不拖垮 dispatch task:stderr + app_log(节流)
/// 留痕,并尽力向该 chat 补发「请重发」提示(2026-08-31 review
/// W2-4/W2-8;此前只 eprintln,Windows GUI 构建零观测、用户无感知)。
/// 注(2026-08-31 review R1 W2):handle_inbound 当前**事实上
/// infallible**(函数体无 Err 返回路径,见其签名注释),下方 Err 分支
/// 是防御性预留 —— 未来接入会失败的步骤(sessions IO 等)时此接线
/// 即生效。turn 阶段的真实失败已由 run_im_turn 的 catch_unwind →
/// ChatFinished(error) 覆盖,不依赖本分支。
///
/// Task 9(2026-08-22 飞书 → 桌面反向):镜像 chat 的 IM turn 事件
/// 扇出到 WebView —— 镜像开且本消息 chat 是镜像目标(last_chat 复合
/// 键相等)时构造 TauriLlmEventSink 传入 handle_inbound,其余 None。
/// 判定在准入通过、last_chat 跟随本消息之后,与桌面 → IM 方向
/// (mirror_on_turn_start 读同一 last_chat)对称。泛型 R 让测试可传
/// `AppHandle<MockRuntime>`(mock_app 先例:app_info.rs)。
#[allow(clippy::too_many_arguments)]
async fn dispatch_inbound<R: tauri::Runtime>(
    msg: InboundMessage,
    allowlist: &[String],
    app: &AppHandle<R>,
    state: &ChannelState,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: AbortFlags,
    cfg: TurnConfig,
    clients: ClientFactory,
    transport: Arc<dyn ChannelTransport>,
) {
    let _ = dispatch_inbound_inner(
        msg,
        allowlist,
        app,
        state,
        sessions,
        conversations,
        dedup,
        abort_flags,
        cfg,
        clients,
        transport,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_inbound_inner<R: tauri::Runtime>(
    msg: InboundMessage,
    allowlist: &[String],
    app: &AppHandle<R>,
    state: &ChannelState,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: AbortFlags,
    cfg: TurnConfig,
    clients: ClientFactory,
    transport: Arc<dyn ChannelTransport>,
) -> Result<(), String> {
    // 入站事件到达本层 = 平台确实把事件推下来了(2026-08-22 排查
    // 「WS 连上但飞书不推事件」与「根本没连上」的判别依据);只记
    // sender 长度,不可信字符串不入日志(与本函数既有约定一致)。
    eprintln!(
        "[channel] inbound event arrived: kind={:?} sender_len={}",
        msg.kind,
        msg.sender.len()
    );
    if !sender_allowed(allowlist, &msg.sender) {
        eprintln!(
            "[channel] dropped inbound message from non-allowlisted sender (len={})",
            msg.sender.len()
        );
        // 2026-09-06(任务 8):丢弃计数(channel_status 观测)。
        state
            .inner
            .dropped_not_allowlisted
            .fetch_add(1, Ordering::Relaxed);
        // 2026-08-31 review W2-4:再落 app_log(节流)—— Windows GUI
        // 构建 stderr 无人接收;「渠道在跑但陌生人消息没反应」类排查
        // 在该平台需要留痕。仍只记 sender 长度,不可信字符串不入日志。
        kaya_core::channels::log_channel_warn(
            "inbound_dropped_not_allowlisted",
            "inbound_dropped_not_allowlisted",
            serde_json::json!({
                "kind": msg.kind.as_str(),
                "sender_len": msg.sender.len(),
            }),
        )
        .await;
        return Ok(());
    }
    // 与新实例恢复串行，避免旧入站跨过停机后覆盖新渠道的目标或文件。
    let new_chat_key = session_key(msg.kind, &msg.chat_id);
    {
        let _io = state.inner.mirror_io.lock().await;
        let path = {
            let _live = match &cfg.inbound_gate {
                Some(gate) => Some(gate.lock_if_live().ok_or("remote_shutdown")?),
                None => None,
            };
            *state.inner.last_chat.lock() = Some(new_chat_key.clone());
            state.inner.mirror_path.lock().clone()
        };
        let changed = state.inner.mirror_persisted.lock().as_ref() != Some(&new_chat_key);
        if let Some(path) = path.filter(|_| changed) {
            if kaya_core::channels::mirror_target::save_mirror_chat(&path, &new_chat_key)
                .await
                .is_ok()
            {
                *state.inner.mirror_persisted.lock() = Some(new_chat_key.clone());
            } else {
                kaya_core::channels::log_channel_warn(
                    "mirror_persist_failed",
                    "mirror_persist_failed",
                    serde_json::json!({}),
                )
                .await;
            }
        }
    }
    // Task 9 镜像判定:last_chat 刚跟随本消息,故镜像开时本 turn 即
    // 镜像 turn(飞书用户的输入实时出现在桌面聊天面板)。
    let mirror_ui: Option<Arc<dyn LlmEventSink>> = if state.mirror_enabled()
        && state.mirror_chat_key().as_deref() == Some(new_chat_key.as_str())
    {
        Some(Arc::new(TauriLlmEventSink::new(app.clone())))
    } else {
        None
    };
    // 2026-08-31 review W2-8:失败提示需要 chat_id 与渠道标识,在
    // msg 被 move 进 handle_inbound 之前取出;locale 快照(R1 W2 双语
    // 提示)同理,取 TurnConfig.locale(channel_start 时 args.locale
    // 的快照,与 notify_text / card_confirm_text 语义一致)。
    let chat_id_for_notice = msg.chat_id.clone();
    let kind_for_notice = msg.kind;
    let locale_for_notice = cfg.locale;
    let gate_for_notice = cfg.inbound_gate.clone();
    // 防御性接线(review R1 W2) + #18 细化分流：
    // - conversation_changed：原会话已切换/清空，发送会话重置跳过续跑提示（不发通用错误）；
    // - remote_shutdown / channel_stopped：静默返回，不发通用失败噪声。
    if let Err(e) = handle_inbound(
        msg,
        sessions,
        conversations,
        dedup,
        abort_flags,
        cfg,
        clients,
        transport.clone(),
        mirror_ui,
    )
    .await
    {
        if e == "conversation_changed" {
            kaya_core::channels::log_channel_warn(
                "grant_resume_conversation_changed",
                "grant_resume_conversation_changed",
                serde_json::json!({
                    "kind": kind_for_notice.as_str(),
                    "chat_id": chat_id_for_notice,
                }),
            )
            .await;
            if !gate_for_notice.as_ref().is_some_and(|g| g.is_revoked()) {
                let locale_str = match locale_for_notice {
                    Locale::En => "en",
                    Locale::ZhCn => "zh-CN",
                };
                let _ = transport
                    .push_text(
                        &chat_id_for_notice,
                        conversation_reset_resume_dropped_text(locale_str),
                    )
                    .await;
            }
            return Err(e);
        }
        if e == "remote_shutdown" || e == "channel_stopped" {
            return Err(e);
        }
        eprintln!("[channel] handle_inbound failed: {e}");
        // W2-4:app_log 留痕(节流)。错误文本是内部拼装(无消息正文)。
        kaya_core::channels::log_channel_warn(
            "handle_inbound_failed",
            "handle_inbound_failed",
            serde_json::json!({
                "kind": kind_for_notice.as_str(),
                "chat_id": chat_id_for_notice,
                "error": e,
            }),
        )
        .await;
        // W2-8:断线/处理失败期间入站消息对用户的可见性 —— 飞书恒
        // 200 ACK 是协议约束(不改),平台侧消息已「送达」,不主动告知
        // 用户感知就是消息被吞。
        spawn_inbound_failure_notice(
            transport.clone(),
            kind_for_notice,
            chat_id_for_notice,
            locale_for_notice,
        );
        return Err(e);
    }
    Ok(())
}

/// WsInbound::Unsupported 接线(2026-09-06,任务 1):消息事件本身合法
/// 但类型无法提取文本(图片 / 文件 / 合并转发 / 表情等)—— 此前这类
/// 消息被静默丢弃,用户视角是「机器人挂了」。处理链:
/// 准入过滤(与 Message 同闸,逐字 allowlist;非准入静默丢 +
/// dropped_not_allowlisted 计数,安全不变量)→ dedup(msg_id 非空时,
/// 断线重投不重复提示)→ per-(chat, msg_type) 冷却(5 分钟,断线
/// 重投风暴 / 用户连发不刷屏)→ push_text 提示文案(双语)。
/// 留痕:推送成功记一条 info 级 app_log(冷却闸保证低频);推送失败
/// 走 log_channel_warn 节流。
async fn dispatch_unsupported(
    u: UnsupportedContent,
    allowlist: &[String],
    state: &ChannelState,
    dedup: Arc<Mutex<MsgIdDedup>>,
    transport: Arc<dyn ChannelTransport>,
    locale: Locale,
) {
    // 准入(安全不变量,与 dispatch_inbound 同闸):非准入静默丢,
    // 只记 sender 长度,不回复(回复会向陌生人证实 bot 在线)。
    if !sender_allowed(allowlist, &u.sender) {
        eprintln!(
            "[channel] dropped unsupported-type message from non-allowlisted sender (len={})",
            u.sender.len()
        );
        state
            .inner
            .dropped_not_allowlisted
            .fetch_add(1, Ordering::Relaxed);
        kaya_core::channels::log_channel_warn(
            "inbound_dropped_not_allowlisted",
            "inbound_dropped_not_allowlisted",
            serde_json::json!({
                "kind": u.kind.as_str(),
                "sender_len": u.sender.len(),
            }),
        )
        .await;
        return;
    }
    // dedup:平台断线重投同一 msg_id 不重复提示(与入站消息同一份
    // 窗口)。空 msg_id(平台未下发)跳过判重(同 handle_inbound 约定)。
    if !u.msg_id.is_empty() && !dedup.lock().await.insert_new(&u.msg_id) {
        return;
    }
    // per-(chat, msg_type) 冷却:同 chat 同类型 5 分钟内只提示一次。
    let scope = format!("unsupported:{}:{}", u.chat_id, u.msg_type);
    if !notice_cooldown_ok(&scope) {
        return;
    }
    if let Err(e) = transport
        .push_text(&u.chat_id, unsupported_type_hint(locale))
        .await
    {
        kaya_core::channels::log_channel_warn(
            "unsupported_hint_push_failed",
            "unsupported_hint_push_failed",
            serde_json::json!({
                "kind": u.kind.as_str(),
                "chat_id": u.chat_id,
                "error": e,
            }),
        )
        .await;
        return;
    }
    let _ = kaya_core::app_log::io::append_line(
        "channel",
        "info",
        serde_json::json!({
            "event": "unsupported_inbound_noticed",
            "kind": u.kind.as_str(),
            "chat_id": u.chat_id,
            "msg_type": u.msg_type,
        }),
    )
    .await;
}

/// 入站失败提示文案(2026-08-31 review R1 W2):此前硬编码中文;locale
/// 取渠道启动时的语言快照(TurnConfig.locale,与 notify_text /
/// card_confirm_text 的快照语义一致),match Locale 与 parse_locale
/// 的兜底语义对齐(ZhCn 之外即 En)。纯函数便于单测。
fn inbound_failure_notice_text(locale: Locale) -> &'static str {
    match locale {
        Locale::En => "⚠️ Message processing failed, please resend.",
        Locale::ZhCn => "⚠️ 消息处理失败,请重新发送一次。",
    }
}

/// 入站处理失败的用户可见补偿(2026-08-31 review W2-8):尽力向该
/// chat 补发一条「请重发」提示(双语,R1 W2)。即发即弃 spawn(不占
/// dispatch 循环节奏);补发失败只记日志(stderr + app_log 节流),
/// 不递归补偿。
fn spawn_inbound_failure_notice(
    transport: Arc<dyn ChannelTransport>,
    kind: ChannelKind,
    chat_id: String,
    locale: Locale,
) {
    tokio::spawn(async move {
        if let Err(e) = transport
            .push_text(&chat_id, inbound_failure_notice_text(locale))
            .await
        {
            eprintln!("[channel] inbound failure notice push failed: {e}");
            kaya_core::channels::log_channel_warn(
                "inbound_failure_notice_push_failed",
                "inbound_failure_notice_push_failed",
                serde_json::json!({
                    "kind": kind.as_str(),
                    "error": e,
                }),
            )
            .await;
        }
    });
}

/// Task 14(2026-08-22):卡片按钮回调路由 —— allowlist 校验 → 幂等去重 →
/// 指纹解析 → TTL 校验 → grant 写入 / pending 清理 → app_log 留痕 →
/// push_text 确认 + 原卡片 PATCH 终态。从 raw_rx 循环体抽出(同
/// dispatch_inbound 的 F3② 思路):准入与决议副作用是安全不变量,
/// 独立成函数让 deny 路径可离线单测。
///
/// 安全约定:
/// - 操作者必须逐字在 allowlist(与入站消息同一道闸);非准入操作者
///   静默丢弃(fail closed),不回复 —— 回复会向陌生人证实 bot 在线。
/// - 幂等(2026-09-06,任务 3a):按平台回调令牌 token 去重(缺失回退
///   open_message_id + fingerprint 复合),窗口 5 分钟 —— 回调重投 /
///   双击只生效一次,确认文本也只发一次。
/// - TTL(2026-09-06,任务 3b):指纹必须带 `iat` 签发时刻(unix 秒,
///   events_sink 组装时写入)且距今 ≤ 1 小时;旧格式(无 iat)一律按
///   过期处理 —— 回「授权已过期」提示,不写 grant、不起补回合。
/// - 指纹无法解析(非 JSON / 缺字段 / 类型错 / 未知 t/d)→ 丢弃。
///   指纹由本进程 Task 13 组装,解析失败即视为不可信输入。
/// - allow/deny 都清 pending 去重标记(与桌面 respond 路径一致):拒绝后
///   LLM 重试应立即重新发请求,而不是被 120s TTL 静默吞掉。
/// - 决议留痕写 app_log;operator 只记长度,不可信字符串不入日志。
/// - 2026-09-06(任务 3d):非准入操作者 / 指纹解析失败 / 确认推送失败
///   全部升级节流 app_log(log_channel_warn),不再只 eprintln
///   (Windows GUI 构建 stderr 无人接收)。
///
/// 确认消息目标:优先 `action.open_chat_id`(回调自带,T12 扩展字段,
/// 比 last_chat 猜测可靠;**空串视同缺失**,终评 T14),fallback 是
/// last_chat 的 chat 段(与「机主单聊」v1 假设一致)。两者都没有时
/// grant/日志照做,只跳过 push。
/// 决议后 PATCH 原卡片为「已批准/已拒绝」终态(2026-09-06,T13 遗留
/// 落地):open_message_id 存在即做,失败只记日志,不影响主链路。
///
/// 返回值(2026-08-23):allow 且有确认目标 chat 时返回
/// [`CardGrantResume`],调用方据此合成 host 入站消息补一轮 turn,
/// 否则批准只写授权态、agent loop 无感知(详见 CardGrantResume 注释);
/// deny / 丢弃 / 过期 / 无目标 chat 一律 None。
// locale 快照(review Fix 2)+ 去重表(任务 3a)使参数到 9 个:三个
// grant/writer store 是各自独立的共享句柄,硬凑 struct 反而失真,
// 豁免 too_many_arguments。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn dispatch_card_action(
    action: CardAction,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    control_grants: &kaya_core::llm::control_grants::ControlGrantStore,
    config_edit_grants: &kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    terminal_writers: &kaya_core::pty::TerminalWriterStore,
    transport: &Arc<dyn ChannelTransport>,
    card_dedup: &Arc<StdMutex<CardActionDedup>>,
) -> Option<CardGrantResume> {
    dispatch_card_action_with_remote(
        action,
        allowlist,
        locale,
        fallback_chat_id,
        control_grants,
        config_edit_grants,
        terminal_writers,
        transport,
        card_dedup,
        None,
        None,
    )
    .await
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_card_action_with_remote(
    action: CardAction,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    control_grants: &kaya_core::llm::control_grants::ControlGrantStore,
    config_edit_grants: &kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    terminal_writers: &kaya_core::pty::TerminalWriterStore,
    transport: &Arc<dyn ChannelTransport>,
    card_dedup: &Arc<StdMutex<CardActionDedup>>,
    remote_bridge: Option<&dyn RemoteAgentBridge>,
    remote_pending: Option<&RemoteCardPendingMap>,
) -> Option<CardGrantResume> {
    dispatch_card_action_internal(
        action,
        allowlist,
        locale,
        fallback_chat_id,
        control_grants,
        config_edit_grants,
        terminal_writers,
        transport,
        card_dedup,
        remote_bridge,
        remote_pending,
        None,
        true,
    )
    .await
}

/// 跨机卡片审批的实时会话/停机/账号守卫上下文（#18 Window a）：
/// 生产路径经 `handle_ws_inbound_card` 全量注入实时句柄，避免仅依赖前置快照而在
/// `paid_gate` / 日志 `.await` 期间放行已失效或跨会话/跨账号的远端授权裁决。
#[derive(Clone)]
struct RemoteCardLiveGuard {
    kind: ChannelKind,
    sessions: Arc<Mutex<SessionMap>>,
    shutdown: watch::Receiver<bool>,
    account_epoch: Arc<AtomicU64>,
    session_binding_epoch: Arc<AtomicU64>,
    remote_card_epochs: Option<RemoteCardEpochMap>,
    #[cfg(test)]
    after_paid_access_hook:
        Option<Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>>,
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_card_action_internal(
    action: CardAction,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    control_grants: &kaya_core::llm::control_grants::ControlGrantStore,
    config_edit_grants: &kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    terminal_writers: &kaya_core::pty::TerminalWriterStore,
    transport: &Arc<dyn ChannelTransport>,
    card_dedup: &Arc<StdMutex<CardActionDedup>>,
    remote_bridge: Option<&dyn RemoteAgentBridge>,
    remote_pending: Option<&RemoteCardPendingMap>,
    bound_conversation_id: Option<String>,
    allow_remote_grants: bool,
) -> Option<CardGrantResume> {
    dispatch_card_action_internal_guarded(
        action,
        allowlist,
        locale,
        fallback_chat_id,
        control_grants,
        config_edit_grants,
        terminal_writers,
        transport,
        card_dedup,
        remote_bridge,
        remote_pending,
        bound_conversation_id,
        allow_remote_grants,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_card_action_internal_guarded(
    action: CardAction,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    control_grants: &kaya_core::llm::control_grants::ControlGrantStore,
    config_edit_grants: &kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    terminal_writers: &kaya_core::pty::TerminalWriterStore,
    transport: &Arc<dyn ChannelTransport>,
    card_dedup: &Arc<StdMutex<CardActionDedup>>,
    remote_bridge: Option<&dyn RemoteAgentBridge>,
    remote_pending: Option<&RemoteCardPendingMap>,
    bound_conversation_id: Option<String>,
    allow_remote_grants: bool,
    live_guard: Option<&RemoteCardLiveGuard>,
) -> Option<CardGrantResume> {
    if live_guard.is_some_and(|g| *g.shutdown.borrow()) {
        return None;
    }
    // 准入:操作者必须在 allowlist(与入站消息同一道闸)。
    if !sender_allowed(allowlist, &action.operator_open_id) {
        eprintln!(
            "[channel] dropped card action from non-allowlisted operator (len={})",
            action.operator_open_id.len()
        );
        // 任务 3d:升级节流 app_log(Windows GUI 构建零 stderr 观测)。
        kaya_core::channels::log_channel_warn(
            "card_action_dropped_not_allowlisted",
            "card_action_dropped_not_allowlisted",
            serde_json::json!({ "operator_len": action.operator_open_id.len() }),
        )
        .await;
        return None;
    }
    // 幂等去重(任务 3a):token 优先,回退 (open_message_id, fingerprint)。
    let dedup_key = CardActionDedup::key_for(&action);
    if !card_dedup
        .lock()
        .check_and_record(&dedup_key, std::time::Instant::now())
    {
        eprintln!("[channel] duplicate card action ignored (redelivery/double-click)");
        return None;
    }
    let Some(decision) = parse_grant_decision(&action.fingerprint) else {
        eprintln!("[channel] card action with unrecognized fingerprint, ignored");
        kaya_core::channels::log_channel_warn(
            "card_action_bad_fingerprint",
            "card_action_bad_fingerprint",
            serde_json::json!({ "error": "unrecognized fingerprint" }),
        )
        .await;
        return None;
    };
    // TTL(任务 3b):iat 缺失(旧格式)或超过 1 小时 → 按过期处理:
    // 回提示文本,不写 grant、不清 pending、不起补回合。
    let now = chrono::Utc::now().timestamp();
    let expired = match grant_fingerprint_issued_at(&action.fingerprint) {
        Some(iat) => now.saturating_sub(iat) > CARD_GRANT_TTL_SECS,
        None => true,
    };
    // 确认/提示的 chat 目标解析提前(过期分支与确认分支共用):
    // 优先回调自带的 open_chat_id,空串视同缺失(终评 T14),fallback
    // last_chat 的 chat 段。
    let target = action
        .open_chat_id
        .clone()
        .filter(|s| !s.is_empty())
        .or(fallback_chat_id);
    if expired {
        eprintln!("[channel] card action expired (missing/stale iat), ignored");
        let _ = kaya_core::app_log::io::append_line(
            "channel",
            "info",
            serde_json::json!({ "event": "grant_decision_expired", "operator_len": action.operator_open_id.len() }),
        )
        .await;
        if let Some(chat_id) = &target {
            if let Err(e) = transport
                .push_text(chat_id, card_expired_text(locale))
                .await
            {
                kaya_core::channels::log_channel_warn(
                    "card_expired_notice_push_failed",
                    "card_expired_notice_push_failed",
                    serde_json::json!({ "error": e }),
                )
                .await;
            }
        }
        return None;
    }
    let (summary, allow) = match &decision {
        GrantDecision::RemoteTerminalWrite { .. } if !allow_remote_grants => {
            kaya_core::channels::log_channel_warn(
                "remote_grant_card_unsupported_channel",
                "remote_grant_card_unsupported_channel",
                serde_json::json!({ "reason": "non_feishu_channel" }),
            )
            .await;
            if let Some(chat_id) = &target {
                let msg = if locale_is_en(locale) {
                    "⚠️ Cross-device terminal authorization cards are not supported in this channel. Please handle it in the desktop app or Feishu."
                } else {
                    "⚠️ 当前渠道不支持跨机终端授权卡片操作，请在桌面端或飞书处理。"
                };
                let _ = transport.push_text(chat_id, msg).await;
            }
            return None;
        }
        GrantDecision::RemoteTerminalWrite {
            grant_id,
            device_id,
            pane_id,
            agent_id,
            generation,
            allow,
        } => {
            // 步骤 1（#18 Window a 前置快速预检）：在触碰付费门（paid_gate）与 B 端之前，
            // 先校验 pending 上下文、五元组、open_message_id、chat_id、账号代际、会话绑定与 origin，
            // 让明显过期/跨 chat/伪造点击 fail-fast。
            let pending_key = remote_pending_key(device_id, grant_id);
            let (ctx_opt, pre_captured_epochs) = {
                let pending_guard = remote_pending.map(|m| m.lock());
                let ctx = pending_guard
                    .as_deref()
                    .and_then(|map| map.get(&pending_key).cloned());
                let epochs = live_guard
                    .and_then(|g| g.remote_card_epochs.as_ref())
                    .and_then(|m| m.lock().get(&pending_key).copied());
                (ctx, epochs)
            };
            let Some(ctx) = ctx_opt else {
                kaya_core::channels::log_channel_warn(
                    "remote_grant_card_context_rejected",
                    "remote_grant_card_context_rejected",
                    serde_json::json!({ "reason": "missing_pending_card" }),
                )
                .await;
                return None;
            };
            if ctx.grant_id != *grant_id
                || ctx.device_id != *device_id
                || ctx.pane_id != *pane_id
                || ctx.agent_id != *agent_id
                || ctx.generation != *generation
            {
                kaya_core::channels::log_channel_warn(
                    "remote_grant_card_context_rejected",
                    "remote_grant_card_context_rejected",
                    serde_json::json!({ "reason": "five_tuple_mismatch" }),
                )
                .await;
                return None;
            }
            if let (Some(expected_msg_id), Some(actual_msg_id)) = (
                ctx.open_message_id.as_deref(),
                action.open_message_id.as_deref(),
            ) {
                if expected_msg_id != actual_msg_id {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_context_rejected",
                        "remote_grant_card_context_rejected",
                        serde_json::json!({ "reason": "message_id_mismatch" }),
                    )
                    .await;
                    return None;
                }
            }
            if target.is_none() || target.as_deref() != ctx.chat_id.as_deref() {
                kaya_core::channels::log_channel_warn(
                    "remote_grant_card_context_rejected",
                    "remote_grant_card_context_rejected",
                    serde_json::json!({ "reason": "chat_id_mismatch" }),
                )
                .await;
                return None;
            }
            if let Some(g) = live_guard {
                if *g.shutdown.borrow() {
                    return None;
                }
                if let Some(cap) = pre_captured_epochs {
                    if g.account_epoch.load(Ordering::SeqCst) != cap.account_epoch {
                        return None;
                    }
                }
            }
            let pre_bound_conv = match (live_guard, target.as_deref()) {
                (Some(g), Some(chat_id)) => {
                    let key = session_key(g.kind, chat_id);
                    g.sessions.lock().await.get(&key)
                }
                _ => bound_conversation_id.clone(),
            };
            if let Some(ref exp_conv) = ctx.expected_conversation_id {
                if pre_bound_conv.as_deref() != Some(exp_conv.as_str()) {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_context_rejected",
                        "remote_grant_card_context_rejected",
                        serde_json::json!({ "reason": "conversation_changed" }),
                    )
                    .await;
                    if let Some(chat_id) = &target {
                        let _ = transport
                            .push_text(chat_id, conversation_reset_resume_dropped_text(locale))
                            .await;
                    }
                    return None;
                }
            }
            if let (Some(g), Some(cap)) = (live_guard, pre_captured_epochs) {
                if g.session_binding_epoch.load(Ordering::SeqCst) != cap.binding_epoch {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_context_rejected",
                        "remote_grant_card_context_rejected",
                        serde_json::json!({ "reason": "binding_epoch_changed" }),
                    )
                    .await;
                    if let Some(chat_id) = &target {
                        let _ = transport
                            .push_text(chat_id, conversation_reset_resume_dropped_text(locale))
                            .await;
                    }
                    return None;
                }
            }
            // Check 2 前置预检：向远端桥接复核原始 grant origin 快照，
            // 拦截伪造的 TodoDock / DirectSlash / UnsupportedChannel 回调及跨 chat / 跨会话重放。
            if let Some(bridge) = remote_bridge {
                if let Some(snap) = bridge.lookup_grant_origin(device_id, grant_id) {
                    if snap.grant_id != *grant_id
                        || snap.device_id != *device_id
                        || snap.pane_id != *pane_id
                        || snap.agent_id != *agent_id
                        || snap.generation != *generation
                    {
                        kaya_core::channels::log_channel_warn(
                            "remote_grant_card_origin_rejected",
                            "remote_grant_card_origin_rejected",
                            serde_json::json!({ "reason": "origin_five_tuple_mismatch" }),
                        )
                        .await;
                        return None;
                    }
                    match &snap.origin {
                        RemoteGrantOrigin::Feishu {
                            chat_id,
                            conversation_id,
                        } => {
                            if target.as_deref() != Some(chat_id.as_str()) {
                                kaya_core::channels::log_channel_warn(
                                    "remote_grant_card_origin_rejected",
                                    "remote_grant_card_origin_rejected",
                                    serde_json::json!({ "reason": "origin_chat_mismatch" }),
                                )
                                .await;
                                return None;
                            }
                            if pre_bound_conv.as_deref() != Some(conversation_id.as_str()) {
                                kaya_core::channels::log_channel_warn(
                                    "remote_grant_card_origin_rejected",
                                    "remote_grant_card_origin_rejected",
                                    serde_json::json!({ "reason": "origin_conversation_changed" }),
                                )
                                .await;
                                if let Some(target_chat) = &target {
                                    let _ = transport
                                        .push_text(
                                            target_chat,
                                            conversation_reset_resume_dropped_text(locale),
                                        )
                                        .await;
                                }
                                return None;
                            }
                        }
                        RemoteGrantOrigin::Desktop { conversation_id } => {
                            if pre_bound_conv.as_deref() != Some(conversation_id.as_str()) {
                                kaya_core::channels::log_channel_warn(
                                    "remote_grant_card_origin_rejected",
                                    "remote_grant_card_origin_rejected",
                                    serde_json::json!({ "reason": "desktop_conversation_changed" }),
                                )
                                .await;
                                if let Some(target_chat) = &target {
                                    let _ = transport
                                        .push_text(
                                            target_chat,
                                            conversation_reset_resume_dropped_text(locale),
                                        )
                                        .await;
                                }
                                return None;
                            }
                        }
                        RemoteGrantOrigin::TodoDock { .. }
                        | RemoteGrantOrigin::DirectSlash { .. }
                        | RemoteGrantOrigin::UnsupportedChannel => {
                            kaya_core::channels::log_channel_warn(
                                "remote_grant_card_origin_rejected",
                                "remote_grant_card_origin_rejected",
                                serde_json::json!({ "reason": "non_card_origin" }),
                            )
                            .await;
                            return None;
                        }
                    }
                }
            }
            let Some(bridge) = remote_bridge else {
                let err = "remote relay not active";
                kaya_core::channels::log_channel_warn(
                    "remote_grant_decision_send_failed",
                    "remote_grant_decision_send_failed",
                    serde_json::json!({ "error": err }),
                )
                .await;
                if let Some(chat_id) = &target {
                    let msg = if locale_is_en(locale) {
                        format!(
                            "⚠️ Failed to deliver authorization decision to remote device: {err}"
                        )
                    } else {
                        format!("⚠️ 向远程设备发送授权决议失败: {err}")
                    };
                    let _ = transport.push_text(chat_id, &msg).await;
                }
                return None;
            };

            // 步骤 2：先完成异步付费门校验（仅 approved == true 时生效；approved == false 为空操作）。
            if let Err(err) = bridge.check_grant_decision_paid_access(*allow).await {
                if live_guard.is_some_and(|g| {
                    *g.shutdown.borrow()
                        || pre_captured_epochs.is_some_and(|cap| {
                            g.account_epoch.load(Ordering::SeqCst) != cap.account_epoch
                        })
                }) {
                    return None;
                }
                kaya_core::channels::log_channel_warn(
                    "remote_grant_decision_send_failed",
                    "remote_grant_decision_send_failed",
                    serde_json::json!({ "error": err }),
                )
                .await;
                if let Some(chat_id) = &target {
                    let msg = if locale_is_en(locale) {
                        format!(
                            "⚠️ Failed to deliver authorization decision to remote device: {err}"
                        )
                    } else {
                        format!("⚠️ 向远程设备发送授权决议失败: {err}")
                    };
                    let _ = transport.push_text(chat_id, &msg).await;
                }
                return None;
            }

            // 步骤 3（仅测试）：确定性暂停钩子，用于在 paid_gate 与最终原子临界区之间注入并发变更。
            #[cfg(test)]
            if let Some(hook) = live_guard.and_then(|g| g.after_paid_access_hook.as_ref()) {
                hook().await;
            }

            // 步骤 4（单一零 .await 原子临界区，严格遵守无环锁序）：
            // sessions -> remote_pending -> active_bridge.read() -> grant_origins -> registry -> sender.try_send
            // 持锁期间零 .await（app_log 移至全部释放锁之后的步骤 5）。
            enum AtomicSendOutcome {
                Sent,
                SendFailed {
                    err: String,
                    expected_account: Option<u64>,
                    expected_binding: Option<u64>,
                },
                SilentAbort,
                ContextRejected(&'static str),
                OriginRejected(&'static str),
                ContextConversationChanged(&'static str),
                OriginConversationChanged(&'static str),
                FallbackAsync {
                    verified_bound_conv: Option<String>,
                    expected_account: Option<u64>,
                    expected_binding: Option<u64>,
                },
            }

            let summary = remote_grant_summary(agent_id, pane_id, device_id, generation);
            let outcome = {
                let sessions_guard = match live_guard {
                    Some(g) => Some(g.sessions.lock().await),
                    None => None,
                };
                // ── 自此处起严禁出现任何 .await ──
                let mut outcome_inner: Option<AtomicSendOutcome> = None;
                if let Some(g) = live_guard {
                    if *g.shutdown.borrow() {
                        outcome_inner = Some(AtomicSendOutcome::SilentAbort);
                    }
                }
                if let Some(out) = outcome_inner {
                    out
                } else {
                    let mut pending_guard = remote_pending.map(|m| m.lock());
                    let fresh_captured_epochs = live_guard
                        .and_then(|g| g.remote_card_epochs.as_ref())
                        .and_then(|m| m.lock().get(&pending_key).copied());
                    let live_account_epoch = live_guard
                        .map(|g| g.account_epoch.load(Ordering::SeqCst))
                        .unwrap_or(0);
                    let live_binding_epoch = live_guard
                        .map(|g| g.session_binding_epoch.load(Ordering::SeqCst))
                        .unwrap_or(0);
                    if live_guard.is_some()
                        && fresh_captured_epochs
                            .is_some_and(|cap| live_account_epoch != cap.account_epoch)
                    {
                        AtomicSendOutcome::SilentAbort
                    } else {
                        let pending_ctx = pending_guard
                            .as_deref()
                            .and_then(|map| map.get(&pending_key))
                            .cloned();
                        match pending_ctx {
                            None => AtomicSendOutcome::ContextRejected("missing_pending_card"),
                            Some(ctx) => {
                                if ctx.grant_id != *grant_id
                                    || ctx.device_id != *device_id
                                    || ctx.pane_id != *pane_id
                                    || ctx.agent_id != *agent_id
                                    || ctx.generation != *generation
                                {
                                    AtomicSendOutcome::ContextRejected("five_tuple_mismatch")
                                } else if matches!(
                                    (ctx.open_message_id.as_deref(), action.open_message_id.as_deref()),
                                    (Some(exp), Some(act)) if exp != act
                                ) {
                                    AtomicSendOutcome::ContextRejected("message_id_mismatch")
                                } else if target.is_none()
                                    || target.as_deref() != ctx.chat_id.as_deref()
                                {
                                    AtomicSendOutcome::ContextRejected("chat_id_mismatch")
                                } else {
                                    let current_conv =
                                        match (&sessions_guard, live_guard, target.as_deref()) {
                                            (Some(sg), Some(g), Some(chat_id)) => {
                                                let key = session_key(g.kind, chat_id);
                                                sg.get(&key)
                                            }
                                            _ => bound_conversation_id.clone(),
                                        };
                                    let ctx_conv_mismatch = ctx
                                        .expected_conversation_id
                                        .as_deref()
                                        .is_some_and(|exp| current_conv.as_deref() != Some(exp));
                                    let binding_mismatch = live_guard.is_some()
                                        && fresh_captured_epochs.is_some_and(|cap| {
                                            live_binding_epoch != cap.binding_epoch
                                        });
                                    if ctx_conv_mismatch {
                                        AtomicSendOutcome::ContextConversationChanged(
                                            "conversation_changed",
                                        )
                                    } else if binding_mismatch {
                                        AtomicSendOutcome::ContextConversationChanged(
                                            "binding_epoch_changed",
                                        )
                                    } else {
                                        // 复核远端桥接 origin 快照（锁序：sessions -> remote_pending -> active_bridge.read() -> grant_origins）。
                                        let origin_reject = if let Some(snap) =
                                            bridge.lookup_grant_origin(device_id, grant_id)
                                        {
                                            if snap.grant_id != *grant_id
                                                || snap.device_id != *device_id
                                                || snap.pane_id != *pane_id
                                                || snap.agent_id != *agent_id
                                                || snap.generation != *generation
                                            {
                                                Some(AtomicSendOutcome::OriginRejected(
                                                    "origin_five_tuple_mismatch",
                                                ))
                                            } else {
                                                match &snap.origin {
                                                    RemoteGrantOrigin::Feishu {
                                                        chat_id,
                                                        conversation_id,
                                                    } => {
                                                        if target.as_deref()
                                                            != Some(chat_id.as_str())
                                                        {
                                                            Some(AtomicSendOutcome::OriginRejected(
                                                                "origin_chat_mismatch",
                                                            ))
                                                        } else if current_conv.as_deref()
                                                            != Some(conversation_id.as_str())
                                                        {
                                                            Some(
                                                                AtomicSendOutcome::OriginConversationChanged(
                                                                    "origin_conversation_changed",
                                                                ),
                                                            )
                                                        } else {
                                                            None
                                                        }
                                                    }
                                                    RemoteGrantOrigin::Desktop {
                                                        conversation_id,
                                                    } => {
                                                        if current_conv.as_deref()
                                                            != Some(conversation_id.as_str())
                                                        {
                                                            Some(
                                                                AtomicSendOutcome::OriginConversationChanged(
                                                                    "desktop_conversation_changed",
                                                                ),
                                                            )
                                                        } else {
                                                            None
                                                        }
                                                    }
                                                    RemoteGrantOrigin::TodoDock { .. }
                                                    | RemoteGrantOrigin::DirectSlash { .. }
                                                    | RemoteGrantOrigin::UnsupportedChannel => {
                                                        Some(AtomicSendOutcome::OriginRejected(
                                                            "non_card_origin",
                                                        ))
                                                    }
                                                }
                                            }
                                        } else {
                                            None
                                        };

                                        if let Some(rej) = origin_reject {
                                            rej
                                        } else {
                                            let expected_account = fresh_captured_epochs
                                                .map(|c| c.account_epoch)
                                                .unwrap_or(live_account_epoch);
                                            let expected_binding = fresh_captured_epochs
                                                .map(|c| c.binding_epoch)
                                                .unwrap_or(live_binding_epoch);
                                            let extra_guard: Option<
                                                Arc<dyn Fn() -> bool + Send + Sync>,
                                            > = live_guard.map(|g| {
                                                let shutdown_clone = g.shutdown.clone();
                                                let account_epoch_clone = g.account_epoch.clone();
                                                let binding_epoch_clone =
                                                    g.session_binding_epoch.clone();
                                                Arc::new(move || {
                                                    !*shutdown_clone.borrow()
                                                        && account_epoch_clone
                                                            .load(Ordering::SeqCst)
                                                            == expected_account
                                                        && binding_epoch_clone
                                                            .load(Ordering::SeqCst)
                                                            == expected_binding
                                                })
                                                    as Arc<dyn Fn() -> bool + Send + Sync>
                                            });
                                            match bridge.try_send_grant_decision_sync(
                                                device_id,
                                                grant_id,
                                                pane_id,
                                                agent_id,
                                                generation,
                                                *allow,
                                                extra_guard,
                                            ) {
                                                Some(Ok(())) => {
                                                    if let Some(existing) = pending_guard
                                                        .as_deref_mut()
                                                        .and_then(|map| map.get_mut(&pending_key))
                                                    {
                                                        if existing.grant_id == *grant_id
                                                            && existing.device_id == *device_id
                                                            && existing.pane_id == *pane_id
                                                            && existing.agent_id == *agent_id
                                                            && existing.generation == *generation
                                                        {
                                                            existing.operator_open_id =
                                                                action.operator_open_id.clone();
                                                            if existing.open_message_id.is_none() {
                                                                existing.open_message_id =
                                                                    action.open_message_id.clone();
                                                            }
                                                            if existing
                                                                .expected_conversation_id
                                                                .is_none()
                                                            {
                                                                existing.expected_conversation_id =
                                                                    current_conv;
                                                            }
                                                        }
                                                    }
                                                    AtomicSendOutcome::Sent
                                                }
                                                Some(Err(err)) => AtomicSendOutcome::SendFailed {
                                                    err,
                                                    expected_account: live_guard
                                                        .map(|_| expected_account),
                                                    expected_binding: live_guard
                                                        .map(|_| expected_binding),
                                                },
                                                None => AtomicSendOutcome::FallbackAsync {
                                                    verified_bound_conv: current_conv,
                                                    expected_account: live_guard
                                                        .map(|_| expected_account),
                                                    expected_binding: live_guard
                                                        .map(|_| expected_binding),
                                                },
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            };

            // 若测试桩未实现 `try_send_grant_decision_sync`，已先释放全部锁，再做异步回退。
            let outcome = match outcome {
                AtomicSendOutcome::FallbackAsync {
                    verified_bound_conv,
                    expected_account,
                    expected_binding,
                } => {
                    if let Some(g) = live_guard {
                        if *g.shutdown.borrow()
                            || expected_account
                                .is_some_and(|exp| g.account_epoch.load(Ordering::SeqCst) != exp)
                        {
                            AtomicSendOutcome::SilentAbort
                        } else if expected_binding.is_some_and(|exp| {
                            g.session_binding_epoch.load(Ordering::SeqCst) != exp
                        }) {
                            AtomicSendOutcome::ContextConversationChanged("binding_epoch_changed")
                        } else {
                            match bridge
                                .send_grant_decision(
                                    device_id, grant_id, pane_id, agent_id, generation, *allow,
                                )
                                .await
                            {
                                Ok(()) => {
                                    if let Some(map) = remote_pending {
                                        let mut guard = map.lock();
                                        if let Some(existing) = guard.get_mut(&pending_key) {
                                            if existing.grant_id == *grant_id
                                                && existing.device_id == *device_id
                                                && existing.pane_id == *pane_id
                                                && existing.agent_id == *agent_id
                                                && existing.generation == *generation
                                            {
                                                existing.operator_open_id =
                                                    action.operator_open_id.clone();
                                                if existing.open_message_id.is_none() {
                                                    existing.open_message_id =
                                                        action.open_message_id.clone();
                                                }
                                                if existing.expected_conversation_id.is_none() {
                                                    existing.expected_conversation_id =
                                                        verified_bound_conv;
                                                }
                                            }
                                        }
                                    }
                                    AtomicSendOutcome::Sent
                                }
                                Err(err) => AtomicSendOutcome::SendFailed {
                                    err,
                                    expected_account,
                                    expected_binding,
                                },
                            }
                        }
                    } else {
                        match bridge
                            .send_grant_decision(
                                device_id, grant_id, pane_id, agent_id, generation, *allow,
                            )
                            .await
                        {
                            Ok(()) => {
                                if let Some(map) = remote_pending {
                                    let mut guard = map.lock();
                                    if let Some(existing) = guard.get_mut(&pending_key) {
                                        if existing.grant_id == *grant_id
                                            && existing.device_id == *device_id
                                            && existing.pane_id == *pane_id
                                            && existing.agent_id == *agent_id
                                            && existing.generation == *generation
                                        {
                                            existing.operator_open_id =
                                                action.operator_open_id.clone();
                                            if existing.open_message_id.is_none() {
                                                existing.open_message_id =
                                                    action.open_message_id.clone();
                                            }
                                            if existing.expected_conversation_id.is_none() {
                                                existing.expected_conversation_id =
                                                    verified_bound_conv;
                                            }
                                        }
                                    }
                                }
                                AtomicSendOutcome::Sent
                            }
                            Err(err) => AtomicSendOutcome::SendFailed {
                                err,
                                expected_account: None,
                                expected_binding: None,
                            },
                        }
                    }
                }
                other => other,
            };

            // 步骤 5（锁已全部释放）：发送成功后再写 app_log；会话变更推友好提示；停机/切号静默中止。
            match outcome {
                AtomicSendOutcome::Sent => {
                    let _ = kaya_core::app_log::io::append_line(
                        "channel",
                        "info",
                        serde_json::json!({
                            "event": "remote_grant_decision_forwarded",
                            "summary": &summary,
                            "allow": allow,
                            "operator_len": action.operator_open_id.len(),
                        }),
                    )
                    .await;
                }
                AtomicSendOutcome::SilentAbort => {}
                AtomicSendOutcome::ContextRejected(reason) => {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_context_rejected",
                        "remote_grant_card_context_rejected",
                        serde_json::json!({ "reason": reason }),
                    )
                    .await;
                }
                AtomicSendOutcome::OriginRejected(reason) => {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_origin_rejected",
                        "remote_grant_card_origin_rejected",
                        serde_json::json!({ "reason": reason }),
                    )
                    .await;
                }
                AtomicSendOutcome::ContextConversationChanged(reason) => {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_context_rejected",
                        "remote_grant_card_context_rejected",
                        serde_json::json!({ "reason": reason }),
                    )
                    .await;
                    if let Some(chat_id) = &target {
                        let _ = transport
                            .push_text(chat_id, conversation_reset_resume_dropped_text(locale))
                            .await;
                    }
                }
                AtomicSendOutcome::OriginConversationChanged(reason) => {
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_card_origin_rejected",
                        "remote_grant_card_origin_rejected",
                        serde_json::json!({ "reason": reason }),
                    )
                    .await;
                    if let Some(chat_id) = &target {
                        let _ = transport
                            .push_text(chat_id, conversation_reset_resume_dropped_text(locale))
                            .await;
                    }
                }
                AtomicSendOutcome::SendFailed {
                    err,
                    expected_account,
                    expected_binding,
                } => {
                    if let Some(g) = live_guard {
                        if *g.shutdown.borrow()
                            || expected_account
                                .is_some_and(|exp| g.account_epoch.load(Ordering::SeqCst) != exp)
                        {
                            return None;
                        }
                        if err == "pre_send_guard_rejected"
                            && expected_binding.is_some_and(|exp| {
                                g.session_binding_epoch.load(Ordering::SeqCst) != exp
                            })
                        {
                            if let Some(chat_id) = &target {
                                let _ = transport
                                    .push_text(
                                        chat_id,
                                        conversation_reset_resume_dropped_text(locale),
                                    )
                                    .await;
                            }
                            return None;
                        }
                    }
                    kaya_core::channels::log_channel_warn(
                        "remote_grant_decision_send_failed",
                        "remote_grant_decision_send_failed",
                        serde_json::json!({ "error": err }),
                    )
                    .await;
                    if let Some(chat_id) = &target {
                        let msg = if locale_is_en(locale) {
                            format!(
                                "⚠️ Failed to deliver authorization decision to remote device: {err}"
                            )
                        } else {
                            format!("⚠️ 向远程设备发送授权决议失败: {err}")
                        };
                        let _ = transport.push_text(chat_id, &msg).await;
                    }
                }
                AtomicSendOutcome::FallbackAsync { .. } => {
                    unreachable!("fallback already resolved")
                }
            }
            // 等待 B 端回传 GrantSync::Resolved 后再刷新卡片终态并视情补回合。
            return None;
        }
        GrantDecision::TerminalWrite {
            tab_id,
            agent_id,
            pid,
            allow,
        } => {
            if *allow {
                kaya_core::llm::control_grants::grant(
                    control_grants,
                    tab_id,
                    agent_id.clone(),
                    *pid,
                );
            }
            kaya_core::pty::writer_store::clear_grant_request_pending(
                terminal_writers,
                tab_id,
                agent_id,
                *pid,
            );
            (format!("terminal_write {agent_id} @ {tab_id}"), *allow)
        }
        GrantDecision::ConfigEdit {
            conversation_id,
            agent_id,
            keys,
            allow,
        } => {
            if *allow {
                kaya_core::llm::config_edit_grants::grant(
                    config_edit_grants,
                    conversation_id,
                    agent_id,
                    keys.clone(),
                );
            }
            kaya_core::llm::config_edit_grants::clear_edit_request_pending(
                config_edit_grants,
                conversation_id,
                agent_id,
            );
            (format!("agent_config edit {agent_id}"), *allow)
        }
    };
    // 决议留痕(app_log;operator 只记长度,不可信字符串不入日志)。
    let _ = kaya_core::app_log::io::append_line(
        "channel",
        "info",
        serde_json::json!({ "event": "grant_decision", "summary": summary, "allow": allow, "operator_len": action.operator_open_id.len() }),
    )
    .await;
    let confirm = card_confirm_text(locale, allow);
    let resolved_text = format!("{confirm}:{summary}");
    // 决议后把原卡片 PATCH 成终态(任务 3c,T13 遗留):按钮消失,
    // 防重复点击;open_message_id 缺失(旧平台形状)时跳过,文本
    // 确认已是降级通道。失败只记节流日志,不影响决议主链路。
    if let Some(message_id) = &action.open_message_id {
        let chat_for_patch = target.as_deref().unwrap_or("");
        if let Err(e) = transport
            .resolve_card_action(chat_for_patch, message_id, &resolved_text)
            .await
        {
            kaya_core::channels::log_channel_warn(
                "card_resolve_patch_failed",
                "card_resolve_patch_failed",
                serde_json::json!({ "error": e }),
            )
            .await;
        }
    }
    match &target {
        Some(chat_id) => {
            // 任务 3d:确认推送失败升级节流 app_log(此前 `let _ =` 静默)。
            if let Err(e) = transport.push_text(chat_id, &resolved_text).await {
                eprintln!("[channel] card confirm push failed: {e}");
                kaya_core::channels::log_channel_warn(
                    "card_confirm_push_failed",
                    "card_confirm_push_failed",
                    serde_json::json!({ "error": e }),
                )
                .await;
            }
        }
        None => {
            eprintln!("[channel] card decision recorded but no chat target for confirmation");
            kaya_core::channels::log_channel_warn(
                "card_confirm_no_target",
                "card_confirm_no_target",
                serde_json::json!({ "error": "no chat target for confirmation" }),
            )
            .await;
        }
    }
    // deny 不补回合(与桌面 respond 路径一致);allow 但无目标 chat 时
    // grant 已写入,只跳过补回合 —— 用户下一条消息自然吃到新授权。
    if !allow || live_guard.is_some_and(|g| *g.shutdown.borrow()) {
        return None;
    }
    let write_watch = match &decision {
        GrantDecision::TerminalWrite { tab_id, .. } => {
            Some((tab_id.clone(), std::time::Instant::now()))
        }
        GrantDecision::RemoteTerminalWrite { .. } | GrantDecision::ConfigEdit { .. } => None,
    };
    let (expected_conversation_id, captured_binding_epoch) = match &decision {
        GrantDecision::ConfigEdit {
            conversation_id, ..
        } => (
            Some(conversation_id.clone()),
            live_guard.map(|g| g.session_binding_epoch.load(Ordering::SeqCst)),
        ),
        GrantDecision::TerminalWrite { .. } => {
            if let (Some(g), Some(chat_id)) = (live_guard, target.as_deref()) {
                let key = session_key(g.kind, chat_id);
                let sg = g.sessions.lock().await;
                (
                    sg.get(&key),
                    Some(g.session_binding_epoch.load(Ordering::SeqCst)),
                )
            } else {
                (
                    bound_conversation_id,
                    live_guard.map(|g| g.session_binding_epoch.load(Ordering::SeqCst)),
                )
            }
        }
        GrantDecision::RemoteTerminalWrite { .. } => (None, None),
    };
    Some(CardGrantResume {
        chat_id: target?,
        sender: action.operator_open_id,
        text: card_resume_text(locale, &decision),
        write_watch,
        remote_grant_id: None,
        expected_conversation_id,
        remote_target_pin: None,
        captured_account_epoch: live_guard.map(|g| g.account_epoch.load(Ordering::SeqCst)),
        captured_binding_epoch,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_inbound_card(
    kind: ChannelKind,
    action: CardAction,
    allowlist: &[String],
    locale: &str,
    state: &ChannelState,
    sessions: &Arc<Mutex<SessionMap>>,
    cfg: &TurnConfig,
    transport: &Arc<dyn ChannelTransport>,
    card_dedup: &Arc<StdMutex<CardActionDedup>>,
    remote_pending: &RemoteCardPendingMap,
    remote_card_epochs: &RemoteCardEpochMap,
    shutdown: &watch::Receiver<bool>,
    account_epoch: &Arc<AtomicU64>,
    session_binding_epoch: &Arc<AtomicU64>,
) -> Option<CardGrantResume> {
    let fallback_chat_id = state
        .mirror_chat_key()
        .and_then(|k| chat_id_of(&k).map(str::to_string));
    let live_guard = RemoteCardLiveGuard {
        kind,
        sessions: sessions.clone(),
        shutdown: shutdown.clone(),
        account_epoch: account_epoch.clone(),
        session_binding_epoch: session_binding_epoch.clone(),
        remote_card_epochs: Some(remote_card_epochs.clone()),
        #[cfg(test)]
        after_paid_access_hook: None,
    };
    dispatch_card_action_internal_guarded(
        action,
        allowlist,
        locale,
        fallback_chat_id,
        &cfg.control_grants,
        &cfg.config_edit_grants,
        &cfg.terminal_writers,
        transport,
        card_dedup,
        cfg.remote_bridge.as_deref(),
        Some(remote_pending),
        None,
        kind == ChannelKind::Feishu,
        Some(&live_guard),
    )
    .await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn resolve_remote_card_notice(
    notice: RemoteGrantResolvedNotice,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    transport: &Arc<dyn ChannelTransport>,
    remote_pending: &RemoteCardPendingMap,
) -> Option<CardGrantResume> {
    resolve_remote_card_notice_with_epochs(
        notice,
        allowlist,
        locale,
        fallback_chat_id,
        transport,
        remote_pending,
        None,
        None,
        None,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn resolve_remote_card_notice_with_early(
    notice: RemoteGrantResolvedNotice,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    transport: &Arc<dyn ChannelTransport>,
    remote_pending: &RemoteCardPendingMap,
    early_resolved: Option<&EarlyResolvedCardsMap>,
) -> Option<CardGrantResume> {
    resolve_remote_card_notice_with_epochs(
        notice,
        allowlist,
        locale,
        fallback_chat_id,
        transport,
        remote_pending,
        None,
        early_resolved,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_remote_card_notice_with_epochs(
    notice: RemoteGrantResolvedNotice,
    allowlist: &[String],
    locale: &str,
    fallback_chat_id: Option<String>,
    transport: &Arc<dyn ChannelTransport>,
    remote_pending: &RemoteCardPendingMap,
    remote_card_epochs: Option<&RemoteCardEpochMap>,
    early_resolved: Option<&EarlyResolvedCardsMap>,
    account_epoch: Option<&Arc<AtomicU64>>,
) -> Option<CardGrantResume> {
    let payload = notice.payload;
    let pending_key = remote_pending_key(&payload.device_id, &payload.grant_id);
    // 严格正向白名单（#18a）：仅 Feishu 起源（且未声明非 IM origin_kind）或 origin 缺失但
    // payload.origin_kind 显式为 "im_channel" 时才允许触发 IM 自动补回合；
    // Desktop / TodoDock / DirectSlash / UnsupportedChannel / 未知 origin_kind / 双缺失一律 false。
    let (origin_conv_id, origin_chat_id, allow_im_resume) =
        match (&notice.origin, payload.origin_kind) {
            (
                Some(RemoteGrantOrigin::Feishu {
                    conversation_id,
                    chat_id,
                }),
                kind,
            ) => (
                Some(conversation_id.clone()),
                Some(chat_id.clone()),
                matches!(kind, None | Some("im_channel")),
            ),
            (None, Some("im_channel")) => (None, None, true),
            _ => (None, None, false),
        };

    // 严格锁序：先 remote_pending，再 remote_card_epochs，后 early_resolved
    // （与 FeishuRemoteGrantCardHook::on_sent 一致）。
    // 先校验五元组与 origin_chat_id 再 remove，失配通知绝不驱逐合法待决卡。
    enum PendingLookup {
        Mismatch,
        SilentNoop,
        Ready {
            target: Option<String>,
            expected_conversation_id: Option<String>,
            open_message_id: Option<String>,
            sender: String,
            summary: String,
            resolved_text: String,
            resolution_allows_resume: bool,
            captured_account_epoch: Option<u64>,
            captured_binding_epoch: Option<u64>,
        },
    }

    let lookup = {
        let mut pending_guard = remote_pending.lock();
        let mut epochs_guard = remote_card_epochs.map(|m| m.lock());
        let mut early_guard = early_resolved.map(|m| m.lock());
        match pending_guard.get(&pending_key) {
            Some(ctx) => {
                if ctx.grant_id != payload.grant_id
                    || ctx.device_id != payload.device_id
                    || ctx.pane_id != payload.pane_id
                    || ctx.agent_id != payload.agent_id
                    || ctx.generation != payload.generation
                    || origin_chat_id
                        .as_deref()
                        .is_some_and(|och| ctx.chat_id.as_deref().is_some_and(|cch| cch != och))
                {
                    PendingLookup::Mismatch
                } else {
                    let ctx = pending_guard
                        .remove(&pending_key)
                        .expect("matched pending key");
                    let captured_epochs = epochs_guard
                        .as_deref_mut()
                        .and_then(|m| m.remove(&pending_key));
                    let target = ctx.chat_id.or(origin_chat_id).or(fallback_chat_id);
                    let expected_conversation_id = origin_conv_id.or(ctx.expected_conversation_id);
                    let sender = if ctx.operator_open_id.is_empty() {
                        allowlist.first().cloned().unwrap_or_default()
                    } else {
                        ctx.operator_open_id
                    };
                    let (resolved_text, resolution_allows_resume) =
                        remote_grant_resolution_text(locale, &payload.resolution, &ctx.summary);
                    if ctx.open_message_id.is_none() {
                        if let Some(early) = early_guard.as_deref_mut() {
                            record_early_resolved_card_locked(
                                early,
                                pending_key.clone(),
                                EarlyResolvedCardEntry {
                                    grant_id: payload.grant_id.clone(),
                                    device_id: payload.device_id.clone(),
                                    pane_id: payload.pane_id.clone(),
                                    agent_id: payload.agent_id.clone(),
                                    generation: payload.generation.clone(),
                                    chat_id: target.clone(),
                                    resolved_text: resolved_text.clone(),
                                    recorded_at: std::time::Instant::now(),
                                },
                            );
                        }
                    }
                    PendingLookup::Ready {
                        target,
                        expected_conversation_id,
                        open_message_id: ctx.open_message_id,
                        sender,
                        summary: ctx.summary,
                        resolved_text,
                        resolution_allows_resume,
                        captured_account_epoch: captured_epochs
                            .map(|e| e.account_epoch)
                            .or_else(|| account_epoch.map(|a| a.load(Ordering::SeqCst))),
                        captured_binding_epoch: captured_epochs.map(|e| e.binding_epoch),
                    }
                }
            }
            None => {
                let summary = remote_grant_summary(
                    &payload.agent_id,
                    &payload.pane_id,
                    &payload.device_id,
                    &payload.generation,
                );
                let (resolved_text, resolution_allows_resume) =
                    remote_grant_resolution_text(locale, &payload.resolution, &summary);
                if origin_chat_id.is_none() {
                    if matches!(notice.origin, Some(RemoteGrantOrigin::Desktop { .. })) {
                        if let Some(early) = early_guard.as_deref_mut() {
                            record_early_resolved_card_locked(
                                early,
                                pending_key.clone(),
                                EarlyResolvedCardEntry {
                                    grant_id: payload.grant_id.clone(),
                                    device_id: payload.device_id.clone(),
                                    pane_id: payload.pane_id.clone(),
                                    agent_id: payload.agent_id.clone(),
                                    generation: payload.generation.clone(),
                                    chat_id: None,
                                    resolved_text,
                                    recorded_at: std::time::Instant::now(),
                                },
                            );
                        }
                    }
                    PendingLookup::SilentNoop
                } else {
                    if let Some(early) = early_guard.as_deref_mut() {
                        record_early_resolved_card_locked(
                            early,
                            pending_key.clone(),
                            EarlyResolvedCardEntry {
                                grant_id: payload.grant_id.clone(),
                                device_id: payload.device_id.clone(),
                                pane_id: payload.pane_id.clone(),
                                agent_id: payload.agent_id.clone(),
                                generation: payload.generation.clone(),
                                chat_id: origin_chat_id.clone(),
                                resolved_text: resolved_text.clone(),
                                recorded_at: std::time::Instant::now(),
                            },
                        );
                    }
                    PendingLookup::Ready {
                        target: origin_chat_id,
                        expected_conversation_id: origin_conv_id,
                        open_message_id: None,
                        sender: allowlist.first().cloned().unwrap_or_default(),
                        summary,
                        resolved_text,
                        resolution_allows_resume,
                        captured_account_epoch: account_epoch.map(|a| a.load(Ordering::SeqCst)),
                        captured_binding_epoch: None,
                    }
                }
            }
        }
    };

    let (
        target,
        expected_conversation_id,
        open_message_id,
        sender,
        summary,
        resolved_text,
        resolution_allows_resume,
        captured_account_epoch,
        captured_binding_epoch,
    ) = match lookup {
        PendingLookup::Mismatch => {
            kaya_core::channels::log_channel_warn(
                "remote_card_target_mismatch",
                "remote_card_target_mismatch",
                serde_json::json!({ "grant_id": payload.grant_id }),
            )
            .await;
            return None;
        }
        PendingLookup::SilentNoop => return None,
        PendingLookup::Ready {
            target,
            expected_conversation_id,
            open_message_id,
            sender,
            summary,
            resolved_text,
            resolution_allows_resume,
            captured_account_epoch,
            captured_binding_epoch,
        } => (
            target,
            expected_conversation_id,
            open_message_id,
            sender,
            summary,
            resolved_text,
            resolution_allows_resume,
            captured_account_epoch,
            captured_binding_epoch,
        ),
    };
    let account_still_matches = match (captured_account_epoch, account_epoch) {
        (Some(cap), Some(live)) => live.load(Ordering::SeqCst) == cap,
        _ => true,
    };
    if !account_still_matches {
        return None;
    }
    let fire_resume = allow_im_resume && resolution_allows_resume;
    let _ = kaya_core::app_log::io::append_line(
        "channel",
        "info",
        serde_json::json!({
            "event": "remote_grant_resolved",
            "summary": summary,
            "fire_resume": fire_resume,
        }),
    )
    .await;
    if let Some(message_id) = &open_message_id {
        let chat_for_patch = target.as_deref().unwrap_or("");
        if let Err(e) = transport
            .resolve_card_action(chat_for_patch, message_id, &resolved_text)
            .await
        {
            kaya_core::channels::log_channel_warn(
                "remote_card_resolve_patch_failed",
                "remote_card_resolve_patch_failed",
                serde_json::json!({ "error": e }),
            )
            .await;
        }
    }
    if let Some(chat_id) = &target {
        if let Err(e) = transport.push_text(chat_id, &resolved_text).await {
            kaya_core::channels::log_channel_warn(
                "remote_card_confirm_push_failed",
                "remote_card_confirm_push_failed",
                serde_json::json!({ "error": e }),
            )
            .await;
        }
    }
    if !fire_resume {
        return None;
    }
    let chat_id = target?;
    if sender.is_empty() || !sender_allowed(allowlist, &sender) {
        return None;
    }
    Some(CardGrantResume {
        chat_id,
        sender,
        text: remote_grant_resume_text(
            locale,
            &payload.grant_id,
            &payload.device_id,
            &payload.pane_id,
            &payload.agent_id,
            &payload.generation,
        ),
        write_watch: None,
        remote_grant_id: Some(pending_key),
        expected_conversation_id,
        remote_target_pin: Some(PinnedRemoteTarget {
            device_id: payload.device_id,
            pane_id: payload.pane_id,
            agent_id: payload.agent_id,
            generation: payload.generation,
        }),
        captured_account_epoch,
        captured_binding_epoch,
    })
}

async fn recv_remote_grant_notice(
    rx: &mut Option<broadcast::Receiver<RemoteGrantResolvedNotice>>,
) -> RemoteGrantResolvedNotice {
    let Some(receiver) = rx.as_mut() else {
        return std::future::pending().await;
    };
    loop {
        match receiver.recv().await {
            Ok(notice) => return notice,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                *rx = None;
                return std::future::pending().await;
            }
        }
    }
}

/// 授权卡片 TTL(任务 3b):签发(iat)超过 1 小时的卡片决议无效。
/// 卡片承载「向本机 PTY 写输入 / 改 agent 配置」的授权,超窗的旧卡
/// 上下文(tab/pid/配置键)大概率已失效,批准它反而危险。
const CARD_GRANT_TTL_SECS: i64 = 3600;

/// 过期提示文案(任务 3b,zh/en,locale 语义同 [`card_confirm_text`])。
fn card_expired_text(locale: &str) -> &'static str {
    if locale_is_en(locale) {
        "⚠️ This authorization request has expired — please trigger it again in kaya."
    } else {
        "⚠️ 该授权请求已过期,请重新触发。"
    }
}

/// 续跑路径的实时会话/停机/账号撤销上下文（#18 Window b）：
/// 把 `shutdown_rx`、`session_revocation_gate`（严格叶锁）、`account_epoch` 与
/// `session_binding_epoch` 打包，在 `dispatch_grant_resume` 中装配进 `TurnConfig::inbound_gate`，
/// 与 `mirror_on_turn_start` / `stop_handle` / `AuthState::replace_snapshot` 原子线性化。
#[derive(Clone)]
struct ResumeRevocationCtx {
    shutdown_rx: watch::Receiver<bool>,
    session_revocation_gate: Arc<StdMutex<watch::Sender<bool>>>,
    account_epoch: Arc<AtomicU64>,
    session_binding_epoch: Arc<AtomicU64>,
    #[cfg(test)]
    after_precheck_hook:
        Option<Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>>,
}

#[cfg(test)]
impl ResumeRevocationCtx {
    fn new_live() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            shutdown_rx: rx,
            session_revocation_gate: Arc::new(StdMutex::new(tx)),
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            after_precheck_hook: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeEligibility {
    EligibleNow,
    WaitInFlight,
    ConversationChanged,
    Revoked,
}

async fn check_resume_eligibility_with_epochs(
    resume: &CardGrantResume,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &AbortFlags,
    kind: ChannelKind,
    account_epoch: Option<&Arc<AtomicU64>>,
    binding_epoch: Option<&Arc<AtomicU64>>,
) -> ResumeEligibility {
    if let (Some(cap_acc), Some(live_acc)) = (resume.captured_account_epoch, account_epoch) {
        if live_acc.load(Ordering::SeqCst) != cap_acc {
            return ResumeEligibility::Revoked;
        }
    }
    let key = session_key(kind, &resume.chat_id);
    let current_conv = {
        let sg = sessions.lock().await;
        if let (Some(cap_bind), Some(live_bind)) = (resume.captured_binding_epoch, binding_epoch) {
            if live_bind.load(Ordering::SeqCst) != cap_bind {
                return ResumeEligibility::ConversationChanged;
            }
        }
        sg.get(&key)
    };
    if let Some(expected_conv) = &resume.expected_conversation_id {
        if current_conv.as_deref() != Some(expected_conv.as_str()) {
            return ResumeEligibility::ConversationChanged;
        }
    }
    match current_conv {
        None => ResumeEligibility::EligibleNow,
        Some(conv) => {
            if abort_flags.lock().await.contains_key(&conv) {
                ResumeEligibility::WaitInFlight
            } else {
                ResumeEligibility::EligibleNow
            }
        }
    }
}

#[cfg(test)]
async fn check_resume_eligibility(
    resume: &CardGrantResume,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &AbortFlags,
    kind: ChannelKind,
) -> ResumeEligibility {
    check_resume_eligibility_with_epochs(resume, sessions, abort_flags, kind, None, None).await
}

/// 批准后是否还值得补合成回合(2026-08-23 二审加入):目标 chat 解析
/// 出的 conversation 此刻若已有在途 turn(abort_flags 里有其条目,
/// AbortFlagGuard 在回合结束时移除),返回 false —— 与桌面
/// respondGrantRequest 的 `!llmStreaming` 守卫同义:在途回合的下一
/// 次工具调用会自然吃到新授权,不必(也不该)用合成 turn 打断它
/// (打断会丢在途回合已产出的回复)。无会话映射(尚无在途 turn)
/// 或映射的 conv 无在途 turn → true。
#[cfg(test)]
async fn resume_eligible(
    resume: &CardGrantResume,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &AbortFlags,
    kind: ChannelKind,
) -> bool {
    check_resume_eligibility(resume, sessions, abort_flags, kind).await
        == ResumeEligibility::EligibleNow
}

/// 延迟补回合的上限等待(2026-08-25):在途回合超过此时长仍未结束
/// 就放弃补回合 —— grant 已写入共享 store,用户下一条消息自然吃到,
/// 与「allow 但无目标 chat」的兜底语义一致。
const DEFERRED_RESUME_MAX_WAIT: Duration = Duration::from_secs(120);
/// 在途回合是否结束的轮询间隔。
const DEFERRED_RESUME_POLL: Duration = Duration::from_millis(500);

/// 延迟补回合的判定结果(2026-08-25 review Fix:app_log 必须能区分
/// 丢弃原因,否则排障时「正常去重」与「超时放弃」混为一谈)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredResumeVerdict {
    /// 在途回合结束且授权未被消费 → 补回合。
    Fire,
    /// 在途回合已自行消费授权(决议时刻后有成功写入)→ 不补。
    DropConsumed,
    /// 原会话已被重置/切换/解绑 → 放弃补回合，绝不注入到新会话。
    DropConversationChanged,
    /// 超 max_wait 在途回合仍未结束 → 放弃(grant 已在 store)。
    DropTimeout,
    /// 等待期间渠道被 stop / restart(shutdown 触发)或账号切换 → 放弃:
    /// 「stop 仍显式」是项目不变量,已停止实例不得再经旧 transport
    /// 外发消息或跑 LLM turn。
    DropStopped,
}

impl DeferredResumeVerdict {
    fn as_log_str(self) -> &'static str {
        match self {
            Self::Fire => "fire",
            Self::DropConsumed => "consumed",
            Self::DropConversationChanged => "conversation_changed",
            Self::DropTimeout => "timeout",
            Self::DropStopped => "channel_stopped",
        }
    }
}

/// 延迟补回合判定(2026-08-25 修复「飞书卡片第一次批准被吞」)。
#[cfg(test)]
async fn deferred_resume_should_fire(
    resume: &CardGrantResume,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &AbortFlags,
    terminal_writers: &kaya_core::pty::TerminalWriterStore,
    kind: ChannelKind,
    max_wait: Duration,
    shutdown: watch::Receiver<bool>,
) -> DeferredResumeVerdict {
    deferred_resume_should_fire_with_epochs(
        resume,
        sessions,
        abort_flags,
        terminal_writers,
        kind,
        max_wait,
        shutdown,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn deferred_resume_should_fire_with_epochs(
    resume: &CardGrantResume,
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &AbortFlags,
    terminal_writers: &kaya_core::pty::TerminalWriterStore,
    kind: ChannelKind,
    max_wait: Duration,
    mut shutdown: watch::Receiver<bool>,
    account_epoch: Option<&Arc<AtomicU64>>,
    binding_epoch: Option<&Arc<AtomicU64>>,
) -> DeferredResumeVerdict {
    // Fast path:stop/restart 可能发生在 spawn 与本函数首次轮询之间;
    // `changed()` 只通知订阅之后的新值,先 borrow 检查一次(与
    // inbound.rs abort watcher / agent.rs wait_for_abort 同款)。
    if *shutdown.borrow() {
        return DeferredResumeVerdict::DropStopped;
    }
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        if let Some((tab_id, decided_at)) = &resume.write_watch {
            if kaya_core::pty::writer_store::has_write_since(terminal_writers, tab_id, *decided_at)
            {
                return DeferredResumeVerdict::DropConsumed;
            }
        }
        match check_resume_eligibility_with_epochs(
            resume,
            sessions,
            abort_flags,
            kind,
            account_epoch,
            binding_epoch,
        )
        .await
        {
            ResumeEligibility::EligibleNow => return DeferredResumeVerdict::Fire,
            ResumeEligibility::ConversationChanged => {
                return DeferredResumeVerdict::DropConversationChanged
            }
            ResumeEligibility::Revoked => return DeferredResumeVerdict::DropStopped,
            ResumeEligibility::WaitInFlight => {}
        }
        if std::time::Instant::now() >= deadline {
            return DeferredResumeVerdict::DropTimeout;
        }
        tokio::select! {
            _ = tokio::time::sleep(DEFERRED_RESUME_POLL) => {}
            _ = shutdown.changed() => return DeferredResumeVerdict::DropStopped,
        }
    }
}

/// 远程授权续跑回合的代际钉死包装（#9-Rust）：当 `resume.remote_target_pin` 存在时，
/// 把 `cfg.remote_bridge` 包进 `GenerationPinnedRemoteBridge`，确保续跑回合绝不能向
/// 换代后的同 pane 新实例写入或读取。
fn pin_turn_cfg_for_resume(cfg: &mut TurnConfig, resume: &CardGrantResume) {
    if let Some(pin) = resume.remote_target_pin.clone() {
        if let Some(bridge) = cfg.remote_bridge.take() {
            cfg.remote_bridge = Some(Arc::new(GenerationPinnedRemoteBridge::new(bridge, pin)));
        }
    }
}

/// 合成补回合 host 消息并走 dispatch_inbound_inner（#18 Window b 完整闭环）：
/// 在 `sessions.lock().await` 内核验 `expected_conversation_id` 与代际并捕获 `captured_binding_epoch`，
/// 再把 `cfg.expected_conversation_id` 与带 `session_revocation_gate` 的 `InboundRevocationGate`
/// 注入 `handle_inbound`，确保从预检到 `append_message_with_guard` / `abort_flags` / `turn_origins`
/// 的任意并发切换、登出或停机均零污染中止。
#[allow(clippy::too_many_arguments)]
async fn dispatch_grant_resume<R: tauri::Runtime>(
    kind: ChannelKind,
    locale: &str,
    resume: CardGrantResume,
    allowlist: &[String],
    app: &AppHandle<R>,
    state: &ChannelState,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: AbortFlags,
    mut cfg: TurnConfig,
    clients: ClientFactory,
    transport: Arc<dyn ChannelTransport>,
    revocation: ResumeRevocationCtx,
) {
    if *revocation.shutdown_rx.borrow() {
        return;
    }
    let live_account_epoch = revocation.account_epoch.load(Ordering::SeqCst);
    if let Some(cap_account) = resume.captured_account_epoch {
        if live_account_epoch != cap_account {
            return;
        }
    }
    let expected_account_epoch = resume.captured_account_epoch.unwrap_or(live_account_epoch);

    let (captured_binding_epoch, conv_changed) = {
        let sessions_guard = sessions.lock().await;
        if *revocation.shutdown_rx.borrow()
            || revocation.account_epoch.load(Ordering::SeqCst) != expected_account_epoch
        {
            return;
        }
        let key = session_key(kind, &resume.chat_id);
        let current_conv = sessions_guard.get(&key);
        let live_binding = revocation.session_binding_epoch.load(Ordering::SeqCst);
        let expected_mismatch = resume
            .expected_conversation_id
            .as_deref()
            .is_some_and(|exp| current_conv.as_deref() != Some(exp));
        let binding_mismatch = resume
            .captured_binding_epoch
            .is_some_and(|cap| live_binding != cap);
        (live_binding, expected_mismatch || binding_mismatch)
    };
    if conv_changed {
        let _ = transport
            .push_text(
                &resume.chat_id,
                conversation_reset_resume_dropped_text(locale),
            )
            .await;
        return;
    }

    #[cfg(test)]
    if let Some(ref hook) = revocation.after_precheck_hook {
        hook().await;
    }

    cfg.expected_conversation_id = resume.expected_conversation_id.clone();
    let gate_shutdown = revocation.shutdown_rx.clone();
    let gate_account = revocation.account_epoch.clone();
    let gate_binding = revocation.session_binding_epoch.clone();
    let live_predicate: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
        !*gate_shutdown.borrow()
            && gate_account.load(Ordering::SeqCst) == expected_account_epoch
            && gate_binding.load(Ordering::SeqCst) == captured_binding_epoch
    });
    cfg.inbound_gate = Some(InboundRevocationGate::new(
        revocation.shutdown_rx.clone(),
        Some(revocation.session_revocation_gate.clone()),
        Some(live_predicate),
    ));

    pin_turn_cfg_for_resume(&mut cfg, &resume);
    let chat_id_for_notice = resume.chat_id.clone();
    let msg = InboundMessage {
        // 2026-09-20 终评 C-1:kind 随行传递本实例渠道(此前硬编码
        // Feishu,Slack 卡片批准的补回合会落到 `feishu:` 错键)。
        kind,
        chat_id: resume.chat_id,
        msg_id: format!("grant-resume-{}", uuid::Uuid::new_v4().simple()),
        text: resume.text,
        // 操作者已过了 dispatch_card_action 的准入闸;dispatch_inbound
        // 会再过一次同一 allowlist(defense in depth),正常放行。
        sender: resume.sender,
    };
    if let Err(err) = dispatch_inbound_inner(
        msg,
        allowlist,
        app,
        state,
        sessions,
        conversations,
        dedup,
        abort_flags,
        cfg,
        clients,
        transport.clone(),
    )
    .await
    {
        // 若因并发会话绑定变更（而非停机或切号）触发了门控撤销，向用户补发会话切换跳过提示；
        // 停机或账号变更则静默放弃。`conversation_changed` 已由 dispatch_inbound_inner 推送。
        if (err == "remote_shutdown" || err == "channel_stopped")
            && !*revocation.shutdown_rx.borrow()
            && revocation.account_epoch.load(Ordering::SeqCst) == expected_account_epoch
            && revocation.session_binding_epoch.load(Ordering::SeqCst) != captured_binding_epoch
        {
            let _ = transport
                .push_text(
                    &chat_id_for_notice,
                    conversation_reset_resume_dropped_text(locale),
                )
                .await;
        }
    }
}

/// 补回合 Fire 的 per-chat 串行化出口(2026-09-06,任务 4/H3)。
/// 立即路径(spawn)与 deferred Fire 共用:先拿 per-chat 串行锁,
/// 锁内用 deferred_resume_should_fire_with_epochs **复查**在途 —— 同 chat 上一个
/// 补回合的 dispatch 已同步完成 abort 注册(handle_inbound 同步段),
/// 这里必然读到「在途」;仍在途则轮询等其结束(上限
/// DEFERRED_RESUME_MAX_WAIT / 渠道 stop 放弃,语义同延迟补回合)。
/// 判 Fire 才 dispatch,且 dispatch 全程持锁 —— 下一个补回合拿到锁
/// 时本回合的 abort flag 已注册,不再互踢。
///
/// 消费检查(write_watch)由复查继承:等待期间在途回合自己吃到
/// 授权的,复查判 DropConsumed,不重复补。
#[allow(clippy::too_many_arguments)]
async fn fire_grant_resume_serialized<R: tauri::Runtime>(
    serializer: &ConvSerialize,
    kind: ChannelKind,
    locale: &str,
    resume: CardGrantResume,
    allowlist: &[String],
    app: &AppHandle<R>,
    state: &ChannelState,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: AbortFlags,
    cfg: TurnConfig,
    clients: ClientFactory,
    transport: Arc<dyn ChannelTransport>,
    revocation: ResumeRevocationCtx,
) {
    let chat_key = session_key(kind, &resume.chat_id);
    let lock = serializer.lock_for(&chat_key);
    let _guard = lock.lock().await;
    let verdict = deferred_resume_should_fire_with_epochs(
        &resume,
        &sessions,
        &abort_flags,
        &cfg.terminal_writers,
        kind,
        DEFERRED_RESUME_MAX_WAIT,
        revocation.shutdown_rx.clone(),
        Some(&revocation.account_epoch),
        Some(&revocation.session_binding_epoch),
    )
    .await;
    if verdict != DeferredResumeVerdict::Fire {
        let _ = kaya_core::app_log::io::append_line(
            "channel",
            "info",
            serde_json::json!({
                "event": "grant_resume_serialized_dropped",
                "reason": verdict.as_log_str(),
            }),
        )
        .await;
        if verdict == DeferredResumeVerdict::DropConversationChanged {
            let _ = transport
                .push_text(
                    &resume.chat_id,
                    conversation_reset_resume_dropped_text(locale),
                )
                .await;
        }
        return;
    }
    dispatch_grant_resume(
        kind,
        locale,
        resume,
        allowlist,
        app,
        state,
        sessions,
        conversations,
        dedup,
        abort_flags,
        cfg,
        clients,
        transport,
        revocation,
    )
    .await;
}

/// 延迟补回合的去重 key(2026-08-25 review Fix 2):
/// - RemoteTerminalWrite 按 `(chat, remote:(device_id, grant_id))` 粒度 ——
///   同 chat 里两笔不同远程授权卡是独立的待决请求，绝不能按 chat 级去重吞掉后者；
/// - TerminalWrite 按 `(chat, tab)` 粒度；
/// - ConfigEdit 无 tab 维度，退化为 chat 级。
fn deferred_resume_key(kind: ChannelKind, resume: &CardGrantResume) -> String {
    let base = session_key(kind, &resume.chat_id);
    if let Some(grant_id) = &resume.remote_grant_id {
        return format!("{base}#remote:{grant_id}");
    }
    match &resume.write_watch {
        Some((tab_id, _)) => format!("{base}#{tab_id}"),
        None => base,
    }
}

/// 延迟补回合去重登记:同 key 已有等待中的 deferred task → false
/// (不再 spawn,重复点卡片幂等);否则登记并返回 true。deferred
/// task 退出时必须移除 key(否则该 key 永久无法再补回合)。抽函数
/// 让「重复登记被拒 / 移除后可再登记」可离线单测(review Fix 4)。
async fn try_register_deferred_resume(
    keys: &Arc<Mutex<std::collections::HashSet<String>>>,
    key: &str,
) -> bool {
    keys.lock().await.insert(key.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn schedule_card_grant_resume<R: tauri::Runtime>(
    kind: ChannelKind,
    locale: String,
    resume: CardGrantResume,
    allowlist: Vec<String>,
    app: AppHandle<R>,
    state: ChannelState,
    sessions: Arc<Mutex<SessionMap>>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: AbortFlags,
    cfg: TurnConfig,
    clients: ClientFactory,
    transport: Arc<dyn ChannelTransport>,
    revocation: ResumeRevocationCtx,
    serializer: Arc<ConvSerialize>,
    deferred_keys: Arc<Mutex<std::collections::HashSet<String>>>,
) {
    if *revocation.shutdown_rx.borrow() {
        return;
    }
    match check_resume_eligibility_with_epochs(
        &resume,
        &sessions,
        &abort_flags,
        kind,
        Some(&revocation.account_epoch),
        Some(&revocation.session_binding_epoch),
    )
    .await
    {
        ResumeEligibility::Revoked => {}
        ResumeEligibility::ConversationChanged => {
            let _ = kaya_core::app_log::io::append_line(
                "channel",
                "info",
                serde_json::json!({
                    "event": "grant_resume_dropped",
                    "reason": DeferredResumeVerdict::DropConversationChanged.as_log_str(),
                }),
            )
            .await;
            let _ = transport
                .push_text(
                    &resume.chat_id,
                    conversation_reset_resume_dropped_text(&locale),
                )
                .await;
        }
        ResumeEligibility::EligibleNow => {
            tokio::spawn(async move {
                fire_grant_resume_serialized(
                    &serializer,
                    kind,
                    &locale,
                    resume,
                    &allowlist,
                    &app,
                    &state,
                    sessions,
                    conversations,
                    dedup,
                    abort_flags,
                    cfg,
                    clients,
                    transport,
                    revocation,
                )
                .await;
            });
        }
        ResumeEligibility::WaitInFlight => {
            let key = deferred_resume_key(kind, &resume);
            if try_register_deferred_resume(&deferred_keys, &key).await {
                let writers = cfg.terminal_writers.clone();
                tokio::spawn(async move {
                    let verdict = deferred_resume_should_fire_with_epochs(
                        &resume,
                        &sessions,
                        &abort_flags,
                        &writers,
                        kind,
                        DEFERRED_RESUME_MAX_WAIT,
                        revocation.shutdown_rx.clone(),
                        Some(&revocation.account_epoch),
                        Some(&revocation.session_binding_epoch),
                    )
                    .await;
                    let _ = kaya_core::app_log::io::append_line(
                        "channel",
                        "info",
                        serde_json::json!({
                            "event": if verdict == DeferredResumeVerdict::Fire { "grant_resume_fired" } else { "grant_resume_dropped" },
                            "reason": verdict.as_log_str(),
                        }),
                    )
                    .await;
                    if verdict == DeferredResumeVerdict::Fire {
                        fire_grant_resume_serialized(
                            &serializer,
                            kind,
                            &locale,
                            resume,
                            &allowlist,
                            &app,
                            &state,
                            sessions,
                            conversations,
                            dedup,
                            abort_flags,
                            cfg,
                            clients,
                            transport,
                            revocation,
                        )
                        .await;
                    } else if verdict == DeferredResumeVerdict::DropConversationChanged {
                        let _ = transport
                            .push_text(
                                &resume.chat_id,
                                conversation_reset_resume_dropped_text(&locale),
                            )
                            .await;
                    }
                    deferred_keys.lock().await.remove(&key);
                });
            }
        }
    }
}

// ─── interaction host 注入(2026-08-28)─────────────────────────────────────

/// 延迟注入的上限等待(语义同 DEFERRED_RESUME_MAX_WAIT):在途回合超过
/// 此时长仍未结束就放弃 —— 事件已过期,补一条两分钟前的「在等你决策」
/// 是打扰不是感知。
const DEFERRED_INTERACT_MAX_WAIT: Duration = Duration::from_secs(120);

/// 事件指纹:(kind, agent_id, excerpt)。同 tab 同内容的状态重复到达
/// (watcher 去抖窗口外重发 / 冷却到期后再报)不重复注入;excerpt 变化
/// = 新决策点/新空闲,指纹不同自然放行。resolved / busy / agent_exited
/// 到达时按 tab 清除(notify 入口),与桌面 idleReportedFp 同款语义。
fn interaction_fingerprint(view: &TuiInteractionPayloadView) -> String {
    format!("{}\n{}\n{}", view.kind, view.agent_id, view.excerpt)
}

/// host 注入文案(zh/en,locale 语义同 [`notify_text`])。对齐桌面
/// codingMode.ts 的 hostWaiting / hostIdle 语义(kaya 只报告和询问,
/// 不擅自代办),并写明:
/// - `[host]` 前缀与「kaya 自动报告」身份(与卡片补回合的 host 文案
///   同款,LLM 据此区分用户消息与 host 消息);
/// - 事件发生时间 —— 延迟注入补发时(在途回合结束后)事件可能已是
///   数十秒前,时间戳让 LLM 能判断时效(「总是补,宁多勿漏」取舍的
///   配套,见 try_inject_interaction 头注释);
/// - excerpt 已过 watcher 侧 scrub,且 handle_inbound 的 guard 会再过
///   一道(进 LLM 的文本必过 scrub,defense in depth);
/// - tab 标识双写(2026-09-06,任务 6):展示名(`tab_label`,用户可
///   辨认的 pane 标题)+ 原始 tab_id(LLM 调 terminal_read 的实参
///   必须用 id,展示名不能替代)。
fn interaction_host_text(
    locale: &str,
    view: &TuiInteractionPayloadView,
    tab_label: &str,
) -> String {
    let en = locale_is_en(locale);
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let (tab_id, agent, excerpt) = (&view.tab_id, &view.agent_id, &view.excerpt);
    match (en, view.kind.as_str()) {
        (false, "waiting") => format!(
            "[host] kaya 自动报告({ts}):tab「{tab_label}」(tab_id: {tab_id})的 {agent} 正在等待用户决策。画面摘要(已脱敏):{excerpt}。请用 terminal_read 查看该 tab 画面(tab_id 用 \"{tab_id}\"),向用户转达对方需要什么决策并询问指示;未经用户明确指示不要擅自代为批准或选择。"
        ),
        (false, _) => format!(
            "[host] kaya 自动报告({ts}):tab「{tab_label}」(tab_id: {tab_id})的 {agent} 似乎已完成当前任务(画面已空闲)。画面摘要(已脱敏):{excerpt}。请用 terminal_read 读取该 tab 结果(tab_id 用 \"{tab_id}\"),向用户简要总结进展并询问下一步。"
        ),
        (true, "waiting") => format!(
            "[host] kaya auto-report ({ts}): {agent} in tab \"{tab_label}\" (tab_id: {tab_id}) is waiting for a user decision. Screen excerpt (scrubbed): {excerpt}. Use terminal_read with tab_id \"{tab_id}\" to view that tab, relay what decision is needed and ask the user for instructions; do not approve or choose on the user's behalf without explicit instruction."
        ),
        (true, _) => format!(
            "[host] kaya auto-report ({ts}): {agent} in tab \"{tab_label}\" (tab_id: {tab_id}) appears to have finished its current task (screen idle). Screen excerpt (scrubbed): {excerpt}. Use terminal_read with tab_id \"{tab_id}\" to read that tab's result, briefly summarize the progress and ask the user for next steps."
        ),
    }
}

/// 镜像 conv 上 watcher 通知的延迟窗口(2026-10-07,IM 镜像降噪 ②):
/// 给桌面 host 回合(前端 watcher 监听 → codingMode fire → llm_chat)
/// 留出到达时间;窗口内回合扇出到 IM 即取消通知,超时才补发。
const NOTIFY_DEFER: Duration = Duration::from_secs(5);

/// 一条待发的延迟 watcher 通知(见 [`RuntimeHandle::pending_notify`])。
struct PendingNotify {
    kind: String,
    chat_id: String,
    text: String,
    /// 延迟 task 的中止句柄:consume / 覆盖登记 / stop_handle 时 abort。
    abort: tokio::task::AbortHandle,
}

/// 登记一条延迟 watcher 通知(2026-10-07,IM 镜像降噪 ②,notify 的
/// DeferPush 分支):同 tab 已有 pending 时 abort 旧任务覆盖(最新事件
/// 赢,与 interaction_deferred 同语义);到点时条目仍在(未被
/// [`ChannelState::consume_pending_notify`] 消费 / 未被覆盖 / 未被
/// stop_handle 清表)才 push_text。窗口内关镜像由 channel_set_mirror
/// 清表兜底(开关关则待发通知不外发)。
/// defer 时长参数化供测试注入小值。
fn schedule_deferred_notify(
    pending: Arc<StdMutex<HashMap<String, PendingNotify>>>,
    transport: Arc<dyn ChannelTransport>,
    channel_kind: String,
    tab_id: String,
    kind: String,
    chat_id: String,
    text: String,
    defer: Duration,
) {
    let task = tokio::spawn({
        let pending = pending.clone();
        let tab_id = tab_id.clone();
        async move {
            tokio::time::sleep(defer).await;
            // 取出即消费:条目不在(已被 llm_chat 消费 / 被新事件覆盖 /
            // 渠道 stop / 关镜像清表)直接退,零出站。
            let Some(entry) = pending.lock().remove(&tab_id) else {
                return;
            };
            if let Err(e) = transport.push_text(&entry.chat_id, &entry.text).await {
                eprintln!("[channel] deferred interaction notify push failed: {e}");
                kaya_core::channels::log_channel_warn(
                    "interaction_notify_push_failed",
                    "interaction_notify_push_failed",
                    serde_json::json!({
                        "kind": channel_kind,
                        "error": e,
                        "deferred": true,
                        "event_kind": entry.kind,
                    }),
                )
                .await;
            }
        }
    });
    if let Some(old) = pending.lock().insert(
        tab_id,
        PendingNotify {
            kind,
            chat_id,
            text,
            abort: task.abort_handle(),
        },
    ) {
        old.abort.abort();
    }
}

/// try_inject_interaction 的判定结果(2026-08-28 review Important-2):
/// 立即注入的 dispatch 不持 runtime 锁 await(handle_inbound 同步段含
/// 会话落盘 I/O,watcher 2s 轮询循环绝不能等),闸判定通过后句柄克隆
/// 进 plan 交回调用方,drop(runtime 锁)再 spawn 即发即弃。
enum InjectDecision {
    /// 注入不了(无绑定会话 / 句柄损坏)→ 落回原 push。
    Push,
    /// 注入不了且绑定 conv 是桌面托管的镜像 conv(2026-10-07,降噪 ②):
    /// 不立即 push —— 调用方登记 NOTIFY_DEFER 延迟通知,桌面 host 回合
    /// 经镜像扇出(llm_chat 消费点)到达即取消;回合没来才补发。
    /// 此前这里落 Push:同一事件「通知 push + host 回合镜像」双发。
    DeferPush,
    /// 已消费(指纹去重命中 / 已登记延迟 task):不注入也不 push。
    Consumed,
    /// 闸 1-4 已过,立即注入:调用方 spawn [`spawn_interaction_dispatch`]
    /// (Box:clippy large_enum_variant,plan 只在立即路径构造)。
    DispatchNow(Box<InteractionDispatch>),
}

/// 一次 interaction host 注入所需的全部 owned 句柄(立即路径与 deferred
/// Fire 共用):全部从 RuntimeHandle 克隆而来,不借用 runtime 锁。
/// 2026-09-06(任务 4/5):+ serializer(per-chat 串行锁,H3)、
/// mirror_convs / shutdown(注册前最后一刻复查,H6/H7)。
struct InteractionDispatch {
    kind: ChannelKind,
    chat_id: String,
    /// 合成 host 消息([`interaction_host_text`])。
    host_text: String,
    /// dispatch 失败时的兜底 push 文本(notify_text 同款,review Minor-4)。
    fallback_text: String,
    sessions: Arc<Mutex<SessionMap>>,
    inject: InteractionInjectCtx,
    abort_flags: AbortFlags,
    transport: Arc<dyn ChannelTransport>,
    /// 桌面镜像 conv 集合(Arc 共享,复查用,H6)。
    mirror_convs: Arc<StdMutex<std::collections::HashSet<String>>>,
    /// per-chat 串行锁表(H3):与卡片补回合同一把锁。
    serializer: Arc<ConvSerialize>,
    /// 本实例 shutdown 挂钩:等待在途结束期间渠道 stop → 放弃注入
    /// (「stop 仍显式」不变量,已停止实例不外发)。
    shutdown: watch::Receiver<bool>,
}

/// 延迟注入判定结果(app_log 必须能区分丢弃原因,同 DeferredResumeVerdict
/// 的 review Fix 教训)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredInteractVerdict {
    /// 在途回合结束 → 补注入。
    Fire,
    /// 等待期间指纹被清/被更新(resolved / busy / agent_exited 到达,
    /// 或有更新事件接管)→ 状态已作废,不补(Resolved 语义:菜单已解除
    /// 就不补)。
    DropResolved,
    /// 会话绑定丢失(sessions 里该 chat 无映射)→ 不补。
    DropUnbound,
    /// 超 max_wait 在途回合仍未结束 → 放弃(事件已过期)。
    DropTimeout,
    /// 等待期间渠道 stop/restart → 放弃(「stop 仍显式」不变量)。
    DropStopped,
}

impl DeferredInteractVerdict {
    fn as_log_str(self) -> &'static str {
        match self {
            Self::Fire => "fire",
            Self::DropResolved => "resolved",
            Self::DropUnbound => "unbound",
            Self::DropTimeout => "timeout",
            Self::DropStopped => "channel_stopped",
        }
    }
}

/// 延迟注入判定(参照 deferred_resume_should_fire,2026-08-28):轮询等
/// 在途回合结束后补注入。与 deferred resume 的差异:
/// - 无消费检查:terminal_read 没有「读台账」(has_write_since 管的是
///   写),在途回合是否已看到画面无从判定 —— 总是补,文本写明事件时间
///   (宁多勿漏,见 try_inject_interaction 头注释);
/// - 多了指纹存活检查:Resolved 语义直接可读(interaction_inject_fp
///   由 notify 入口在 resolved / busy / agent_exited 时按 tab 清理),
///   菜单已解除/状态已更新就不再补;
/// - conv 每 tick 重解析(等待期间镜像迁移可能改绑);绑定丢失即放弃。
///
/// 返回 (verdict, Fire 时实际解析到的 conv)。Fire 的 conv 可能与登记时
/// 不同 —— documented limitation(review Minor-5,维持):Fire 时刻
/// **不复查** mirror_convs,等待期间目标 conv 若已变成桌面托管的镜像
/// conv 仍会注入(与闸 2 的登记时判定可能脱节;代价是与桌面 host 回合
/// 各起一轮,signal-prev 互踢一次,可接受)。调用方把 Fire 的 conv 与
/// 登记时 conv 比对,app_log 记 conv_changed 供排障。
#[allow(clippy::too_many_arguments)]
async fn deferred_interaction_should_fire(
    sessions: &Arc<Mutex<SessionMap>>,
    abort_flags: &AbortFlags,
    fps: &Arc<StdMutex<HashMap<(String, String), String>>>,
    chat_key: &str,
    tab_id: &str,
    fp: &str,
    max_wait: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> (DeferredInteractVerdict, Option<String>) {
    // Fast path(同 deferred_resume_should_fire):stop/restart 可能发生
    // 在 spawn 与首次轮询之间,先 borrow 检查一次。
    if *shutdown.borrow() {
        return (DeferredInteractVerdict::DropStopped, None);
    }
    let fp_key = (chat_key.to_string(), tab_id.to_string());
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        // 指纹被清(状态作废)或被更新事件覆盖 → 不补。
        if fps.lock().get(&fp_key).map(String::as_str) != Some(fp) {
            return (DeferredInteractVerdict::DropResolved, None);
        }
        match sessions.lock().await.get(chat_key) {
            None => return (DeferredInteractVerdict::DropUnbound, None),
            Some(conv) => {
                if !abort_flags.lock().await.contains_key(&conv) {
                    return (DeferredInteractVerdict::Fire, Some(conv));
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return (DeferredInteractVerdict::DropTimeout, None);
        }
        tokio::select! {
            _ = tokio::time::sleep(DEFERRED_RESUME_POLL) => {}
            _ = shutdown.changed() => return (DeferredInteractVerdict::DropStopped, None),
        }
    }
}

/// 合成 interaction host 消息并走 `handle_inbound`(2026-08-28,参照
/// dispatch_grant_resume 的拼装)。刻意**不经** dispatch_inbound:
/// 消息在进程内合成,没有外部 sender —— 准入 allowlist 是「外部 sender」
/// 安全不变量,这里不为注入新开任何外部消息入口;dispatch_inbound 的
/// 副作用(改写 last_chat / 构造 mirror_ui)对合成消息也都不适用
/// (last_chat 只跟随真实的准入入站消息;注入目标已排除镜像 conv,
/// 无需 WebView 扇出)。msg_id 用 `interaction-host-<uuid>`:唯一
/// (handle_inbound dedup 拒重)且不与平台 msg_id 空间冲突。
///
/// 已知的 signal-prev 竞态(review Minor-3;2026-09-06 任务 5 已收窄):
/// 闸 4 / deferred Fire 的 abort_flags 检查与本函数内 handle_inbound
/// 注册新回合 abort(signal-prev 踢掉在途回合)之间隔了 dedup / guard /
/// 会话落盘 I/O 的窗口 —— 窗口内到达的真实用户消息先起了自己的回合,
/// 随后被本注入 signal 掉。2026-09-06 起调用方(spawn_interaction_
/// dispatch)在 per-chat 串行锁内先做「最后一刻复查」(镜像 conv /
/// 在途轮询等待),窗口已被压到最小;残余微窗口见该处头注释。
///
/// Err 原样上抛,由调用方(spawn_interaction_dispatch)记日志并回退
/// push(review Minor-4)。
#[allow(clippy::too_many_arguments)]
async fn dispatch_interaction_host(
    kind: ChannelKind,
    chat_id: String,
    text: String,
    sessions: Arc<Mutex<SessionMap>>,
    inject: InteractionInjectCtx,
    abort_flags: AbortFlags,
    transport: Arc<dyn ChannelTransport>,
) -> Result<(), String> {
    let msg = InboundMessage {
        kind,
        chat_id,
        msg_id: format!("interaction-host-{}", uuid::Uuid::new_v4().simple()),
        text,
        // 进程内合成消息,无平台 sender;handle_inbound 不消费 sender
        // (准入判定在 dispatch_inbound,这里刻意绕过,见头注释)。
        sender: "kaya-host".into(),
    };
    handle_inbound(
        msg,
        sessions,
        inject.conversations,
        inject.dedup,
        abort_flags,
        inject.cfg,
        inject.clients,
        transport,
        None, // mirror_ui:见 InteractionInjectCtx 头注释
    )
    .await
}

/// interaction 注入统一出口(2026-08-28 review Important-2):立即路径
/// 与 deferred Fire 共用 —— spawn 即发即弃,调用方(watcher 2s 轮询
/// 循环 / deferred task)都不 await dispatch,不占轮询节奏。
///
/// 2026-09-06(任务 4/5,H3/H6/H7):dispatch 前先拿 per-chat 串行锁,
/// 锁内做「注册前最后一刻」临界区复查:
/// - 闸 2 复查(H6):重新解析目标 conv 并判 mirror_convs —— 此前闸 2
///   的判定与 handle_inbound 内的 conv 再解析脱节(等待期间镜像迁移
///   可能把目标 conv 变成桌面托管),脱节后果是注入与桌面 host 回合
///   互踢。复查命中 → 回退 push(桌面链路负责感知);
/// - 在途复查(H7):目标 conv 有在途回合(闸 4 之后窗口内到达的用户
///   消息已起回合)→ 轮询等其结束(上限 DEFERRED_INTERACT_MAX_WAIT,
///   渠道 stop 放弃),而不是 signal-prev 杀掉用户回合;
/// - 绑定丢失 → 回退 push(事件不能无声消失)。
/// 残余理论窗口(确认接受):复查与 handle_inbound 同步段 abort 注册
/// 之间仍有 dedup/guard/落盘 I/O 的微窗口 —— 窗口内到达的用户消息
/// 仍可能被 signal 一次(用户可重发),串行锁已把窗口压到最小。
///
/// dispatch 失败的兜底(review Minor-4):注入已取代 push,若回合静默
/// 失败(会话落盘 I/O / client 构造等 Err)用户会什么都看不到 —— 回退
/// push 一条 notify_text 同款通知文本。取舍:闸 3 登记的指纹保留(回合
/// 可能已起、只是出站失败,摘指纹重注入会再来一轮);极端情况下「回合
/// 跑了但出站失败 + fallback push」内容重复,优于事件完全消失。
fn spawn_interaction_dispatch(plan: InteractionDispatch) {
    tokio::spawn(async move {
        let chat_key = session_key(plan.kind, &plan.chat_id);
        let lock = plan.serializer.lock_for(&chat_key);
        let _guard = lock.lock().await;
        match recheck_interaction_target(&plan, &chat_key).await {
            InteractRecheck::Fire => {}
            // 渠道已 stop:不外发(「stop 仍显式」不变量)。
            InteractRecheck::Stopped => return,
            // 镜像 conv / 绑定丢失 / 等在途超时 → 回退 push。
            InteractRecheck::FallbackPush => {
                if let Err(e) = plan
                    .transport
                    .push_text(&plan.chat_id, &plan.fallback_text)
                    .await
                {
                    eprintln!("[channel] interaction fallback push failed: {e}");
                }
                return;
            }
        }
        if let Err(e) = dispatch_interaction_host(
            plan.kind,
            plan.chat_id.clone(),
            plan.host_text,
            plan.sessions,
            plan.inject,
            plan.abort_flags,
            plan.transport.clone(),
        )
        .await
        {
            eprintln!("[channel] interaction host inject failed: {e}; fallback to push");
            if let Err(e) = plan
                .transport
                .push_text(&plan.chat_id, &plan.fallback_text)
                .await
            {
                eprintln!("[channel] interaction fallback push failed: {e}");
            }
        }
    });
}

/// spawn_interaction_dispatch 的锁内复查结果(2026-09-06,任务 5)。
enum InteractRecheck {
    /// 目标 conv 无在途回合且非镜像 conv → 注入。
    Fire,
    /// 镜像 conv(桌面链路负责)/ 绑定丢失 / 等在途超时 → 回退 push。
    FallbackPush,
    /// 等待期间渠道 stop → 放弃,不外发。
    Stopped,
}

/// 注入目标的最后一刻复查(任务 5,H6/H7):调用方必须已持有该 chat 的
/// 串行锁(spawn_interaction_dispatch)。解析 conv 与 mirror_convs
/// 判定同临界区;在途则轮询等结束(上限同 DEFERRED_INTERACT_MAX_WAIT
/// —— 补回合语义放宽为「等到在途结束」,事件时效由 host 文本里的
/// 发生时间戳兜住)。
async fn recheck_interaction_target(plan: &InteractionDispatch, chat_key: &str) -> InteractRecheck {
    let Some(conv) = plan.sessions.lock().await.get(chat_key) else {
        return InteractRecheck::FallbackPush; // 绑定丢失:回退 push
    };
    if plan.mirror_convs.lock().contains(&conv) {
        return InteractRecheck::FallbackPush; // 镜像 conv:桌面链路负责
    }
    let deadline = std::time::Instant::now() + DEFERRED_INTERACT_MAX_WAIT;
    let mut shutdown = plan.shutdown.clone();
    // Fast path(同 deferred_resume_should_fire):stop 可能发生在
    // spawn 与首次轮询之间,先 borrow 检查一次。
    if *shutdown.borrow() {
        return InteractRecheck::Stopped;
    }
    loop {
        if !plan.abort_flags.lock().await.contains_key(&conv) {
            return InteractRecheck::Fire;
        }
        if std::time::Instant::now() >= deadline {
            return InteractRecheck::FallbackPush; // 超时:回退 push,事件不丢
        }
        tokio::select! {
            _ = tokio::time::sleep(DEFERRED_RESUME_POLL) => {}
            _ = shutdown.changed() => return InteractRecheck::Stopped,
        }
    }
}

// ─── Commands ──────────────────────────────────────────────────────────────

/// channel_start 的总闸接线(2026-08-22 一致性修复):写入 args 值并
/// 返回与 Inner 同源的 Arc —— TurnConfig 必须拿这一个 Arc(clone),
/// 绝不能新建;否则运行中扳动(channel_set_coding_mode)对 IM 失效。
fn reset_and_share_coding_mode(flag: &Arc<AtomicBool>, v: bool) -> Arc<AtomicBool> {
    flag.store(v, Ordering::Relaxed);
    flag.clone()
}

/// IM 启动的模型路由(纯推导,供启动门禁与 provider 构建共用,防两处
/// 判定漂移):非空 provider_id → 统一模型库;否则非空 api_key → BYOK;
/// 否则内置 yunhou。与下方 provider 构建分支(2026-11-09 起共用本
/// helper)逐条同源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelModelRoute {
    Library,
    Byok,
    Builtin,
}

fn channel_model_route(args: &ChannelStartArgs) -> ChannelModelRoute {
    if args
        .provider_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|id| !id.is_empty())
    {
        ChannelModelRoute::Library
    } else if !args.api_key.is_empty() {
        ChannelModelRoute::Byok
    } else {
        ChannelModelRoute::Builtin
    }
}

/// channel_start 的门禁(2026-08-25 两级门禁建立,2026-11-09 收敛为
/// 「登录 + 内置模型付费」):
/// - 所有路由先过登录门 `require_login`(BYOK / Ollama / 自有 OAuth 登录
///   即全功能;未登录 snapshot=None → "entitlement: not logged in");
/// - **仅内置 yunhou 路由**再过 `require_paid_access("builtin_chat")` —
///   IM 内置回合直连 `run_chat_loop`,不经过 llm_chat 入口的内置付费门,
///   且 `chat_access_token_for_scope` 缓存命中时不会重新核查订阅,这道
///   客户端硬门不能缺失(与桌面 llm_chat 同口径)。
///
/// 抽出原因:channel_start 命令本体持 `AppHandle<Wry>`,单测里
/// `tauri::test::mock_app()` 只给 `AppHandle<MockRuntime>`,无法直接
/// 调用命令;helper 只依赖 `State<AuthState>`(mock_app `.manage()`
/// 即可构造),`entitlement:` err 前缀与 feature 标签由本文件 mod tests 锁定。
async fn require_channel_login_access(
    auth: &State<'_, AuthState>,
    route: ChannelModelRoute,
) -> Result<Arc<ChatPrincipal>, String> {
    ChatPrincipal::capture(auth, route == ChannelModelRoute::Builtin)
        .await
        .map(Arc::new)
}

/// coding 模式开关门(2026-08-25 建立,2026-11-09 由付费门收敛为登录门,
/// 可测性理由同上):**开启**只需登录(BYOK 全功能);**关闭永远放行**
/// (fail-safe —— 未登录用户也必须能关掉,不留「开着但关不掉」的卡死态)。
pub(crate) async fn coding_mode_toggle_gate(
    auth: &State<'_, AuthState>,
    enabled: bool,
) -> Result<(), String> {
    if enabled {
        crate::auth_tauri::require_login(auth).await?;
    }
    Ok(())
}

fn build_channel_route_spec(
    args: &ChannelStartArgs,
    region: crate::auth_region::Region,
    staging: bool,
) -> crate::native_gateway_chat::NativeChatRouteSpec {
    match channel_model_route(args) {
        ChannelModelRoute::Library => {
            let provider_id = args
                .provider_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .expect("Library 路由必含非空 provider_id")
                .to_string();
            eprintln!("[channel] llm route: library provider_id={provider_id}");
            crate::native_gateway_chat::NativeChatRouteSpec::Library {
                provider_id,
                model: args.model.clone(),
            }
        }
        ChannelModelRoute::Byok => {
            eprintln!("[channel] llm route: byok base_url={}", args.base_url);
            crate::native_gateway_chat::NativeChatRouteSpec::LegacyByok {
                base_url: args.base_url.clone(),
                api_key: args.api_key.clone(),
                model: args.model.clone(),
            }
        }
        ChannelModelRoute::Builtin => {
            let builtin_base = crate::auth_region::users_base(region, staging).to_string();
            eprintln!("[channel] llm route: builtin(yunhou) base_url={builtin_base}");
            crate::native_gateway_chat::NativeChatRouteSpec::Builtin {
                region,
                staging,
                builtin_model: None,
            }
        }
    }
}

struct PreparedChannelStart {
    cfg: TurnConfig,
    clients: ClientFactory,
    sessions: Arc<Mutex<SessionMap>>,
    dedup: Arc<Mutex<MsgIdDedup>>,
    abort_flags: AbortFlags,
    feishu_probe: Option<(String, String)>,
    session_revocation_gate: Arc<StdMutex<watch::Sender<bool>>>,
    shutdown_rx: watch::Receiver<bool>,
    raw_rx: mpsc::UnboundedReceiver<WsInbound>,
    liveness_tracker: Option<LivenessTracker>,
    transport: Arc<dyn ChannelTransport>,
    bot_fut: BotFut,
}

#[allow(clippy::too_many_arguments)]
async fn prepare_channel_start_with_seams<GatewayFn, GatewayFut, SlackTokenFn, SlackTokenFut>(
    state: &ChannelState,
    llm: &LLMState,
    args: &ChannelStartArgs,
    kind: ChannelKind,
    secret: String,
    region: crate::auth_region::Region,
    staging: bool,
    resolve_gateway_client: GatewayFn,
    load_slack_app_token: SlackTokenFn,
) -> Result<PreparedChannelStart, String>
where
    GatewayFn: FnOnce(
        crate::native_gateway_chat::NativeChatRouteSpec,
        kaya_core::net::proxy::SendGate,
    ) -> GatewayFut,
    GatewayFut: std::future::Future<Output = Result<Arc<dyn LLMClient>, String>>,
    SlackTokenFn: FnOnce() -> SlackTokenFut,
    SlackTokenFut: std::future::Future<Output = Result<String, String>>,
{
    // 只读克隆同源 Arc，绝不在前置可失败校验（网关就绪 / Slack app_token /
    // transport 构建）之前覆写正在运行实例的 coding_mode 值或替换其 Arc。
    let coding_mode = state.inner.coding_mode.clone();

    // 3. TurnConfig:IM 是远程入口,scrub 固定 Strict(最激进档,
    //    inbound.rs TurnConfig 文档约定的落实点);trusted_root 与 search
    //    配置复用 LLMState 的启动期状态(同一 ~/.kaya / 同一份 tavily 配置)。
    let cfg = TurnConfig {
        turn_lifecycle: llm.turn_lifecycle.clone(),
        model: args.model.clone(),
        reasoning_model: args.reasoning_model.clone(),
        thinking_enabled: args.thinking_enabled,
        api_key: args.api_key.clone(),
        base_url: args.base_url.clone(),
        locale: parse_locale(&args.locale),
        scrub_level: ScrubLevel::Strict,
        trusted_root: llm.trusted_root.clone(),
        search_cfg: Some(llm.search_config.read().clone()),
        // 2026-08-22 镜像对齐:与桌面共享同一份 store(全部 pub 字段
        // Arc clone,与 llm_commands.rs:547-566 同源)。
        coding_mode,
        terminal_history: llm.terminal_history.clone(),
        terminal_writers: llm.terminal_writers.clone(),
        control_grants: llm.control_grants.clone(),
        config_edit_grants: llm.config_edit_grants.clone(),
        shared_tasks: state.inner.shared_tasks.clone(),
        // 2026-10-01(授权卡片可辨识标签):IM 授权卡片 detail 的 tab
        // 展示名表 —— 与 notify / host 注入文本同一份 Arc。
        tab_titles: state.inner.tab_titles.clone(),
        // 2026-09-06(任务 9):IM 回合在 abort 注册同点登记来源(Im);
        // 桌面 host 自动回合据此「不抢 IM 在途回合」。
        turn_origins: Some(state.inner.turn_origins.clone()),
        // 2026-09-07(env 三端一致性 P0):IM turn 的 run_shell 与桌面
        // chat 共享同一份 boot 捕获 + Strict scrubbed env 快照 —— 此前
        // kaya-core 侧硬编码空 map,macOS 上 IM 远程入口只有 launchd
        // 最小 PATH(brew/nvm 全部 command not found)。
        env_snapshot: llm.env_snapshot.clone(),
        // v2.4.0(2026-09-23):IM turn 与桌面共享 agent 态势注册表
        // (agent_state 工具)与注入指纹库(Task 8 态势注入用)。
        agent_registry: Some(llm.agent_state_registry.clone()),
        situation_fingerprints: Some(llm.situation_fingerprints.clone()),
        // Task 7:terminal_write 重复写入兜底表,与桌面 LLMState 共享。
        write_dedup: Some(llm.write_dedup.clone()),
        // v2.4.0(2026-09-23,Task 8):跨 Agent ToDoList 共享快照(态势块
        // 「待办 N 条」数据源),ChannelState 共享实例,channel_sync_todos
        // 写入。
        shared_todos: state.inner.shared_todos.clone(),
        remote_bridge: None,
        coordination: llm.coordination.clone(),
        inbound_gate: None,
        remote_grant_hook: None,
        expected_conversation_id: None,
    };

    // 4. 2026-11-09:分支判定收敛到 `channel_model_route`(与启动门禁同源,
    //    防两处漂移)。
    //    P1b:IM 渠道统一经本地 Model Gateway 转发；`GatewayBackedChatClient`
    //    每次 `stream_chat` 现签发带可信渠道身份的 `NativeIm` `kayacp_` grant 并随
    //    流丢弃撤销，自动跨越 `swap_snapshot` 与 TTL 窗口，网关停用或模型
    //    删禁后下一跳立即 fail-closed。
    let route_spec = build_channel_route_spec(args, region, staging);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let session_revocation_gate = Arc::new(StdMutex::new(shutdown_tx));
    let instance_authority: kaya_core::net::proxy::SendGate = Arc::new({
        let shutdown_rx = shutdown_rx.clone();
        let gate = session_revocation_gate.clone();
        move |send| {
            // 与 stop_handle 同一把叶锁，旧实例的停机票不会跟随新 factory。
            let _guard = gate.lock();
            if *shutdown_rx.borrow() {
                return false;
            }
            send();
            true
        }
    });
    let client: Arc<dyn LLMClient> = resolve_gateway_client(route_spec, instance_authority).await?;
    // ClientFactory 是 HRTB 的 Fn(&TurnConfig):闭包参数显式标注类型,
    // 否则高阶生命周期推导报 "not general enough"(inbound.rs 测试同款)。
    let clients: ClientFactory = {
        let client = client.clone();
        Arc::new(move |_cfg: &TurnConfig| client.clone())
    };

    // 5. 共享状态:sessions(~/.kaya/channels/sessions.json)+ dedup +
    //    abort 表(handle_inbound 要求跨消息共享,fix round-1 F1)。
    //    2026-08-22 镜像对齐:abort 表直接共享 LLMState 的那一份 ——
    //    桌面「停止」按钮(llm_abort 按 conv_id 查表)从此能杀掉飞书
    //    发起的 turn,反之亦然;stop_inner 因此改为只 abort 本渠道
    //    sessions 里的 conv(见 stop_inner 注释)。
    //    ⚠️ llm.home 是 $HOME 本体(lib.rs home_str 注释),不是 ~/.kaya
    //    —— 路径形状由 sessions_path_for 集中定义并有 tripwire 锁死。
    let sessions_path = sessions_path_for(&llm.home);
    if let Some(parent) = sessions_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 channels 目录失败: {e}"))?;
    }
    let sessions: Arc<Mutex<SessionMap>> =
        Arc::new(Mutex::new(SessionMap::load(sessions_path).await));
    let dedup: Arc<Mutex<MsgIdDedup>> = Arc::new(Mutex::new(MsgIdDedup::new(64)));
    let abort_flags: AbortFlags = llm.abort_flags.clone();

    // 6. bot + transport 按 kind 构建(feishu 的 transport 必须与 bot 共享
    //    同一 LarkClient 才能复用 tenant_access_token 缓存,见
    //    feishu.rs run_feishu_bot_with_client 注释;wecom 对应 shared)。
    //    feishu_probe(2026-08-22 排障):启动后用同一凭据做平台自检,
    //    必须在 secret 被 move 进 FeishuConfig 之前克隆。
    let feishu_probe = if kind == ChannelKind::Feishu {
        Some((args.app_id.clone(), secret.clone()))
    } else {
        None
    };
    // Task 12(2026-08-22):入站通道多路化 —— 飞书 WS 混发消息事件与
    // 卡片回调(card.action.trigger),统一为 WsInbound;wecom 不处理
    // 卡片,其 InboundMessage 经适配包成 WsInbound::Message(见下)。
    let (raw_tx, raw_rx) = mpsc::unbounded_channel::<WsInbound>();
    // 2026-09-06(任务 8):飞书接收侧活性观测 —— tracker 跨重连存活,
    // clone 给 bot 循环,原件存进 RuntimeHandle(channel_status 读快照)。
    // 2026-09-20:slack(Socket Mode)同款接线;wecom 无 WS 帧观测,None。
    let liveness_tracker =
        matches!(kind, ChannelKind::Feishu | ChannelKind::Slack).then(LivenessTracker::new);
    let (transport, bot_fut): (Arc<dyn ChannelTransport>, BotFut) = match kind {
        ChannelKind::Feishu => {
            let fcfg = FeishuConfig {
                app_id: args.app_id.clone(),
                app_secret: secret,
                base_url: None, // 生产走官方 https://open.feishu.cn
                ws_endpoint_url: None,
                // 2026-08-22 P2:授权卡片等出站文案语言。
                locale: parse_locale(&args.locale),
            };
            let lark = Arc::new(build_lark_client(&fcfg)?);
            let transport: Arc<dyn ChannelTransport> =
                Arc::new(FeishuTransport::with_config(&fcfg, fcfg.locale)?);
            let fut = Box::pin(run_feishu_bot_with_client_live(
                lark,
                fcfg,
                raw_tx,
                shutdown_rx.clone(),
                // B4(2026-08-26):重连循环把连接级错误实时写进共享槽,
                // status.last_error 不再只在 bot 终结时可见。
                Some(state.inner.last_error.clone()),
                liveness_tracker.clone(),
            ));
            (transport, fut)
        }
        ChannelKind::Wecom => {
            let shared = new_shared();
            let wcfg = WecomConfig {
                bot_id: args.app_id.clone(),
                secret,
                ws_url: None, // 生产走官方 wss://openws.work.weixin.qq.com
            };
            let transport: Arc<dyn ChannelTransport> = Arc::new(WecomTransport::new(
                shared.clone(),
                parse_locale(&args.locale),
            ));
            // wecom bot 的 sender 仍是 UnboundedSender<InboundMessage>
            // (wecom 不做卡片;卡片回调是飞书 / Slack 能力):架一条
            // 适配 task 包成 WsInbound。
            let (wecom_tx, mut wecom_rx) = mpsc::unbounded_channel::<InboundMessage>();
            let raw_tx_for_wecom = raw_tx;
            // 2026-08-31 review W2-3:适配 task 纳入 panic 监督(与 dispatch
            // task 同一 watchdog)—— 此前裸 spawn,panic 后入站全哑而
            // status 仍 running=true。
            let adapter_join = tokio::spawn(async move {
                while let Some(msg) = wecom_rx.recv().await {
                    if raw_tx_for_wecom.send(WsInbound::Message(msg)).is_err() {
                        break;
                    }
                }
            });
            spawn_sub_task_watchdog(
                &state.inner,
                shutdown_rx.clone(),
                "wecom_adapter",
                adapter_join,
            );
            let fut = Box::pin(run_wecom_bot_with_shared(
                shared,
                wcfg,
                wecom_tx,
                shutdown_rx.clone(),
                // B4(2026-08-26):同 feishu 分支,连接级错误实时可见。
                Some(state.inner.last_error.clone()),
            ));
            (transport, fut)
        }
        // Slack(2026-09-20 Task 5):bot token 已由步骤 2 通用路径按
        // secret_key_for(kind) 取出;app-level token(xapp-…,Socket
        // Mode 连接凭证)是 Slack 专属的第二把钥匙,同路径读取
        // (spawn_blocking + join,与步骤 2 同款 —— keyring 同步 API
        // 可能长时间阻塞)。仍在 stop_inner 之前,取不到不动旧实例。
        ChannelKind::Slack => {
            let app_token = load_slack_app_token().await?;
            let scfg = SlackConfig {
                bot_token: secret,
                app_token,
                base_url: None, // 生产走官方 https://slack.com
                locale: parse_locale(&args.locale),
            };
            let transport: Arc<dyn ChannelTransport> = Arc::new(SlackTransport::new(&scfg)?);
            let fut = Box::pin(run_slack_bot_live(
                scfg,
                raw_tx,
                shutdown_rx.clone(),
                // B4(2026-08-26):同 feishu 分支,连接级错误实时可见。
                Some(state.inner.last_error.clone()),
                liveness_tracker.clone(),
            ));
            (transport, fut)
        }
        // remote 不是 IM 渠道,不经 channel_start 启动,不可达
        // (kind 只经 parse_channel_kind 构造)。
        ChannelKind::Remote => unreachable!("remote is not an IM channel"),
    };

    // 7. 隐式 stop 旧实例(所有可失败校验已过,此刻才动运行中的实例与共享标志)。
    stop_inner(&state.inner).await;

    // 2026-08-22 一致性修复 + R1-11:直到网关解析、Slack 第二钥匙与
    // transport 构建全部成功且旧实例已停后,才将本次 args.coding_mode
    // 写入同源共享 Arc,避免失败的 start 篡改仍在运行的旧实例总闸。
    let _ = reset_and_share_coding_mode(&state.inner.coding_mode, args.coding_mode);

    Ok(PreparedChannelStart {
        cfg,
        clients,
        sessions,
        dedup,
        abort_flags,
        feishu_probe,
        session_revocation_gate,
        shutdown_rx,
        raw_rx,
        liveness_tracker,
        transport,
        bot_fut,
    })
}

/// 启动一个 IM channel 实例。流程:校验 → keychain 取 secret →
/// TurnConfig → provider 构建 → spawn bot + 准入过滤 dispatch → 存
/// RuntimeHandle。重复 start 先隐式 stop 旧实例。
///
/// 所有同步校验(kind / allowlist / secret)都在动旧实例**之前**完成
/// —— 参数非法或凭据缺失时,正在运行的实例不受影响。
#[tauri::command]
pub async fn channel_start(
    state: State<'_, ChannelState>,
    llm: State<'_, LLMState>,
    app: AppHandle,
    args: ChannelStartArgs,
) -> Result<(), String> {
    // 门禁最先校验(2026-08-25 门禁建立,2026-11-09 收敛):登录门 + 仅
    // 内置路由的 builtin_chat 付费门;未通过时正在运行的旧实例不受影响
    // (与下方同步校验同一排序原则)。
    let principal =
        require_channel_login_access(&app.state::<AuthState>(), channel_model_route(&args)).await?;

    // 1. 校验 kind ∈ {feishu, wecom, slack} + allowlist 非空(spec §3.3:
    //    准入 allowlist 为空 = 任何人都能让 LLM 在本机跑 shell,fail closed)。
    let kind = parse_channel_kind(&args.kind)?;
    if args.allowlist.is_empty() {
        return Err("allowlist must not be empty: IM 渠道必须显式配置准入用户".into());
    }

    // 2. keychain 取对应 secret(region/staging 与 auth 对齐 —— 复用
    //    secret_get_sync,service namespace 与 OAuth token 一致)。
    //    keyring 是 macOS Security framework 同步 API,spawn_blocking 跑
    //    (同 secret_tauri.rs 头注释的理由:ACL 弹窗可能长时间阻塞)。
    let secret_key = secret_key_for(kind);
    let (region, staging) = (principal.region, principal.staging);
    let secret = tokio::task::spawn_blocking(move || {
        crate::secret_tauri::secret_get_sync(region, staging, secret_key)
    })
    .await
    .map_err(|e| format!("keychain get join: {e}"))??
    .ok_or_else(|| format!("keychain 中未找到 {secret_key}:请先在 Settings 里配置渠道凭据"))?;

    // 任务 2(2026-09-06):start 变更段互斥 —— 从「写共享标志」到
    // 「装入 runtime 条目」全程持锁。此前 stop_inner 与装条目之间有
    // 大段窗口(本函数的 provider/dispatch/spawn 段),两次并发 start
    // 会产生停不掉的孤儿 bot(后一次的 stop_inner 拿走空条目,前一次
    // 随后装入的实例无人可停)。校验/取 secret 等只读或按实例独立的
    // 步骤保持在锁外;start 期间收到的 stop 置 pending_stop,锁尾
    // 消费(见函数尾部)。
    let _start_guard = state.inner.starting.lock().await;

    let mirror_path = mirror_path_for(
        &llm.home,
        principal.mirror_account_scope(),
        kind,
        &args.app_id,
        &secret,
        &args.allowlist,
    );
    let app_for_gateway = app.clone();
    let PreparedChannelStart {
        mut cfg,
        clients,
        sessions,
        dedup,
        abort_flags,
        feishu_probe,
        session_revocation_gate,
        shutdown_rx,
        mut raw_rx,
        liveness_tracker,
        transport,
        bot_fut,
    } = prepare_channel_start_with_seams(
        &state,
        &llm,
        &args,
        kind,
        secret,
        region,
        staging,
        |route_spec, instance| async move {
            crate::native_gateway_chat::resolve_native_im_gateway_client(
                &app_for_gateway,
                route_spec,
                kind,
                principal,
                instance,
            )
            .await
            .map(|resolved| resolved.client)
        },
        || async move {
            tokio::task::spawn_blocking(move || {
                crate::secret_tauri::secret_get_sync(region, staging, SLACK_APP_TOKEN_KEY)
            })
            .await
            .map_err(|e| format!("keychain get join: {e}"))??
            .ok_or_else(|| {
                format!("keychain 中未找到 {SLACK_APP_TOKEN_KEY}:请先在 Settings 里配置渠道凭据")
            })
        },
    )
    .await?;
    let account_epoch = app.state::<AuthState>().account_epoch();
    let session_binding_epoch = Arc::new(AtomicU64::new(0));
    let remote_state = app.try_state::<crate::remote_tauri::RemoteState>();
    cfg.remote_bridge = remote_state.as_ref().map(|r| r.dynamic_bridge());
    let mut remote_grant_rx = remote_state
        .as_ref()
        .filter(|_| kind == ChannelKind::Feishu)
        .map(|r| r.peer_shared().subscribe_grant_resolved());

    // 旧实例已停止，新实例尚未接收入站消息。sessions.json 只做会话映射。
    cfg.inbound_gate = Some(InboundRevocationGate::new(
        shutdown_rx.clone(),
        Some(session_revocation_gate.clone()),
        None,
    ));
    {
        let _io = state.inner.mirror_io.lock().await;
        let initial = initial_mirror_chat(mirror_path.as_deref(), kind.as_str()).await;
        *state.inner.mirror_path.lock() = mirror_path;
        *state.inner.last_chat.lock() = initial.clone();
        *state.inner.mirror_persisted.lock() = initial;
        state
            .inner
            .mirror_enabled
            .store(args.mirror_enabled, Ordering::Relaxed);
    }

    // 7.5 飞书平台自检(2026-08-22 排障):WS 连上但平台不下发事件时,
    //     终端上无法区分「消息发给了旧扫码建的别的 bot」「im:message
    //     权限未开通」「应用未发布」—— 用同一凭据打两个只读 API 把
    //     前两者直接暴露出来。只打 code/msg/app_name,绝不打
    //     secret/token;全部失败仅 stderr,不影响启动结果。
    if let Some((probe_id, probe_secret)) = feishu_probe {
        tokio::spawn(async move {
            probe_feishu_platform(&probe_id, &probe_secret).await;
        });
    }

    // 8. 入站 dispatch task:准入过滤(spec §3.3 按 sender 过滤)+
    //    handle_inbound 接线。sender 不在 allowlist 的消息直接丢弃并
    //    eprintln 一行 —— v1 简化不落 app_log(spec 允许;只记 sender
    //    长度不记内容,不可信字符串不入日志)。bot 退出时 raw_tx 被
    //    drop,本 task 随 recv() 返回 None 自然收尾。
    //
    // State<'_, _> 不能 move 进 'static task:conversations 等所需数据
    // 在 spawn 前提取为 owned 值(ConversationStore 是廉价 Arc 句柄)。
    // 过滤逻辑本体抽成 [`dispatch_inbound`](final review F3②):可单测,
    // 不依赖 Tauri mock / 真实 keychain。
    let allowlist = args.allowlist;
    let conversations = llm.conversations.clone();
    // abort_flags 原件要存进 RuntimeHandle(stop 时按 sessions 定向 abort),task 里用克隆;
    // sessions 同理(还要喂给 flush task 与 RuntimeHandle);transport 同理
    // (dispatch 用原件,RuntimeHandle 存克隆供镜像 sink / 通知推送)。
    let abort_flags_for_dispatch = abort_flags.clone();
    let sessions_for_dispatch = sessions.clone();
    let transport_for_runtime = transport.clone();
    // Task 6:last_chat 的更新点在 dispatch_inbound 准入通过后;Task 9:
    // dispatch 还需要 AppHandle(构造镜像 TauriLlmEventSink)与
    // ChannelState(镜像判定)。State<'_, _> 不能 move 进 'static task,
    // 用 inner 克隆重建 ChannelState(同模块私有字段可直接构造)。
    let app_for_dispatch = app.clone();
    // 卡片决议确认文案的 locale 快照(review Fix 2):与 RuntimeHandle
    // 同源(args.locale),dispatch task 里按 &str 使用。
    let locale_for_cards = args.locale.clone();
    let state_for_dispatch = ChannelState {
        inner: state.inner.clone(),
    };
    // 延迟补回合去重(2026-08-25):同 key 已有一个 deferred task 在等
    // 在途回合结束时,重复点卡片不再 spawn 第二个(grant 重写是幂等的,
    // 但并发补回合会 signal-prev 互踢)。task 退出时自行移除 key。
    let deferred_resume_keys: Arc<Mutex<std::collections::HashSet<String>>> =
        Arc::new(Mutex::new(std::collections::HashSet::new()));
    let deferred_resume_keys_for_dispatch = deferred_resume_keys.clone();
    // 2026-09-06(任务 3a):卡片回调幂等去重(重投/双击只生效一次)。
    let card_dedup: Arc<StdMutex<CardActionDedup>> =
        Arc::new(StdMutex::new(CardActionDedup::default()));
    let card_dedup_for_dispatch = card_dedup.clone();
    // 2026-09-06(任务 4,H3):per-chat 补回合串行锁表 —— 同一 chat 的
    // 补回合一个落定(abort 注册完成)再跑下一个,修复多卡并发批准
    // 互踢。同一份还要装进 RuntimeHandle:interaction host 注入路径
    // (notify → try_inject_interaction)与它互斥。
    let turn_serializer: Arc<ConvSerialize> = Arc::new(ConvSerialize::default());
    let turn_serializer_for_dispatch = turn_serializer.clone();
    // deferred task 的生命周期挂钩:本实例 stop/restart(stop_inner 发
    // shutdown)时等待中的补回合必须放弃(review Fix 1)。
    let shutdown_rx_for_dispatch = shutdown_rx.clone();
    let session_revocation_gate_for_dispatch = session_revocation_gate.clone();
    let account_epoch_for_dispatch = account_epoch.clone();
    let session_binding_epoch_for_dispatch = session_binding_epoch.clone();
    let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
    let remote_card_epochs: RemoteCardEpochMap = Arc::new(StdMutex::new(HashMap::new()));
    let early_resolved_cards: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
    if kind == ChannelKind::Feishu {
        cfg.remote_grant_hook = Some(Arc::new(FeishuRemoteGrantCardHook {
            remote_pending: remote_pending.clone(),
            remote_card_epochs: remote_card_epochs.clone(),
            early_resolved_cards: early_resolved_cards.clone(),
            transport: transport.clone(),
            account_epoch: account_epoch.clone(),
            session_binding_epoch: session_binding_epoch.clone(),
        }));
    }
    let remote_pending_for_dispatch = remote_pending.clone();
    let remote_card_epochs_for_dispatch = remote_card_epochs.clone();
    let early_resolved_for_dispatch = early_resolved_cards.clone();
    // interaction host 注入上下文(2026-08-28):notify 路径(watcher
    // 事件循环 → ChannelState)拿得到 RuntimeHandle 但拿不到 dispatch
    // task 的捕获变量,合成 host 消息所需的句柄在这里克隆进实例句柄。
    let inject_ctx = InteractionInjectCtx {
        conversations: conversations.clone(),
        dedup: dedup.clone(),
        cfg: cfg.clone(),
        clients: clients.clone(),
    };
    // 2026-08-31 review W2-3:dispatch task 纳入 panic 监督 —— 此前裸
    // spawn,panic 后入站全哑(bot 还在跑、raw_tx 未 drop,消息发进
    // 通道无人消费)而 status 仍 running=true、last_error 不变。
    let dispatch_join = tokio::spawn(async move {
        let resume_revocation = ResumeRevocationCtx {
            shutdown_rx: shutdown_rx_for_dispatch.clone(),
            session_revocation_gate: session_revocation_gate_for_dispatch.clone(),
            account_epoch: account_epoch_for_dispatch.clone(),
            session_binding_epoch: session_binding_epoch_for_dispatch.clone(),
            #[cfg(test)]
            after_precheck_hook: None,
        };
        let schedule_resume = |resume: CardGrantResume| {
            schedule_card_grant_resume(
                kind,
                locale_for_cards.clone(),
                resume,
                allowlist.clone(),
                app_for_dispatch.clone(),
                ChannelState {
                    inner: state_for_dispatch.inner.clone(),
                },
                sessions_for_dispatch.clone(),
                conversations.clone(),
                dedup.clone(),
                abort_flags_for_dispatch.clone(),
                cfg.clone(),
                clients.clone(),
                transport.clone(),
                resume_revocation.clone(),
                turn_serializer_for_dispatch.clone(),
                deferred_resume_keys_for_dispatch.clone(),
            )
        };
        loop {
            tokio::select! {
                maybe_inbound = raw_rx.recv() => {
                    let Some(inbound) = maybe_inbound else {
                        break;
                    };
                    match inbound {
                        WsInbound::Message(msg) => {
                            dispatch_inbound(
                                msg,
                                &allowlist,
                                &app_for_dispatch,
                                &state_for_dispatch,
                                sessions_for_dispatch.clone(),
                                conversations.clone(),
                                dedup.clone(),
                                abort_flags_for_dispatch.clone(),
                                cfg.clone(),
                                clients.clone(),
                                transport.clone(),
                            )
                            .await;
                        }
                        WsInbound::Card(action) => {
                            if let Some(resume) = handle_ws_inbound_card(
                                kind,
                                action,
                                &allowlist,
                                &locale_for_cards,
                                &state_for_dispatch,
                                &sessions_for_dispatch,
                                &cfg,
                                &transport,
                                &card_dedup_for_dispatch,
                                &remote_pending_for_dispatch,
                                &remote_card_epochs_for_dispatch,
                                &shutdown_rx_for_dispatch,
                                &account_epoch_for_dispatch,
                                &session_binding_epoch_for_dispatch,
                            )
                            .await
                            {
                                schedule_resume(resume).await;
                            }
                        }
                        WsInbound::Unsupported(u) => {
                            dispatch_unsupported(
                                u,
                                &allowlist,
                                &state_for_dispatch,
                                dedup.clone(),
                                transport.clone(),
                                cfg.locale,
                            )
                            .await;
                        }
                    }
                }
                notice = recv_remote_grant_notice(&mut remote_grant_rx) => {
                    let fallback_chat_id = state_for_dispatch
                        .mirror_chat_key()
                        .and_then(|k| chat_id_of(&k).map(str::to_string));
                    if let Some(resume) = resolve_remote_card_notice_with_epochs(
                        notice,
                        &allowlist,
                        &locale_for_cards,
                        fallback_chat_id,
                        &transport,
                        &remote_pending_for_dispatch,
                        Some(&remote_card_epochs_for_dispatch),
                        Some(&early_resolved_for_dispatch),
                        Some(&account_epoch_for_dispatch),
                    )
                    .await
                    {
                        schedule_resume(resume).await;
                    }
                }
            }
        }
    });
    spawn_sub_task_watchdog(&state.inner, shutdown_rx.clone(), "dispatch", dispatch_join);

    // 9. sessions 周期 flush:SessionMap.put 只更新内存(session_map.rs
    //    「进程重启后映射不能丢」),shutdown 后再补一次最终 flush。
    spawn_session_flush(sessions.clone(), shutdown_rx.clone());

    // 新实例启动成功即清掉上一实例残留的 last_error —— status 的
    // last_error 只描述「当前实例」(final review F6)。
    *state.inner.last_error.lock() = None;
    let mut runtime = state.inner.runtime.lock().await;
    // 10. bot wrapper task:记录连接级错误到 last_error,并以 same_channel
    //     身份比对清理 runtime 条目(bot 意外退出后 status.running 归 false;
    //     已被 stop/restart 替换的旧实例不动新条目)。JoinHandle 存进
    //     RuntimeHandle 供 stop detach。
    let inner_for_wrapper = state.inner.clone();
    let identity_rx = shutdown_rx.clone();
    // bot future 放独立 task 跑,wrapper 只 join:**panic 不能带崩
    // wrapper** —— 否则 last_error 记不到、runtime 条目也不清理,
    // status 永远显示「运行中」(2026-08-22 飞书 WS rustls provider
    // panic 事故里 UI 假显运行中的直接原因)。
    let bot_join = tokio::spawn(bot_fut);
    let join = tokio::spawn(async move {
        let err = match bot_join.await {
            Ok(result) => result.err(),
            Err(join_err) => Some(format!("channel bot task panicked: {join_err}")),
        };
        on_channel_bot_exit(&inner_for_wrapper, &identity_rx, err).await;
    });

    *runtime = Some(RuntimeHandle {
        kind: kind.as_str().to_string(),
        session_revocation_gate,
        shutdown_rx,
        account_epoch,
        session_binding_epoch,
        abort_flags,
        sessions: sessions.clone(),
        // 新实例从空集合开始:磁盘上残留的镜像绑定由首个桌面 turn 经
        // mirror_on_turn_start(Keep 分支)重新登记(见字段注释)。
        mirror_convs: Arc::new(StdMutex::new(std::collections::HashSet::new())),
        transport: transport_for_runtime,
        locale: args.locale.clone(),
        inject: inject_ctx,
        // 新实例从空表开始:旧实例的指纹/延迟登记随句柄一起丢弃
        // (重启后 watcher 会对仍在等待的菜单重发事件,正好重新注入)。
        interaction_inject_fp: Arc::new(StdMutex::new(HashMap::new())),
        interaction_deferred: Arc::new(Mutex::new(std::collections::HashSet::new())),
        // 新实例从空表开始:旧实例的延迟通知随句柄一起丢弃(stop_handle
        // 清表,见 pending_notify 字段注释)。
        pending_notify: Arc::new(StdMutex::new(HashMap::new())),
        turn_serializer,
        liveness: liveness_tracker,
        remote_pending,
        remote_card_epochs,
        early_resolved_cards,
        join,
    });
    drop(runtime);
    // 任务 2(2026-09-06):消费 pending-stop —— start 进行中收到的
    // stop 由这里在 start 落定后立即执行(仍持 start 互斥锁,后续
    // start 排在本次 stop 之后)。stop_inner 不触碰 starting 锁,
    // 无死锁。
    if state.inner.pending_stop.swap(false, Ordering::SeqCst) {
        stop_inner(&state.inner).await;
    }
    Ok(())
}

/// 停止当前 channel 实例:shutdown send(true)+ abort 本渠道在途 turn +
/// join detach(忽略结果)。无实例时幂等返回 Ok。
///
/// 任务 2(2026-09-06):start 在途时不再直接 stop(会与新 start 的
/// 「装条目」交错产生孤儿 bot),登记 pending-stop —— start 落定后
/// 立即停掉新实例(见 channel_start 锁尾 / stop_or_defer)。
#[tauri::command]
pub async fn channel_stop(state: State<'_, ChannelState>) -> Result<(), String> {
    stop_or_defer(&state.inner).await;
    Ok(())
}

/// channel_stop 的实现(任务 2,抽出供离线单测):
/// - start 不在途(互斥锁可得):持锁 stop —— start 进不来,无交错;
/// - start 在途:登记 pending-stop 后挂一个等锁 task 兜底。正常由
///   start 锁尾消费(pending.swap → stop_inner);「start swap 检查后、
///   guard drop 前」的微窗口里登记的 stop 由等锁 task 在拿到锁后自己
///   消费 —— 两侧消费都持 starting 锁,stop 语义既不丢也不双执行。
async fn stop_or_defer(inner: &Arc<Inner>) {
    inner.pending_stop.store(true, Ordering::SeqCst);
    if let Ok(_guard) = inner.starting.try_lock() {
        // 无 start 在途:本调用即消费者(pending 刚被本调用置 true)。
        if inner.pending_stop.swap(false, Ordering::SeqCst) {
            stop_inner(inner).await;
        }
        return;
    }
    let inner = inner.clone();
    tokio::spawn(async move {
        let _guard = inner.starting.lock().await;
        if inner.pending_stop.swap(false, Ordering::SeqCst) {
            stop_inner(&inner).await;
        }
    });
}

// ─── 运行期登录看门狗(2026-09-06 建立为付费看门狗,2026-11-09 收敛为
// 登录看门狗)───────────────────────────────────────────────────────────────
//
// `channel_start` 的登录门只管启动点。运行期间**登出**(snapshot=None)
// 时停渠道(fail closed);订阅 expired / cancelled 但快照仍在 → 渠道继续
// (BYOK 登录即全功能,2026-11-09)。
//
// 看门狗每 60s 复查内存 entitlement 快照(与 require_login 同一判定),
// 登录丢失即停渠道。快照 1h 后台刷新,实际停损延迟 ≤1h+检查间隔。app
// 生命周期单实例(lib.rs setup spawn 一次);渠道未运行时 tick 空转,用户
// 重新登录后前端 watchChannelAuthRecovery / boot 自愈会重拉渠道,看门狗
// 仍然有效。桌面前端另有 watchChannelAuthLoss 做即时 UX(toast),
// 本看门狗是 raw IPC / 前端失效场景的硬兜底。

/// 登录快照复查间隔。60s:远小于快照 1h 刷新周期,不是停损延迟的主导项。
const LOGIN_WATCHDOG_INTERVAL: Duration = Duration::from_secs(60);

/// 泛型 R 让测试可传 `AppHandle<MockRuntime>`(dispatch_inbound 同款先例)。
pub fn spawn_channel_login_watchdog<R: tauri::Runtime>(app: AppHandle<R>) {
    let inner = app.state::<ChannelState>().inner.clone();
    let snapshot = app.state::<AuthState>().snapshot.clone();
    // 必须走 tauri::async_runtime:setup 钩子在主线程同步执行,不在 tokio
    // runtime 上下文里,直接 tokio::spawn 会 panic "there is no reactor
    // running" 并在 C 回调里二次 panic 成 abort(v2.1.16 启动即崩事故)。
    // 对齐 spawn_background_refresh 的写法。
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(LOGIN_WATCHDOG_INTERVAL).await;
            // 停完继续 loop:重新登录后用户重启渠道,看门狗须仍然有效。
            let _ = login_watchdog_tick(&inner, &snapshot).await;
        }
    });
}

/// 单拍判定(抽出供单测):渠道在运行且登录快照丢失(登出)→ 停渠道并
/// 返回 true。其余情形(未运行 / 已登录,含 expired / cancelled)不动,
/// 返回 false。
async fn login_watchdog_tick(
    inner: &Arc<Inner>,
    snapshot: &Arc<tokio::sync::RwLock<Option<EntitlementSnapshot>>>,
) -> bool {
    if inner.runtime.lock().await.is_none() {
        return false;
    }
    let Some(reason) = crate::auth_tauri::login_gate_reason_current(snapshot).await else {
        return false;
    };
    // reason 原文("entitlement: not logged in")是内部契约格式,不写
    // last_error(UI 会原样展示);即时 UX 由前端 watchChannelAuthLoss 的
    // toast 承担,这里只落 app_log 取证。
    let _ = kaya_core::app_log::io::append_line(
        "channel",
        "warn",
        serde_json::json!({ "event": "login_watchdog_stop", "reason": reason }),
    )
    .await;
    stop_or_defer(inner).await;
    true
}

/// 当前实例状态:running / kind / last_error / mirror_target /
/// 接收侧活性与丢弃计数(2026-09-06,任务 8)。
#[tauri::command]
pub async fn channel_status(
    state: State<'_, ChannelState>,
) -> Result<ChannelStatusPayload, String> {
    let rt = state.inner.runtime.lock().await;
    // 活性快照:0 = 尚无(统一映射成 None,前端不显示 1970)。
    let (last_frame_at, last_inbound_at) = rt
        .as_ref()
        .and_then(|h| h.liveness.as_ref())
        .map(|t| t.snapshot())
        .map(|s| {
            (
                (s.last_frame_at > 0).then_some(s.last_frame_at),
                (s.last_inbound_at > 0).then_some(s.last_inbound_at),
            )
        })
        .unwrap_or((None, None));
    Ok(ChannelStatusPayload {
        running: rt.is_some(),
        kind: rt.as_ref().map(|h| h.kind.clone()),
        last_error: state.inner.last_error.lock().clone(),
        mirror_target: state.inner.last_chat.lock().is_some(),
        last_frame_at,
        last_inbound_at,
        dropped_not_allowlisted: state.inner.dropped_not_allowlisted.load(Ordering::Relaxed),
    })
}

/// 任务清单快照同步(2026-08-22):前端 store.tasks 变化时 debounce 推送,
/// 以及每次 llm_chat 顺带写入 —— IM turn 的 task_list 工具读这份共享
/// 快照,与桌面 TaskPanel 看到同一份清单。
#[tauri::command]
pub async fn channel_sync_tasks(
    state: State<'_, ChannelState>,
    args: SyncTasksArgs,
) -> Result<(), String> {
    if let Ok(mut guard) = state.inner.shared_tasks.write() {
        *guard = args.tasks;
    } else {
        // poisoned 不该静默(review Fix 2026-08-23):否则任务清单永久
        // 停更且无任何观测点。
        eprintln!(
            "[channel] channel_sync_tasks: shared_tasks lock poisoned, task snapshot not updated"
        );
    }
    Ok(())
}

/// v2.4.0(2026-09-23,Task 8):前端 todoList 快照推送(态势块「待办
/// N 条」数据源),与 channel_sync_tasks 同构(debounce 在前端,Rust
/// 侧整表替换快照语义;`#[serde(default)]` 兜底空 payload → 空表)。
#[tauri::command]
pub async fn channel_sync_todos(
    state: State<'_, ChannelState>,
    args: SyncTodosArgs,
) -> Result<(), String> {
    if let Ok(mut guard) = state.inner.shared_todos.write() {
        *guard = args.todos;
    } else {
        // poisoned 不该静默(同 channel_sync_tasks 的 review Fix
        // 2026-08-23):否则待办计数永久停更且无任何观测点。
        eprintln!(
            "[channel] channel_sync_todos: shared_todos lock poisoned, todo snapshot not updated"
        );
    }
    Ok(())
}

/// 镜像开关即时切换(Task 6,2026-08-22):前端 Settings 开关在
/// channel 运行中扳动时调用,下一 turn 生效(快照语义与 coding_mode
/// 一致)。关镜像不断绑定 —— enabled=false 后 mirror_on_turn_start
/// 直接返回 None,sessions 条目保留(重开时命中 Keep 分支)。
/// 2026-10-07(降噪 ②):关镜像同时清掉待发延迟通知 —— 镜像是唯一
/// 对话内容出本机路径,开关关则窗口内登记的通知也不外发。
#[tauri::command]
pub async fn channel_set_mirror(
    state: State<'_, ChannelState>,
    args: SetMirrorArgs,
) -> Result<(), String> {
    state
        .inner
        .mirror_enabled
        .store(args.enabled, Ordering::Relaxed);
    if !args.enabled {
        let rt = state.inner.runtime.lock().await;
        if let Some(handle) = rt.as_ref() {
            for (_, p) in handle.pending_notify.lock().drain() {
                p.abort.abort();
            }
        }
    }
    Ok(())
}

/// coding 模式总闸即时同步(2026-08-22 一致性修复):桌面开关扳动时
/// 前端调用,写入 Inner 共享标志,下一 IM turn 生效;未运行时仅更新
/// 标志(下次 channel_start 仍以 args.coding_mode 重置为准)。对称
/// channel_set_mirror。
///
/// 时序语义(review R1 M1):两次 store 之间无 happens-before 保证,
/// 快速连点的最终落地序不保证;以最后一次扳动后的下一次同步 /
/// 下次 start 为准(继承 channel_set_mirror 同款语义)。
#[tauri::command]
pub async fn channel_set_coding_mode(
    state: State<'_, ChannelState>,
    app: AppHandle,
    args: SetCodingModeArgs,
) -> Result<(), String> {
    // 登录门(2026-08-25 建立,2026-11-09 由付费门收敛):开启只需登录
    // (BYOK 全功能);**关闭永远放行**(fail-safe —— 未登录也必须能关掉)。
    // 桌面 toggle 直发,这里是 raw IPC 兜底。
    coding_mode_toggle_gate(&app.state::<AuthState>(), args.enabled).await?;
    state
        .inner
        .coding_mode
        .store(args.enabled, Ordering::Relaxed);
    Ok(())
}

/// tab 展示名快照推送(2026-09-06,任务 6):前端在 pane 标题变化时
/// 把全量投影推过来(2026-10-01 起为组合标签:实例 ID + 项目/cwd
/// 尾段);Rust 侧整表替换(快照语义同 shared_tasks)。
/// 无付费门 / 无运行态要求:这只是本机 UI 文案数据,渠道未运行时
/// 收下亦无妨(下次 notify / 授权卡片即用)。
#[tauri::command]
pub async fn channel_set_tab_titles(
    state: State<'_, ChannelState>,
    args: SetTabTitlesArgs,
) -> Result<(), String> {
    *state.inner.tab_titles.write() = args.titles.into_iter().collect();
    Ok(())
}

// ─── 飞书扫码即连命令(Task 11,2026-08-22)─────────────────────────────────
//
// 「扫码即连」协议(kaya-core feishu_provision):start 拿 QR 链接后由
// 本模块的后台 task 按 interval 轮询,直到 done / failed / expires 上限。
// 成功时 App Secret 由 Rust 侧直接写 Keychain("channel_feishu_app_secret",
// 复用 secret_tauri::secret_set_sync 同款 region/staging 路径),secret
// 绝不出现在命令返回值 / 日志 / 状态快照。

/// 发起飞书应用注册:先占代际号再调 Device Flow begin(fix round-1
/// F-minor:并发双击时后一次 start 在网络请求发出前就使前一次失效,
/// 胜负不取决于 begin 完成序)→ 返回二维码 URL 并启动后台轮询 task。
#[tauri::command]
pub async fn channel_provision_feishu_start(
    state: State<'_, ChannelState>,
    app: AppHandle,
) -> Result<ProvisionStartPayload, String> {
    // 先占代际:此后任何仍在途的旧会话(poll task / begin 请求)醒来即退场。
    let generation = state
        .inner
        .provision_generation
        .fetch_add(1, Ordering::SeqCst)
        + 1;

    // begin 是网络调用;失败时把状态置为 error(旧会话此时已被取代,
    // 不能留下永远 pending 的陈旧快照),错误文案回传前端展示。
    let start = match start_device_authorization().await {
        Ok(s) => s,
        Err(e) => {
            set_provision_error(&state.inner, generation, &e);
            return Err(e);
        }
    };
    // I-1(fix round-2):写 pending 快照前查代际 —— 这是全模块唯一的
    // 无检查状态写入点。并发双击时若**旧**会话的 begin 慢返回,无脑写
    // 会把新会话已到达的 done 快照覆盖回 pending;旧 poll task 随后因
    // 代际失配退出,状态永久卡死。与下方 set_provision_error 同款模式:
    // 失配即直接退出,本次 begin 结果作废(新会话已接管一切)。
    if state.inner.provision_generation.load(Ordering::SeqCst) != generation {
        return Err("已有更新的扫码接入会话,本次请求已作废".into());
    }
    *state.inner.provision_status.lock() = ProvisionStatusPayload {
        state: "pending".into(),
        ..Default::default()
    };

    // keychain 写入所需的 region/staging 在 spawn 前提取为 owned 值
    // (State<'_, _> 不能 move 进 'static task,AppHandle 可以)。
    let (region, staging) = {
        let auth = app.state::<AuthState>();
        (auth.region(), auth.staging.load(Ordering::Relaxed))
    };
    let inner = state.inner.clone();
    let verification_url = start.verification_url.clone();
    tokio::spawn(run_feishu_provision_poll(
        inner, generation, region, staging, start,
    ));

    Ok(ProvisionStartPayload { verification_url })
}

/// 当前 provision 状态(前端 2s 轮询)。
#[tauri::command]
pub async fn channel_provision_feishu_status(
    state: State<'_, ChannelState>,
) -> Result<ProvisionStatusPayload, String> {
    Ok(state.inner.provision_status.lock().clone())
}

/// 后台轮询 task:按 start.interval_secs 间隔单次 poll,直到终态或
/// expires 上限。每次醒来先比对代际号 —— 用户重新点了「扫码接入」时,
/// 本任务静默退出,不覆盖新会话的状态。
async fn run_feishu_provision_poll(
    inner: Arc<Inner>,
    generation: u64,
    region: crate::auth_region::Region,
    staging: bool,
    start: DeviceAuthStart,
) {
    // M-4①(fix round-2):循环壳抽成 poll 闭包可注入的
    // [`run_feishu_provision_poll_with`],生产闭包走真实端点(transport
    // 错误以 Err 暴露,供过期文案区分);测试注入脚本化结果确定性覆盖。
    run_feishu_provision_poll_with(
        inner,
        generation,
        region,
        staging,
        start.expires_secs,
        start.interval_secs,
        || try_poll_device_authorization(&start),
    )
    .await;
}

/// 轮询循环壳的通用实现(M-4①):poll 闭包返回 `Err` 表示 transport 层
/// 异常(连接失败等,协议层终态是 `ProvisionPolling::Failed`)—— 不终止、
/// 记录「期间发生过网络异常」继续重试;deadline 到期时据此区分文案:
/// 纯超时说二维码已过期(M-2),带网络异常则引导重试。时间用
/// `tokio::time::Instant`,配合 `tokio::test(start_paused)` 可确定性测试。
async fn run_feishu_provision_poll_with<W, Fut>(
    inner: Arc<Inner>,
    generation: u64,
    region: crate::auth_region::Region,
    staging: bool,
    expires_secs: u64,
    interval_secs: u64,
    poll: W,
) where
    W: Fn() -> Fut,
    Fut: Future<Output = Result<ProvisionPolling, String>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(expires_secs.max(1));
    let mut saw_transport_error = false;
    loop {
        if tokio::time::Instant::now() >= deadline {
            let message = if saw_transport_error {
                "网络异常导致扫码配置未完成,请重试"
            } else {
                "二维码已过期,请重新发起扫码接入"
            };
            set_provision_error(&inner, generation, message);
            return;
        }
        tokio::time::sleep(Duration::from_secs(interval_secs.max(1))).await;
        if inner.provision_generation.load(Ordering::SeqCst) != generation {
            return; // 已被新的扫码会话取代
        }

        match poll().await {
            Ok(ProvisionPolling::Pending) => continue,
            Ok(ProvisionPolling::Failed(e)) => {
                set_provision_error(&inner, generation, &e);
                return;
            }
            Ok(ProvisionPolling::Done(result)) => {
                finish_provision(inner, generation, region, staging, result).await;
                return;
            }
            Err(_e) => {
                // transport 错误不算终态(M-2):降级为继续轮询,但记住
                // 发生过 —— deadline 到期时给出「网络异常」而非「已过期」。
                saw_transport_error = true;
            }
        }
    }
}

/// done 收尾入口(生产):secret 写入走 spawn_blocking 包
/// `secret_set_sync`(macOS Security framework 同步 API 不能占 runtime
/// worker,理由同 secret_tauri.rs),其余逻辑在 [`finish_provision_with`]。
///
/// **覆盖语义(后到者优先,M-1)**:done 写入 Keychain 会直接覆盖用户在
/// pending 期间手动保存的 secret —— 扫码确认是本会话内最后的显式动作,
/// 视为用户最新意图;手动路径没有对应的代际/时间戳保护。spec design.md
/// §5 已声明该取舍。
async fn finish_provision(
    inner: Arc<Inner>,
    generation: u64,
    region: crate::auth_region::Region,
    staging: bool,
    result: ProvisionResult,
) {
    let app_secret = result.app_secret.clone();
    finish_provision_with(inner, generation, result, || {
        let secret_key = secret_key_for(ChannelKind::Feishu).to_string();
        async move {
            tokio::task::spawn_blocking(move || {
                crate::secret_tauri::secret_set_sync(region, staging, &secret_key, &app_secret)
            })
            .await
            .map_err(|e| format!("keychain set join: {e}"))
            .and_then(|r| r)
        }
    })
    .await;
}

/// done 收尾纯逻辑(fix round-1 F1):**写 Keychain 之前先查代际** ——
/// 会话已被新扫码会话取代时直接退出、secret 绝不落盘(否则旧会话的
/// secret 会静默覆盖用户新配的手动凭据);写入完成后再查一次代际,
/// 被取代时不覆盖新会话的状态快照。`secret_writer` 可注入替身供单测。
///
/// **任何路径都不把 secret 放进快照/日志** —— keychain 失败的报错文案
/// 只含 key 名与错误类别。
async fn finish_provision_with<W, Fut>(
    inner: Arc<Inner>,
    generation: u64,
    result: ProvisionResult,
    secret_writer: W,
) where
    W: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    // F1 关键检查:被取代即退出,**不发起 Keychain 写入**。
    if inner.provision_generation.load(Ordering::SeqCst) != generation {
        return;
    }
    let write = secret_writer().await;
    // 写入期间可能被取代:secret 已入库但状态不覆盖(保留既有检查)。
    if inner.provision_generation.load(Ordering::SeqCst) != generation {
        return;
    }
    match write {
        Ok(()) => {
            *inner.provision_status.lock() = ProvisionStatusPayload {
                state: "done".into(),
                app_id: Some(result.app_id),
                open_id: result.creator_open_id,
                error: None,
            };
        }
        Err(e) => {
            eprintln!("[channel] provision keychain write failed: {e}");
            set_provision_error(
                &inner,
                generation,
                "凭据已创建但写入系统钥匙串失败,请改用手动配置",
            );
        }
    }
}

fn set_provision_error(inner: &Inner, generation: u64, message: &str) {
    if inner.provision_generation.load(Ordering::SeqCst) != generation {
        return;
    }
    *inner.provision_status.lock() = ProvisionStatusPayload {
        state: "error".into(),
        app_id: None,
        open_id: None,
        error: Some(message.to_string()),
    };
}

/// 入站 dispatch / 企微适配 task 的 panic 监督(2026-08-31 review
/// W2-3):这些 task 此前裸 spawn 无人 await —— panic 变 JoinError
/// 无人感知,bot 仍 running=true、last_error 不变(「假显运行中」
/// 的又一处;同类事故见 bot wrapper 注释,2026-08-22 飞书 WS rustls
/// panic)。watchdog 只负责 join,判定与善后收在
/// [`on_sub_task_exit`](可离线单测)。
fn spawn_sub_task_watchdog(
    inner: &Arc<Inner>,
    identity_rx: watch::Receiver<bool>,
    name: &'static str,
    join: tokio::task::JoinHandle<()>,
) {
    let inner = inner.clone();
    tokio::spawn(async move {
        let outcome = join.await;
        on_sub_task_exit(&inner, &identity_rx, name, outcome).await;
    });
}

async fn on_channel_bot_exit(
    inner: &Inner,
    identity_rx: &watch::Receiver<bool>,
    error: Option<String>,
) {
    let mut runtime = inner.runtime.lock().await;
    if runtime
        .as_ref()
        .is_some_and(|handle| handle.shutdown_rx.same_channel(identity_rx))
    {
        retire_and_take_runtime(&mut runtime);
        *inner.last_error.lock() = error;
    }
}

/// 摘除前先在同一 runtime 临界区撤销该实例，旧 factory 即使仍被回合持有也失效。
fn retire_and_take_runtime(runtime: &mut Option<RuntimeHandle>) -> Option<RuntimeHandle> {
    let handle = runtime.as_ref()?;
    handle.session_revocation_gate.lock().send_replace(true);
    runtime.take()
}

/// 子 task 退出善后(2026-08-31 review W2-3):
/// - 正常退出(bot 终结 → 通道关闭 → 循环自然收尾):不动状态,
///   终态由 bot wrapper 负责;
/// - panic(JoinError):写共享 last_error 槽 + app_log,并
///   落定状态(渠道已不可用,running 必须归 false);
/// - 已是旧实例(stop/restart 已换人):不写状态、不停新实例
///   (与 bot wrapper 的 same_channel 身份比对同款)。
///
/// 2026-08-31 review R1 W2(check-then-act 竞态修复):「身份检查 +
/// take + 写 last_error」在**同一把 runtime 锁内原子完成**(参照 bot
/// wrapper 的 same_channel 身份比对块先例)。锁内先撤销发送，再摘除
/// handle；日志和 abort 在锁外完成。此前先锁内检查 still_current、放锁后
/// 再由 stop_inner 重新取锁 take —— 两锁之间 channel_start 装入的新
/// 实例会被误停。
///
/// Watchdog 可在 runtime 装入前创建，此时 bot 尚未启动，dispatch 等待入站。
async fn on_sub_task_exit(
    inner: &Arc<Inner>,
    identity_rx: &watch::Receiver<bool>,
    name: &str,
    outcome: Result<(), tokio::task::JoinError>,
) {
    let Err(e) = outcome else {
        return; // 正常退出:终态由 bot wrapper 负责
    };
    let msg = format!("channel {name} task panicked: {e}");
    eprintln!("[channel] {msg}");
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
        // 锁内 take:此后 stop_inner / restart 看到的是空条目,新实例
        // 装入也不会被本函数误停(handle 已在我们手上)。
        retire_and_take_runtime(&mut rt)
    };
    // app_log 不落 panic payload(可能含路径/内部状态,与同批
    // im_turn_panic_fallback 同口径);完整错误只在 last_error 供 UI。
    let _ = kaya_core::app_log::io::append_line(
        "channel",
        "warn",
        serde_json::json!({ "event": "sub_task_panic", "task": name, "is_panic": e.is_panic() }),
    )
    .await;
    // 落定:shutdown bot、abort 本渠道在途 turn、join detach(running
    // 已在锁内归 false;wrapper 看到 rt 已空不会覆盖这里的 last_error)。
    if let Some(handle) = handle {
        stop_handle(handle).await;
    }
}

/// stop 共享实现(command 与 start 的隐式停旧共用):锁内 take runtime
/// 条目后交给 [`stop_handle`] 落定。「join 忽略」按 brief:v1 不等
/// 退出完成(shutdown 后 run_*_bot 发 Close 帧即返回,延迟毫秒级;
/// wrapper task 自己负责善后)。
///
/// abort 定向(2026-08-22 镜像对齐):abort_flags 已与桌面 LLMState
/// 共享同一张表,遍历全表会误杀桌面 turn —— 只 abort 本渠道
/// sessions 映射里出现过的 conv_id。2026-08-23 review Fix:镜像绑定
/// 会把桌面 conv_id 写进 sessions(mirror_on_turn_start),这些条目
/// 登记在 handle.mirror_convs,遍历时跳过 —— 否则用户关渠道开关 /
/// 改配置触发隐式停旧时,桌面正在生成的回复会被 abort 掉。
async fn stop_inner(inner: &Inner) -> bool {
    let handle = {
        let mut runtime = inner.runtime.lock().await;
        retire_and_take_runtime(&mut runtime)
    };
    let Some(handle) = handle else {
        return false;
    };
    stop_handle(handle).await;
    true
}

/// 已撤销句柄的清理：abort 本渠道在途 turn，摘除延迟通知并 detach join。
async fn stop_handle(handle: RuntimeHandle) {
    let conv_ids: Vec<String> = {
        let sessions = handle.sessions.lock().await;
        sessions.conv_ids()
    };
    // parking_lot guard 非 Send,不能持过后面的 .await —— 集合很小,
    // 克隆快照后立刻放锁。
    let mirror_convs: std::collections::HashSet<String> = handle.mirror_convs.lock().clone();
    let flags = handle.abort_flags.lock().await;
    for conv in conv_ids {
        // 桌面镜像绑定的 conv:abort 会误杀桌面在途 turn,跳过。
        if mirror_convs.contains(&conv) {
            continue;
        }
        if let Some(flag) = flags.get(&conv) {
            let _ = flag.send_replace(true);
        }
    }
    // 降噪 ②(2026-10-07):延迟通知随实例落定一并清掉(abort 延迟
    // task)—— 实例已停,待发通知不外发。
    for (_, p) in handle.pending_notify.lock().drain() {
        p.abort.abort();
    }
    drop(handle.join); // detach:wrapper task 记 last_error / 清理条目
}

/// sessions 映射周期落盘(30s)+ shutdown 后最终 flush。独立成函数
/// 纯粹为了让 channel_start 少一层嵌套;flush 失败静默(下次周期重试,
/// 最坏情况是重启后会话映射丢失、IM 新开一个会话,可接受降级)。
/// 2026-08-31 review W2-4:「静默」仅指不重试/不上抛 —— 失败仍落
/// app_log(节流,防每 30s 一行刷爆),Windows GUI 构建 stderr 无人接收。
fn spawn_session_flush(sessions: Arc<Mutex<SessionMap>>, mut shutdown: watch::Receiver<bool>) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {
                    if let Err(e) = sessions.lock().await.flush().await {
                        eprintln!("[channel] sessions flush failed: {e}");
                        kaya_core::channels::log_channel_warn(
                            "sessions_flush_failed",
                            "sessions_flush_failed",
                            serde_json::json!({ "error": e }),
                        )
                        .await;
                    }
                }
                _ = shutdown.changed() => break,
            }
        }
        if let Err(e) = sessions.lock().await.flush().await {
            eprintln!("[channel] sessions final flush failed: {e}");
            kaya_core::channels::log_channel_warn(
                "sessions_flush_failed",
                "sessions_flush_failed",
                serde_json::json!({ "error": e, "final": true }),
            )
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::channels::mirror_target::save_mirror_chat;

    /// Tripwire(仿 llm_commands::chat_args_rejects_camel_case_payload):
    /// snake_case 正例必须成功,camelCase 反例必须失败。前端
    /// tauri.ts 包装恒发 snake_case;若有人给 struct 加
    /// `rename_all = "camelCase"` 这条测试会立刻红 —— 防止重演
    /// 「启动失败: undefined」事故。
    #[test]
    fn channel_args_deserializes_js_payload() {
        let json = r#"{
            "kind": "feishu",
            "app_id": "cli_a1",
            "allowlist": ["ou_x"],
            "model": "deepseek-v4-flash",
            "reasoning_model": null,
            "thinking_enabled": false,
            "api_key": "",
            "base_url": "https://api.deepseek.com",
            "locale": "zh-CN"
        }"#;
        let parsed: ChannelStartArgs =
            serde_json::from_str(json).expect("snake_case payload must deserialize");
        assert_eq!(parsed.kind, "feishu");
        assert_eq!(parsed.app_id, "cli_a1");
        assert_eq!(parsed.allowlist, vec!["ou_x"]);
        assert!(parsed.reasoning_model.is_none());
        assert!(!parsed.thinking_enabled);
        assert!(parsed.api_key.is_empty());
        assert_eq!(parsed.locale, "zh-CN");

        let camel = r#"{
            "kind": "wecom",
            "appId": "bot_1",
            "allowList": ["u1"],
            "model": "m",
            "reasoningModel": null,
            "thinkingEnabled": true,
            "apiKey": "k",
            "baseUrl": "https://x",
            "locale": "en"
        }"#;
        let res: Result<ChannelStartArgs, _> = serde_json::from_str(camel);
        assert!(
            res.is_err(),
            "camelCase payload must NOT deserialize; 若这条开始通过,wire \
             format 已漂回 camelCase,前端 invoke 会拿到 undefined 字段"
        );
    }

    /// 老 client / 简化 payload:可选字段缺省兜底(reasoning_model=None、
    /// allowlist=空 —— 后者会被 channel_start 的非空校验拒绝,fail closed)。
    #[test]
    fn channel_args_optional_fields_default_safely() {
        let json = r#"{
            "kind": "wecom",
            "app_id": "bot_1",
            "model": "m",
            "thinking_enabled": true,
            "api_key": "k",
            "base_url": "https://x",
            "locale": "en"
        }"#;
        let parsed: ChannelStartArgs = serde_json::from_str(json).expect("minimal payload");
        assert!(parsed.reasoning_model.is_none());
        assert!(parsed.allowlist.is_empty());
    }

    /// B1(2026-08-26)wire tripwire:channel_status 出参的 key 集合锁死
    /// snake_case —— 前端 `ChannelStatus`(channelClient.ts)逐字段对齐,
    /// 新增/改名字段必须两侧同 PR(本测试 + tauri-wrappers.test.ts 的
    /// channelStatus 用例)。
    #[test]
    fn channel_status_payload_serializes_snake_case_keys() {
        let payload = ChannelStatusPayload {
            running: true,
            kind: Some("feishu".into()),
            last_error: None,
            mirror_target: true,
            last_inbound_at: None,
            last_frame_at: None,
            dropped_not_allowlisted: 0,
        };
        let v = serde_json::to_value(&payload).unwrap();
        let obj = v.as_object().unwrap();
        let keys: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "running",
                "kind",
                "last_error",
                "mirror_target",
                "last_inbound_at",
                "last_frame_at",
                "dropped_not_allowlisted",
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(v["mirror_target"], serde_json::json!(true));
        assert_eq!(v["running"], serde_json::json!(true));
        assert_eq!(v["kind"], serde_json::json!("feishu"));
        assert!(v["last_error"].is_null());
    }

    /// Task 3 wire tripwire(2026-08-22):channel_sync_tasks 的 tasks 数组
    /// 走 snake_case TaskItem;老字段缺省按 TaskItem 的 #[serde(default)]
    /// 既有行为兜底。2026-09-21 跨 Agent ToDoList(v50):folder 投影
    /// 恢复(未分组为 None,`"folder": null` 正常反序列化)。
    #[test]
    fn channel_sync_tasks_args_deserializes_snake_case() {
        let json = r#"{ "tasks": [{ "title": "写计划", "completed": false, "in_progress": true, "folder": null }] }"#;
        let args: SyncTasksArgs = serde_json::from_str(json).unwrap();
        assert_eq!(args.tasks.len(), 1);
        assert!(args.tasks[0].in_progress);
        assert!(args.tasks[0].folder.is_none());
        // folder 投影恢复(v50):带名字的条目正常反序列化。
        let grouped = r#"{ "tasks": [{ "title": "写报告", "folder": "工作" }] }"#;
        let args: SyncTasksArgs = serde_json::from_str(grouped).unwrap();
        assert_eq!(args.tasks[0].folder.as_deref(), Some("工作"));
        // 老字段缺省兜底(TaskItem 的 #[serde(default)] 既有行为)
        let legacy = r#"{ "tasks": [{ "title": "x" }] }"#;
        let args: SyncTasksArgs = serde_json::from_str(legacy).unwrap();
        assert!(!args.tasks[0].completed && !args.tasks[0].in_progress);
        assert!(args.tasks[0].folder.is_none());
    }

    /// 2026-08-22 镜像对齐 wire tripwire:coding_mode / mirror_enabled
    /// 进 ChannelStartArgs;老 client 不带新字段时 serde(default) 兜底
    /// false(fail closed —— 镜像是全项目唯一「对话内容出本机」路径,
    /// 必须显式 opt-in)。
    #[test]
    fn channel_start_args_accepts_coding_mode_and_mirror_fields() {
        let json = r#"{
            "kind": "feishu", "app_id": "cli_x", "allowlist": ["ou_a"],
            "model": "m", "thinking_enabled": false, "api_key": "",
            "base_url": "", "locale": "zh-CN",
            "coding_mode": true, "mirror_enabled": true
        }"#;
        let args: ChannelStartArgs =
            serde_json::from_str(json).expect("snake_case 全字段必须可反序列化");
        assert!(args.coding_mode);
        assert!(args.mirror_enabled);
        // 老 client 不带新字段 → 默认 false(fail closed)。
        let legacy = r#"{
            "kind": "feishu", "app_id": "cli_x", "allowlist": ["ou_a"],
            "model": "m", "thinking_enabled": false, "api_key": "",
            "base_url": "", "locale": "zh-CN"
        }"#;
        let args: ChannelStartArgs = serde_json::from_str(legacy).unwrap();
        assert!(!args.coding_mode && !args.mirror_enabled);
    }

    /// Phase 3 Task 5:provider_id 进 ChannelStartArgs(snake_case);
    /// 老 client 不带 → None(旧路径:api_key / base_url 照用)。
    #[test]
    fn channel_start_args_accepts_provider_id() {
        let json = r#"{
            "kind": "feishu", "app_id": "cli_x", "allowlist": ["ou_a"],
            "model": "kimi-for-coding", "thinking_enabled": false,
            "locale": "zh-CN", "provider_id": "p_00000001"
        }"#;
        let args: ChannelStartArgs =
            serde_json::from_str(json).expect("provider_id payload 必须可反序列化");
        assert_eq!(args.provider_id.as_deref(), Some("p_00000001"));
        // api_key / base_url 前端在库 provider 路由时省略 —— serde default
        // 兜底空串(必填字段仍是 String,不改成 Option)。
        assert!(args.api_key.is_empty());
        assert!(args.base_url.is_empty());

        let legacy = r#"{
            "kind": "feishu", "app_id": "cli_x", "allowlist": ["ou_a"],
            "model": "m", "thinking_enabled": false, "api_key": "k",
            "base_url": "https://a", "locale": "zh-CN"
        }"#;
        let args: ChannelStartArgs = serde_json::from_str(legacy).unwrap();
        assert!(args.provider_id.is_none(), "缺省必须 None(旧路径)");

        // camelCase tripwire:providerId 不得被识别。
        let camel = r#"{
            "kind": "feishu", "app_id": "cli_x", "allowlist": ["ou_a"],
            "model": "m", "thinking_enabled": false, "api_key": "k",
            "base_url": "https://a", "locale": "zh-CN", "providerId": "p_1"
        }"#;
        let args: ChannelStartArgs = serde_json::from_str(camel).unwrap();
        assert!(args.provider_id.is_none());
    }

    /// M3(review R1):channel_start 总闸接线的关键不变量 —— TurnConfig
    /// 必须拿与 Inner 同源的 Arc(clone),绝不能新建(`Arc::new(...)`);
    /// 否则运行中扳动(channel_set_coding_mode)对 IM 静默失效而测试全绿。
    /// reset_and_share_coding_mode 返回的 Arc 必须与 Inner.coding_mode 指向
    /// 同一块内存(ptr_eq),且经返回值 store 后 Inner 立即可见。
    #[test]
    fn reset_and_share_coding_mode_shares_inner_arc() {
        let state = ChannelState::new();
        let arc1 = reset_and_share_coding_mode(&state.inner.coding_mode, false);
        assert!(
            Arc::ptr_eq(&arc1, &state.inner.coding_mode),
            "TurnConfig 拿到的必须是 Inner 同源 Arc —— 若这里失败,说明接线被改成了新建 Arc,运行中扳动总闸将静默失效"
        );
        arc1.store(true, Ordering::Relaxed);
        assert!(
            state.inner.coding_mode.load(Ordering::Relaxed),
            "经返回的 Arc 写入必须对 Inner 可见(同一块内存)"
        );
    }

    /// unknown kind 拒绝(brief Step 1 断言②):大小写敏感、不猜意图。
    /// (slack 的接受由 parse_channel_kind_accepts_slack 单独锁定,
    /// 这里只留未知值拒绝。)
    #[test]
    fn channel_start_rejects_unknown_kind() {
        assert!(matches!(
            parse_channel_kind("feishu"),
            Ok(ChannelKind::Feishu)
        ));
        assert!(matches!(
            parse_channel_kind("wecom"),
            Ok(ChannelKind::Wecom)
        ));
        assert!(parse_channel_kind("").is_err());
        assert!(parse_channel_kind("Feishu").is_err());
        assert!(parse_channel_kind("feishu ").is_err());
    }

    /// secret key 映射与 keychain 白名单(secret_tauri.rs)逐字一致 ——
    /// 改任一侧这条就红,防两侧漂移。
    #[test]
    fn secret_key_mapping_matches_keychain_whitelist() {
        assert_eq!(
            secret_key_for(ChannelKind::Feishu),
            "channel_feishu_app_secret"
        );
        assert_eq!(secret_key_for(ChannelKind::Wecom), "channel_wecom_secret");
        // 白名单放行(白名单本体在 secret_tauri::tests 里断言,这里锁
        // 「映射产物一定在白名单内」这半边契约)。
        assert!(
            crate::secret_tauri::validate_secret_key(secret_key_for(ChannelKind::Feishu)).is_ok()
        );
        assert!(
            crate::secret_tauri::validate_secret_key(secret_key_for(ChannelKind::Wecom)).is_ok()
        );
    }

    #[test]
    fn parse_channel_kind_accepts_slack() {
        assert!(matches!(
            parse_channel_kind("slack"),
            Ok(ChannelKind::Slack)
        ));
    }

    #[test]
    fn slack_secret_keys_are_whitelisted() {
        assert_eq!(
            secret_key_for(ChannelKind::Slack),
            "channel_slack_bot_token"
        );
        assert_eq!(SLACK_APP_TOKEN_KEY, "channel_slack_app_token");
        for key in ["channel_slack_bot_token", SLACK_APP_TOKEN_KEY] {
            assert!(
                crate::secret_tauri::ALLOWED_SECRET_KEYS.contains(&key),
                "{key} 必须在 keychain 白名单里"
            );
        }
    }

    /// locale 解析:英文一律 En(含 "en-US" 等变体,review Fix
    /// 2026-08-23 与通知/卡片文案的判定统一走 locale_is_en);
    /// "zh-CN" 与未知值/空串兜底 ZhCn。
    #[test]
    fn parse_locale_wire_values() {
        assert_eq!(parse_locale("en"), Locale::En);
        assert_eq!(parse_locale("en-US"), Locale::En);
        assert_eq!(parse_locale("zh-CN"), Locale::ZhCn);
        assert_eq!(parse_locale(""), Locale::ZhCn);
        assert_eq!(parse_locale("fr-FR"), Locale::ZhCn);
    }

    /// locale_is_en 判定矩阵(review Fix 2026-08-23):parse_locale 与
    /// notify_text / mirror_notice_text / card_confirm_text /
    /// card_resume_text 共用同一 helper,这里锁死共享语义。
    #[test]
    fn locale_is_en_matches_prefix_semantics() {
        assert!(locale_is_en("en"));
        assert!(locale_is_en("en-US"));
        assert!(!locale_is_en("zh-CN"));
        assert!(!locale_is_en(""));
        assert!(!locale_is_en("fr-FR"));
    }

    /// 准入判定:逐字匹配、大小写敏感、空 sender 不放行。
    #[test]
    fn sender_allowed_exact_match_only() {
        let list = vec!["ou_Alice".to_string(), "u_bob".to_string()];
        assert!(sender_allowed(&list, "ou_Alice"));
        assert!(sender_allowed(&list, "u_bob"));
        assert!(!sender_allowed(&list, "ou_alice"), "大小写敏感");
        assert!(!sender_allowed(&list, ""));
        assert!(!sender_allowed(&[], "ou_Alice"));
    }

    /// Tripwire:sessions 路径必须落在 ~/.kaya/channels/ 下(2026-08-22
    /// 路径 bug 回归:漏掉 `.kaya` 会写到 ~/channels/,逃出隐私边界)。
    #[test]
    fn sessions_path_stays_under_kaya_dir() {
        assert_eq!(
            sessions_path_for("/Users/alice"),
            std::path::PathBuf::from("/Users/alice/.kaya/channels/sessions.json")
        );
        assert_eq!(
            sessions_path_for("/Users/alice/"),
            std::path::PathBuf::from("/Users/alice/.kaya/channels/sessions.json"),
            "尾部斜杠不得产生双斜杠"
        );
    }

    #[tokio::test]
    async fn untrusted_session_never_supplies_mirror_recipient() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let mut sessions = SessionMap::load(sessions_path_for(home)).await;
        sessions.put("feishu:oc_only", "conv_1".into());
        sessions.flush().await.unwrap();
        save_mirror_chat(
            &dir.path().join(".kaya/channels/mirror.json"),
            "feishu:oc_only",
        )
        .await
        .unwrap();
        let path = |account, app, secret, user: &str| {
            mirror_path_for(
                home,
                [account; 32],
                ChannelKind::Feishu,
                app,
                secret,
                &[user.to_owned()],
            )
            .unwrap()
        };
        let original = path(1, "bot", "synthetic", "user");
        assert!(initial_mirror_chat(Some(&original), "feishu")
            .await
            .is_none());
        assert!(!original.exists());
        save_mirror_chat(&original, "feishu:approved")
            .await
            .unwrap();
        assert_eq!(
            initial_mirror_chat(Some(&original), "feishu")
                .await
                .as_deref(),
            Some("feishu:approved")
        );
        assert!(initial_mirror_chat(Some(&original), "wecom")
            .await
            .is_none());
        for other in [
            path(2, "bot", "synthetic", "user"),
            path(1, "other", "synthetic", "user"),
            path(1, "bot", "changed", "user"),
            path(1, "bot", "synthetic", "other"),
        ] {
            assert!(initial_mirror_chat(Some(&other), "feishu").await.is_none());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            assert!(original.starts_with(dir.path().join(".kaya-host")));
            std::fs::remove_file(&original).unwrap();
            std::os::unix::fs::symlink(dir.path().join(".kaya/channels/mirror.json"), original)
                .unwrap();
            assert!(mirror_path_for(
                home,
                [1; 32],
                ChannelKind::Feishu,
                "bot",
                "synthetic",
                &["user".into()]
            )
            .is_none());
        }
    }

    // ── Task 11(飞书扫码即连)wire tripwire 测试 ────────────────────────

    /// provision 出参 snake_case tripwire(仿
    /// channel_args_deserializes_js_payload):序列化 key 必须逐字是
    /// `verification_url` / `state` / `app_id` / `open_id` / `error`。
    /// 若有人给 struct 加 `rename_all = "camelCase"`,前端 invoke 返回值
    /// 会变成 verificationUrl / appId —— 这条立刻红。
    #[test]
    fn provision_payloads_serialize_snake_case_keys() {
        let start = serde_json::to_value(ProvisionStartPayload {
            verification_url: "https://open.feishu.cn/page/cli?user_code=X".into(),
        })
        .unwrap();
        assert_eq!(
            start,
            serde_json::json!({"verification_url": "https://open.feishu.cn/page/cli?user_code=X"}),
            "camelCase 反例:出现 verificationUrl 即 wire format 漂移"
        );

        let status = serde_json::to_value(ProvisionStatusPayload {
            state: "done".into(),
            app_id: Some("cli_a1".into()),
            open_id: Some("ou_x".into()),
            error: None,
        })
        .unwrap();
        assert_eq!(
            status,
            serde_json::json!({"state": "done", "app_id": "cli_a1", "open_id": "ou_x"})
        );
    }

    /// 状态快照契约:idle 缺省;secret 永不出现在任何状态载荷里。
    #[test]
    fn provision_status_never_carries_secret() {
        let idle = ProvisionStatusPayload::default();
        assert_eq!(idle.state, "idle");
        assert!(idle.app_id.is_none() && idle.open_id.is_none() && idle.error.is_none());

        // done 快照只含 app_id/open_id;即便有人误把 secret 塞进错误字段,
        // 序列化结果也不该含它 —— 这里锁「字段集合恰好四个」。
        let done = ProvisionStatusPayload {
            state: "done".into(),
            app_id: Some("cli_a".into()),
            open_id: Some("ou_x".into()),
            error: None,
        };
        let json = serde_json::to_string(&done).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::json!({"state":"done","app_id":"cli_a","open_id":"ou_x"})
        );
    }

    // ── Task 11 fix round-1 F1(finish_provision 代际检查)回归 ──────────
    //
    // 场景:扫码会话 A 的 poll 返回 done 的同时/之后,用户发起了会话 B
    //(generation 已前进)。A 的 secret **绝不能写 Keychain**(否则会
    // 静默覆盖用户在 B 里新配的手动凭据),状态快照也不能被 A 覆盖。

    fn provision_result_fixture() -> ProvisionResult {
        ProvisionResult {
            app_id: "cli_old_a".into(),
            app_secret: "OLD_SECRET".into(),
            creator_open_id: Some("ou_old".into()),
        }
    }

    /// 记录型 writer 替身:记录是否被调用(真实现是 keychain 写入)。
    fn recording_writer(
        called: Arc<AtomicUsize>,
    ) -> impl FnOnce() -> std::future::Ready<Result<(), String>> {
        move || {
            called.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        }
    }

    /// F1 回归①:A 完成前已被 B 取代 → writer 零调用(secret 不落盘)、
    /// 状态快照不被触碰。
    #[tokio::test]
    async fn finish_provision_superseded_before_write_skips_keychain() {
        let inner = Arc::new(Inner::default());
        // 当前代际是 5,旧会话 A 拿的是 4。
        inner.provision_generation.store(5, Ordering::SeqCst);
        *inner.provision_status.lock() = ProvisionStatusPayload {
            state: "pending".into(),
            ..Default::default()
        };
        let called = Arc::new(AtomicUsize::new(0));

        finish_provision_with(
            inner.clone(),
            4,
            provision_result_fixture(),
            recording_writer(called.clone()),
        )
        .await;

        assert_eq!(
            called.load(Ordering::SeqCst),
            0,
            "被取代的会话绝不能发起 Keychain 写入"
        );
        assert_eq!(
            inner.provision_status.lock().state,
            "pending",
            "状态不被旧会话覆盖"
        );
    }

    /// F1 回归②:A 的写入进行中 B 取代(writer 内部推进代际模拟)→
    /// secret 已入库(不可撤回)但状态快照保持 pending、不被置 done。
    #[tokio::test]
    async fn finish_provision_superseded_during_write_keeps_status() {
        let inner = Arc::new(Inner::default());
        inner.provision_generation.store(4, Ordering::SeqCst);
        *inner.provision_status.lock() = ProvisionStatusPayload {
            state: "pending".into(),
            ..Default::default()
        };

        // writer 执行期间代际前进到 5(模拟 B 在 A 写 Keychain 时启动)。
        let write = {
            let inner = inner.clone();
            async move {
                inner.provision_generation.store(5, Ordering::SeqCst);
                Ok(())
            }
        };
        finish_provision_with(inner.clone(), 4, provision_result_fixture(), || write).await;

        assert_eq!(
            inner.provision_status.lock().state,
            "pending",
            "写入期间被取代时不得覆盖状态快照"
        );
    }

    /// 正路径对照:未被取代时正常写 Keychain 并把 done 快照(app_id /
    /// open_id)写入 —— 证明上面两条负路径断言不是「整体坏掉」造成的假绿。
    #[tokio::test]
    async fn finish_provision_success_sets_done_snapshot() {
        let inner = Arc::new(Inner::default());
        inner.provision_generation.store(7, Ordering::SeqCst);
        *inner.provision_status.lock() = ProvisionStatusPayload {
            state: "pending".into(),
            ..Default::default()
        };
        let called = Arc::new(AtomicUsize::new(0));

        finish_provision_with(
            inner.clone(),
            7,
            provision_result_fixture(),
            recording_writer(called.clone()),
        )
        .await;

        assert_eq!(called.load(Ordering::SeqCst), 1);
        let snapshot = inner.provision_status.lock().clone();
        assert_eq!(snapshot.state, "done");
        assert_eq!(snapshot.app_id.as_deref(), Some("cli_old_a"));
        assert_eq!(snapshot.open_id.as_deref(), Some("ou_old"));
        assert!(!format!("{snapshot:?}").contains("OLD_SECRET"));
    }

    // ── fix round-2 M-4①(轮询循环壳)回归 ─────────────────────────────
    //
    // run_feishu_provision_poll 的循环体已抽成可注入 poll 闭包的
    // run_feishu_provision_poll_with;配合 tokio paused time,deadline /
    // 代际 / transport 错误三条路径都能确定性测试(无需网络)。

    /// 永远 Pending 的脚本闭包。
    fn pending_poll() -> impl Fn() -> std::future::Ready<Result<ProvisionPolling, String>> {
        || std::future::ready(Ok(ProvisionPolling::Pending))
    }

    /// deadline 到期(纯超时,期间无 transport 错误):置「二维码已过期」
    /// 终态错误。paused time 下虚拟时钟自动推进,sleep 即刻返回。
    #[tokio::test(start_paused = true)]
    async fn poll_shell_deadline_expiry_sets_expired_error() {
        let inner = Arc::new(Inner::default());
        inner.provision_generation.store(1, Ordering::SeqCst);
        *inner.provision_status.lock() = ProvisionStatusPayload {
            state: "pending".into(),
            ..Default::default()
        };

        run_feishu_provision_poll_with(
            inner.clone(),
            1,
            crate::auth_region::Region::Cn,
            false,
            5, // expires_secs:虚拟时间下即刻到期
            1,
            pending_poll(),
        )
        .await;

        let snapshot = inner.provision_status.lock().clone();
        assert_eq!(snapshot.state, "error");
        assert!(
            snapshot
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("二维码已过期"),
            "纯超时文案必须是「二维码已过期」,got {:?}",
            snapshot.error
        );
    }

    /// deadline 到期但期间发生过 transport 错误(M-2):文案改「网络异常」,
    /// 不再说「二维码已过期」。
    #[tokio::test(start_paused = true)]
    async fn poll_shell_deadline_after_transport_errors_says_network() {
        let inner = Arc::new(Inner::default());
        inner.provision_generation.store(1, Ordering::SeqCst);
        *inner.provision_status.lock() = ProvisionStatusPayload {
            state: "pending".into(),
            ..Default::default()
        };
        let calls = Arc::new(AtomicUsize::new(0));
        // 前 3 次 transport 错误,之后一直 Pending —— 覆盖「错误后继续重试」。
        let calls_for_closure = calls.clone();
        let flaky_poll = move || {
            let n = calls_for_closure.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if n < 3 {
                Err("飞书轮询请求失败: connection refused".to_string())
            } else {
                Ok(ProvisionPolling::Pending)
            })
        };

        run_feishu_provision_poll_with(
            inner.clone(),
            1,
            crate::auth_region::Region::Cn,
            false,
            5,
            1,
            flaky_poll,
        )
        .await;

        assert!(
            calls.load(Ordering::SeqCst) > 3,
            "transport 错误后必须继续轮询而非终态化"
        );
        let snapshot = inner.provision_status.lock().clone();
        assert_eq!(snapshot.state, "error");
        let msg = snapshot.error.as_deref().unwrap_or_default();
        assert!(msg.contains("网络异常"), "got {msg:?}");
        assert!(!msg.contains("二维码已过期"));
    }

    /// 代际失配提前退出:循环启动前会话已被取代 → poll 零调用、状态快照
    /// 不被触碰(既不置 error 也不覆盖 pending)。
    #[tokio::test(start_paused = true)]
    async fn poll_shell_exits_early_on_generation_mismatch() {
        let inner = Arc::new(Inner::default());
        // 当前代际是 9,本任务拿的是 8。
        inner.provision_generation.store(9, Ordering::SeqCst);
        *inner.provision_status.lock() = ProvisionStatusPayload {
            state: "done".into(),
            app_id: Some("cli_new".into()),
            open_id: None,
            error: None,
        };
        let called = Arc::new(AtomicUsize::new(0));
        let called_for_closure = called.clone();
        let counting_poll = move || {
            called_for_closure.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(ProvisionPolling::Pending))
        };

        run_feishu_provision_poll_with(
            inner.clone(),
            8,
            crate::auth_region::Region::Cn,
            false,
            300,
            1,
            counting_poll,
        )
        .await;

        assert_eq!(
            called.load(Ordering::SeqCst),
            0,
            "被取代的会话绝不能再发起任何 poll"
        );
        let snapshot = inner.provision_status.lock().clone();
        assert_eq!(snapshot.state, "done", "新会话的快照不被旧循环触碰");
        assert_eq!(snapshot.app_id.as_deref(), Some("cli_new"));
    }

    // 命令级集成测试(start/stop 冒烟)不强求:mock_app(tauri::test)
    // 先例存在(app_info.rs),但 channel_start 要读真实 macOS keychain
    // (CI/headless 不可用,secret_tauri::tests 同样只测纯函数),且
    // 需要 manage 完整 LLMState(依赖 HOME 下目录布局)。故 v1 只测
    // 纯函数层 + wire 层,命令体靠类型系统与上述 tripwire 兜底。

    // ── F3②(dispatch_inbound 准入过滤)测试 ──────────────────────────

    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use futures::Stream;
    use kaya_core::channels::outbound::TaggedUpdate;
    use kaya_core::channels::session_key;
    use kaya_core::llm::client::{ChatRequest, LlmError};
    use kaya_core::llm::types::StreamEvent;

    /// 挂起型假 client:stream_chat 返回永不产出事件的流(turn 卡在
    /// provider 上),正路径测试无需真实 LLM。kaya-core 的
    /// ScriptedLlmClient 是 #[cfg(test)] 门控、不跨 crate 可见 —— 这里
    /// 自造假替身。
    struct HangingClient;

    #[async_trait]
    impl LLMClient for HangingClient {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
        {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    /// 无状态 transport 替身:dispatch 测试只关心准入副作用,不看出站。
    struct NullTransport;

    #[async_trait]
    impl ChannelTransport for NullTransport {
        async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
            Ok(())
        }

        async fn push_text(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn dispatch_test_cfg(trusted_root: String) -> TurnConfig {
        TurnConfig {
            turn_lifecycle: Arc::new(Default::default()),
            model: "test-model".into(),
            reasoning_model: None,
            thinking_enabled: false,
            api_key: "test-key".into(),
            base_url: "http://localhost:9".into(),
            locale: Locale::ZhCn,
            scrub_level: ScrubLevel::Strict,
            trusted_root,
            search_cfg: None,
            // 2026-08-22 镜像对齐新字段:dispatch 测试不触达 terminal /
            // 任务工具,全部给空 store(与 kaya-core inbound.rs 测试同款)。
            coding_mode: Arc::new(AtomicBool::new(false)),
            terminal_history: kaya_core::pty::new_terminal_history_store(),
            terminal_writers: kaya_core::pty::TerminalWriterStore::new(),
            control_grants: kaya_core::llm::control_grants::new_control_grant_store(),
            config_edit_grants: kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
            shared_tasks: Arc::new(std::sync::RwLock::new(Vec::new())),
            tab_titles: kaya_core::channels::new_shared_tab_titles(),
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

    /// 2026-09-07(env 三端一致性 P0)装配 tripwire:channel_start 的
    /// TurnConfig 字面量必须把桌面 LLMState 的 env_snapshot 装配进去 ——
    /// revert 成 `Arc::default()` 时全仓测试仍绿(kaya-core 侧只锁
    /// cfg→tool 的 im_run_shell_tool_uses_cfg_env_snapshot),IM 远程
    /// 入口回落到「父进程 env / launchd 最小 PATH」的 bug 静默回归。
    /// 搜索范围限定在 `let cfg = TurnConfig {` 结构体块内:本文件前部
    /// 有方法级 `#[cfg(test)]`(set_mirror_enabled_for_test),
    /// `split("#[cfg(test)]")` 会把 prod 截断到装配点之前(与
    /// run_shell.rs tripwire 注释记录的是同一个自匹配陷阱)。
    #[test]
    fn channel_start_assembles_desktop_env_snapshot_tripwire() {
        let src = include_str!("channel_tauri.rs");
        let start = src
            .find("let cfg = TurnConfig {")
            .expect("TurnConfig assembly not found");
        let end = src[start..]
            .find("\n    };")
            .map(|o| start + o)
            .expect("TurnConfig assembly end not found");
        let block = &src[start..end];
        assert!(
            block.contains("env_snapshot: llm.env_snapshot.clone()"),
            "channel_start must assemble the desktop LLMState env_snapshot \
             into TurnConfig — reverting to Arc::default() keeps every \
             test green while the IM minimal-PATH bug silently returns"
        );
    }

    async fn setup_dispatch_env() -> (
        tempfile::TempDir,
        Arc<Mutex<SessionMap>>,
        AbortFlags,
        kaya_core::llm::conversation::ConversationStore,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        let abort_flags: AbortFlags = Arc::new(Mutex::new(HashMap::new()));
        let conversations = kaya_core::llm::conversation::ConversationStore::new_persistent(
            dir.path().join("convs"),
        )
        .await;
        (dir, sessions, abort_flags, conversations)
    }

    fn feishu_msg(msg_id: &str, chat_id: &str, sender: &str) -> InboundMessage {
        InboundMessage {
            kind: ChannelKind::Feishu,
            chat_id: chat_id.into(),
            msg_id: msg_id.into(),
            text: "你好".into(),
            sender: sender.into(),
        }
    }

    fn counting_factory(calls: Arc<AtomicUsize>) -> ClientFactory {
        Arc::new(move |_cfg: &TurnConfig| -> Arc<dyn LLMClient> {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Arc::new(HangingClient)
        })
    }

    /// F3② 回归①(负路径):陌生 sender 的消息在**任何副作用之前**
    /// 被拦下 —— ClientFactory 零调用、SessionMap 零条目(conversation
    /// 不建、agent turn 不起)、last_chat 不被改写(Task 6:陌生人的
    /// 消息不能把镜像目标引到别的 chat)。spec §3.3「默认拒绝陌生人」
    /// 的安全不变量。
    #[tokio::test]
    async fn dispatch_drops_non_allowlisted_sender_before_any_side_effect() {
        // 2026-08-31 review W2-4:allowlist 丢弃路径会经 log_channel_warn
        // 落一行 app_log(~/.kaya/logs)—— 重定向 HOME 到 tempdir,不写
        // 真实用户目录(crate::HOME_LOCK 串行化 process-global set_var)。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        // Task 9:dispatch_inbound 需要 AppHandle(mock_app 先例:
        // app_info.rs)+ ChannelState(last_chat / 镜像开关载体)。
        let app = tauri::test::mock_app();
        let state = ChannelState::new();

        dispatch_inbound(
            feishu_msg("msg-stranger", "ou_stranger", "ou_evil"),
            &["ou_alice".to_string()],
            app.handle(),
            &state,
            sessions.clone(),
            conversations.clone(),
            Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags,
            cfg,
            counting_factory(calls.clone()),
            Arc::new(NullTransport),
        )
        .await;

        // 给潜在的错误放行留调度时间,再断言零副作用。
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "陌生 sender 绝不能触发 LLM client 构建/agent turn"
        );
        assert!(
            sessions
                .lock()
                .await
                .get(&session_key(ChannelKind::Feishu, "ou_stranger"))
                .is_none(),
            "陌生 sender 不得产生会话映射(conversation 不应被创建)"
        );
        assert!(
            state.mirror_chat_key().is_none(),
            "陌生 sender 不得改写镜像目标 last_chat"
        );
    }

    /// F3② 回归②(正路径对照):allowlist 内 sender 正常进入管线 ——
    /// factory 被调用、会话映射建立。证明负路径的零断言不是
    /// 「dispatch 整体坏掉」造成的假绿。
    #[tokio::test]
    async fn dispatch_passes_allowlisted_sender_into_pipeline() {
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        let app = tauri::test::mock_app();
        let state = ChannelState::new();

        dispatch_inbound(
            feishu_msg("msg-alice", "ou_alice", "ou_alice"),
            &["ou_alice".to_string()],
            app.handle(),
            &state,
            sessions.clone(),
            conversations.clone(),
            Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags,
            cfg,
            counting_factory(calls.clone()),
            Arc::new(NullTransport),
        )
        .await;

        // 准入通过即更新镜像目标(Task 6),不等 turn 完成。
        assert_eq!(
            state.mirror_chat_key().as_deref(),
            Some("feishu:ou_alice"),
            "准入通过的入站消息应把 last_chat 指向该 chat"
        );

        // handle_inbound 是 fire-and-forget:轮询等 turn 真正走到 client 构建。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for allowlisted turn to reach client factory"
            );
            if calls.load(std::sync::atomic::Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            sessions
                .lock()
                .await
                .get(&session_key(ChannelKind::Feishu, "ou_alice"))
                .is_some(),
            "allowlist 内 sender 应建立会话映射"
        );
    }

    /// 准入通过的入站消息 → mirror.json 落盘;陌生人消息 → 不落盘
    /// (与「不得改写 last_chat」的对称回归锁)。
    #[tokio::test(flavor = "multi_thread")]
    async fn allowlisted_inbound_persists_mirror_chat() {
        // 陌生人路径经 log_channel_warn 落 app_log(~/.kaya/logs):
        // HOME 重定向到 tempdir(HOME_LOCK 串行化,同 dispatch_drops 先例)。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        let app = tauri::test::mock_app();
        let state = ChannelState::new();
        // mirror_path 指到 tempdir(channel_start 正常填 ~/.kaya/...,测试隔离)。
        let mirror_path = dir.path().join("mirror.json");
        *state.inner.mirror_path.lock() = Some(mirror_path.clone());

        dispatch_inbound(
            feishu_msg("msg-persist", "oc_persist", "ou_alice"),
            &["ou_alice".to_string()],
            app.handle(),
            &state,
            sessions.clone(),
            conversations.clone(),
            Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags.clone(),
            cfg,
            counting_factory(calls.clone()),
            Arc::new(NullTransport),
        )
        .await;

        // spawn 即发即弃:轮询(至多 2s)等落盘完成,断言内容含 chat key。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let saved = loop {
            if let Ok(text) = std::fs::read_to_string(&mirror_path) {
                break text;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "mirror.json 未在 2s 内落盘"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(saved.contains("feishu:oc_persist"), "got: {saved}");

        // 陌生人消息:不改写 last_chat(既有回归),也不同步落盘。
        let cfg2 = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        dispatch_inbound(
            feishu_msg("msg-stranger2", "oc_evil", "ou_evil"),
            &["ou_alice".to_string()],
            app.handle(),
            &state,
            sessions.clone(),
            conversations.clone(),
            Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags,
            cfg2,
            counting_factory(calls),
            Arc::new(NullTransport),
        )
        .await;
        // 给潜在的错误落盘留调度时间,再断言文件内容不变。
        tokio::time::sleep(Duration::from_millis(200)).await;
        let after = std::fs::read_to_string(&mirror_path).unwrap();
        assert_eq!(after, saved, "陌生人消息不得改写 mirror.json");
        assert_eq!(
            state.mirror_chat_key().as_deref(),
            Some("feishu:oc_persist"),
            "陌生人消息不得改写 last_chat"
        );
    }

    /// 同一 chat 的连续准入消息不重复落盘(2026-09-01 评审修复:与盘上
    /// 信念比较,未变跳过);chat 变化时仍正常改写,盘上信念由落盘
    /// task 成功后回写。
    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_inbound_same_chat_skips_mirror_persist() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let app = tauri::test::mock_app();
        let state = ChannelState::new();
        let mirror_path = dir.path().join("mirror.json");
        *state.inner.mirror_path.lock() = Some(mirror_path.clone());

        let allowlist = ["ou_alice".to_string()];
        let dispatch = |msg_id: &str, chat: &str| {
            dispatch_inbound(
                feishu_msg(msg_id, chat, "ou_alice"),
                &allowlist,
                app.handle(),
                &state,
                sessions.clone(),
                conversations.clone(),
                Arc::new(Mutex::new(MsgIdDedup::new(64))),
                abort_flags.clone(),
                dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned()),
                counting_factory(calls.clone()),
                Arc::new(NullTransport),
            )
        };

        // 第一条消息:信念为 None → 落盘,成功后信念回写。
        dispatch("msg-r1", "oc_repeat").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(text) = std::fs::read_to_string(&mirror_path) {
                assert!(text.contains("feishu:oc_repeat"), "got: {text}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "mirror.json 未在 2s 内落盘"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // 回写发生在落盘 task 内、文件可见之后(独立调度),Windows 满载
        // runner 上文件已可读但回写尚未执行——与落盘同款 deadline 轮询,
        // 不做即时断言(2026-09-05 v2.1.14 CI windows leg flake)。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if state.inner.mirror_persisted.lock().as_deref() == Some("feishu:oc_repeat") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "落盘成功后盘上信念未在 2s 内回写"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 第二条消息同 chat:删掉文件模拟外部干扰,跳过落盘 → 文件
        // 不得重建(证明走的是 skip 分支而非又一次写盘)。
        std::fs::remove_file(&mirror_path).unwrap();
        dispatch("msg-r2", "oc_repeat").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !mirror_path.exists(),
            "同 chat 未变化应跳过落盘,mirror.json 不得重建"
        );

        // 第三条消息换 chat:信念不同 → 正常落盘收敛。
        dispatch("msg-r3", "oc_other").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(text) = std::fs::read_to_string(&mirror_path) {
                assert!(text.contains("feishu:oc_other"), "got: {text}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "chat 变化后 mirror.json 未在 2s 内落盘"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ── 2026-08-31 review W2-3:dispatch / 适配 task 的 panic 监督 ─────

    /// 造一个带 runtime 条目的 ChannelState,返回 (state, identity_rx)
    /// —— identity_rx 与条目里的 shutdown_rx 同 channel(watchdog 的
    /// 「仍是当前实例」判定依据)。
    async fn state_with_watchdog_runtime() -> (ChannelState, watch::Receiver<bool>) {
        let dir = tempfile::tempdir().unwrap();
        let state = ChannelState::new();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let map = SessionMap::load(dir.path().join("sessions.json")).await;
        *state.inner.runtime.lock().await = Some(RuntimeHandle {
            kind: "feishu".into(),
            session_revocation_gate: Arc::new(StdMutex::new(shutdown)),
            shutdown_rx: shutdown_rx.clone(),
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            abort_flags: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(map)),
            mirror_convs: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            transport: Arc::new(NullTransport),
            locale: "zh-CN".into(),
            inject: dummy_inject_ctx(&dir).await,
            interaction_inject_fp: Arc::new(StdMutex::new(HashMap::new())),
            interaction_deferred: Arc::new(Mutex::new(std::collections::HashSet::new())),
            pending_notify: Arc::new(StdMutex::new(HashMap::new())),
            turn_serializer: Arc::new(ConvSerialize::default()),
            liveness: None,
            remote_pending: Arc::new(StdMutex::new(HashMap::new())),
            remote_card_epochs: Arc::new(StdMutex::new(HashMap::new())),
            early_resolved_cards: Arc::new(StdMutex::new(HashMap::new())),
            join: tokio::spawn(async {}),
        });
        (state, shutdown_rx)
    }

    /// panic(JoinError)+ 仍是当前实例 → last_error 写入、runtime
    /// 条目被 stop_inner 落定(running → false)、app_log 留痕。
    #[tokio::test]
    async fn sub_task_panic_settles_state_and_logs() {
        let _lock = crate::HOME_LOCK.lock();
        let home = crate::app_log_tauri::HomeGuard::new();
        let (state, identity_rx) = state_with_watchdog_runtime().await;
        // 真实 JoinError:spawn 一个立刻 panic 的 task(panic 横幅打到
        // 测试 stderr 是预期噪音,panicking_turn_emits_error_not_silence
        // 同款先例)。
        let panic_outcome = tokio::spawn(async { panic!("boom W2-3") }).await;
        assert!(panic_outcome.is_err());

        on_sub_task_exit(&state.inner, &identity_rx, "dispatch", panic_outcome).await;

        let err = state.inner.last_error.lock().clone();
        assert!(
            err.as_deref()
                .is_some_and(|e| e.contains("dispatch") && e.contains("panicked")),
            "last_error 必须写明是哪个 task panic: {err:?}"
        );
        assert!(
            state.inner.runtime.lock().await.is_none(),
            "runtime 条目必须被落定(running → false)"
        );
        // R1 W2(原子 take 后 stop_handle 落定):该实例的 shutdown 通道
        // 必须被 signal —— bot 主循环靠它退出。用 borrow 值断言:
        // stop_handle 结束后 handle(含 tx)已 drop,has_changed 在
        // sender 关闭后返回 Err,不能用它判定。
        assert!(
            *identity_rx.borrow(),
            "stop 必须 signal 本实例的 shutdown 通道"
        );
        // app_log 留痕(HomeGuard 已把 HOME 切到 tempdir)。
        let logs = std::fs::read_dir(
            std::path::Path::new(&std::env::var("HOME").expect("HomeGuard 已切 HOME"))
                .join(".kaya/logs"),
        )
        .expect("app_log 目录必须存在");
        let content: String = logs
            .filter_map(|e| e.ok())
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .collect();
        assert!(content.contains("sub_task_panic"), "got: {content}");
        drop(home);
    }

    /// 正常退出(Ok)→ 不动任何状态(终态由 bot wrapper 负责);
    /// 旧实例(identity 不匹配)的 panic → 不写状态、不停新实例。
    #[tokio::test]
    async fn sub_task_clean_exit_and_stale_identity_are_noop() {
        let (state, identity_rx) = state_with_watchdog_runtime().await;

        // 正常退出:last_error / runtime 都不动。
        on_sub_task_exit(&state.inner, &identity_rx, "dispatch", Ok(())).await;
        assert!(state.inner.last_error.lock().is_none());
        assert!(state.inner.runtime.lock().await.is_some());

        // 旧实例:identity_rx 来自另一代(新 watch channel)→ 不动状态。
        let (_tx, other_rx) = watch::channel(false);
        let panic_outcome = tokio::spawn(async { panic!("stale boom") }).await;
        on_sub_task_exit(&state.inner, &other_rx, "wecom_adapter", panic_outcome).await;
        assert!(
            state.inner.last_error.lock().is_none(),
            "旧实例的 panic 不得写当前状态"
        );
        assert!(
            state.inner.runtime.lock().await.is_some(),
            "旧实例的 panic 不得停当前实例"
        );
        // R1 W2:误停的直接可观测面 —— 当前实例的 shutdown 通道不得
        // 被 signal(此前 check-then-act 竞态下新实例会被误停)。
        assert!(
            !*identity_rx.borrow(),
            "旧实例的 panic 不得 signal 当前实例的 shutdown 通道"
        );
    }

    /// R1 W2:入站失败提示文案双语 —— 纯函数锁定 zh/en 两形态,
    /// en 文案不得含 CJK(防复制粘贴漂移)。
    #[test]
    fn inbound_failure_notice_text_is_locale_aware() {
        assert!(inbound_failure_notice_text(Locale::ZhCn).contains("请重新发送"));
        let en = inbound_failure_notice_text(Locale::En);
        assert!(en.contains("resend"), "en 文案: {en}");
        assert!(
            !en.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "en 文案不得含中文: {en}"
        );
    }

    /// W2-8:入站处理失败的补偿提示 —— 向该 chat 补发「请重发」纯文本
    /// (即发即弃;RecordingTransport 记录 push_text 断言文案与目标)。
    #[tokio::test]
    async fn inbound_failure_notice_pushes_retry_hint() {
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        spawn_inbound_failure_notice(
            transport.clone(),
            ChannelKind::Feishu,
            "oc_x".into(),
            Locale::ZhCn,
        );
        // 即发即弃 spawn:轮询等 push 落地。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for failure notice push"
            );
            if !transport.pushes.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pushes = transport.pushes.lock().clone();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, "oc_x");
        assert!(
            pushes[0].1.contains("请重新发送"),
            "补偿提示文案: {}",
            pushes[0].1
        );
    }

    /// R1 W2:英文渠道(locale=en 快照)的补偿提示走英文文案 ——
    /// 真实 push 路径(RecordingTransport 记录),非只测纯函数。
    #[tokio::test]
    async fn inbound_failure_notice_pushes_english_hint() {
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        spawn_inbound_failure_notice(
            transport.clone(),
            ChannelKind::Wecom,
            "wr_x".into(),
            Locale::En,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for failure notice push"
            );
            if !transport.pushes.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pushes = transport.pushes.lock().clone();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, "wr_x");
        assert!(
            pushes[0].1.contains("resend"),
            "补偿提示文案: {}",
            pushes[0].1
        );
    }

    // ── Task 6(2026-08-22)镜像状态机测试 ─────────────────────────────

    /// 镜像关(默认)→ 永不绑定,即便 channel 在运行。
    #[tokio::test]
    async fn mirror_off_never_binds() {
        let state = ChannelState::new();
        assert!(state.mirror_on_turn_start("c_1").await.is_none());
    }

    /// 镜像开但未运行(无 runtime)→ 不激活。
    #[tokio::test]
    async fn mirror_without_known_chat_is_inert() {
        let state = ChannelState::new();
        state.set_mirror_enabled_for_test(true);
        // 未运行(无 runtime)→ 不激活
        assert!(state.mirror_on_turn_start("c_1").await.is_none());
    }

    /// 迁移判定矩阵(brief Step 1):Migrate / Keep / Bind 三分支锁定。
    #[test]
    fn migration_decision_matrix() {
        // decide_migration(bound: Option<&str>, current: &str) -> Migration
        assert_eq!(decide_migration(Some("c_old"), "c_new"), Migration::Migrate);
        assert_eq!(decide_migration(Some("c_new"), "c_new"), Migration::Keep);
        assert_eq!(decide_migration(None, "c_new"), Migration::Bind);
    }

    /// channel_set_mirror wire tripwire:snake_case `enabled` 必填 —
    /// 缺省兜底会掩盖前端 payload 漂移(开关没有合理默认值)。
    #[test]
    fn set_mirror_args_deserializes_snake_case_and_requires_enabled() {
        let args: SetMirrorArgs = serde_json::from_str(r#"{ "enabled": true }"#).unwrap();
        assert!(args.enabled);
        assert!(
            serde_json::from_str::<SetMirrorArgs>(r#"{}"#).is_err(),
            "enabled 缺失必须反序列化失败"
        );
    }

    /// 2026-08-22 一致性修复:channel_set_coding_mode wire tripwire。
    /// enabled 必填(无 serde default)—— 缺失 = 反序列化失败 = fail closed。
    #[test]
    fn channel_set_coding_mode_args_deserializes_js_payload() {
        let on: SetCodingModeArgs =
            serde_json::from_value(serde_json::json!({ "enabled": true })).unwrap();
        assert!(on.enabled);
        let off: SetCodingModeArgs =
            serde_json::from_value(serde_json::json!({ "enabled": false })).unwrap();
        assert!(!off.enabled);
        assert!(serde_json::from_value::<SetCodingModeArgs>(serde_json::json!({})).is_err());
    }

    /// Inner.coding_mode 默认 false(fail closed 锁死),store 可翻转。
    #[test]
    fn inner_coding_mode_defaults_false_and_flips() {
        let state = ChannelState::new();
        assert!(!state.inner.coding_mode.load(Ordering::Relaxed));
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        assert!(state.inner.coding_mode.load(Ordering::Relaxed));
    }

    /// 记录型 transport:记录 push_text 的 (chat_id, text),供迁移
    /// 通知断言;send_update 无操作(镜像 writer 出站不在本组断言范围)。
    struct RecordingTransport {
        pushes: StdMutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl ChannelTransport for RecordingTransport {
        async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
            Ok(())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .push((chat_id.to_string(), text.to_string()));
            Ok(())
        }
    }

    /// 构造带 runtime 的 ChannelState(镜像开):sessions 预置可选绑定,
    /// last_chat 预置可选镜像目标。直接填 Inner 字段(同模块测试,
    /// 不碰 keychain / 网络)。
    async fn state_with_runtime(
        dir: &tempfile::TempDir,
        bound: Option<(&str, &str)>,
        last_chat: Option<&str>,
        transport: Arc<dyn ChannelTransport>,
    ) -> ChannelState {
        let state = ChannelState::new();
        state.set_mirror_enabled_for_test(true);
        let mut map = SessionMap::load(dir.path().join("sessions.json")).await;
        if let Some((k, v)) = bound {
            map.put(k, v.to_string());
        }
        let (shutdown, shutdown_rx) = watch::channel(false);
        *state.inner.last_chat.lock() = last_chat.map(|s| s.to_string());
        *state.inner.runtime.lock().await = Some(RuntimeHandle {
            kind: "feishu".into(),
            session_revocation_gate: Arc::new(StdMutex::new(shutdown)),
            shutdown_rx,
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            abort_flags: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(map)),
            mirror_convs: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            transport,
            locale: "zh-CN".into(),
            inject: dummy_inject_ctx(dir).await,
            interaction_inject_fp: Arc::new(StdMutex::new(HashMap::new())),
            interaction_deferred: Arc::new(Mutex::new(std::collections::HashSet::new())),
            pending_notify: Arc::new(StdMutex::new(HashMap::new())),
            turn_serializer: Arc::new(ConvSerialize::default()),
            liveness: None,
            remote_pending: Arc::new(StdMutex::new(HashMap::new())),
            remote_card_epochs: Arc::new(StdMutex::new(HashMap::new())),
            early_resolved_cards: Arc::new(StdMutex::new(HashMap::new())),
            join: tokio::spawn(async {}),
        });
        state
    }

    /// 镜像/通知测试用的占位注入上下文(2026-08-28):不触达注入路径的
    /// 测试共享此 dummy(HangingClient 永不产出事件);注入测试用
    /// state_with_inject_runtime 自带 scripted client。
    async fn dummy_inject_ctx(dir: &tempfile::TempDir) -> InteractionInjectCtx {
        InteractionInjectCtx {
            conversations: kaya_core::llm::conversation::ConversationStore::new_persistent(
                dir.path().join("convs-dummy"),
            )
            .await,
            dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
            cfg: dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned()),
            clients: counting_factory(Arc::new(AtomicUsize::new(0))),
        }
    }

    /// 等通知 push(即发即弃的 spawn,轮询替代 sleep 定时)。
    async fn wait_pushes(transport: &RecordingTransport, want: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for mirror notification push"
            );
            if transport.pushes.lock().len() >= want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Bind 路径:chat 尚无绑定 → 建立绑定 + flush 落盘 + 推「已镜像」
    /// 通知;返回的 binding 指向该 chat。
    #[tokio::test]
    async fn mirror_binds_unbound_chat_persists_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, Some("feishu:oc_1"), transport.clone()).await;

        let binding = state
            .mirror_on_turn_start("c_new")
            .await
            .expect("镜像开 + 运行中 + 已知 chat → 必须命中绑定");
        assert_eq!(binding.chat_key, "feishu:oc_1");

        // sessions 条目已更新并落盘(重新 load 读回)。
        let rt = state.inner.runtime.lock().await;
        let sessions = rt.as_ref().unwrap().sessions.lock().await;
        assert_eq!(sessions.get("feishu:oc_1").as_deref(), Some("c_new"));
        drop(sessions);
        drop(rt);
        let reloaded = SessionMap::load(dir.path().join("sessions.json")).await;
        assert_eq!(reloaded.get("feishu:oc_1").as_deref(), Some("c_new"));

        wait_pushes(&transport, 1).await;
        let pushes = transport.pushes.lock();
        assert_eq!(pushes[0].0, "oc_1", "通知按 chat_key split 取 chat_id");
        assert!(pushes[0].1.contains("已镜像"), "got {:?}", pushes[0].1);
    }

    /// Keep 路径:绑定 conv == 本 conv → 不动 sessions、零通知。
    #[tokio::test]
    async fn mirror_keep_keeps_binding_without_notify() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;

        let binding = state.mirror_on_turn_start("c_1").await.unwrap();
        assert_eq!(binding.chat_key, "feishu:oc_1");
        // 给潜在的错误通知留调度时间,再断言零副作用。
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(transport.pushes.lock().is_empty(), "Keep 分支不得通知");
        let rt = state.inner.runtime.lock().await;
        let sessions = rt.as_ref().unwrap().sessions.lock().await;
        assert_eq!(sessions.get("feishu:oc_1").as_deref(), Some("c_1"));
    }

    /// Migrate 路径(kaya 端新建 session):绑定 conv ≠ 本 conv → 原子
    /// 迁移 sessions 条目 + 推「已开启新会话」通知。
    #[tokio::test]
    async fn mirror_migrates_binding_on_new_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_old")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;

        let binding = state.mirror_on_turn_start("c_new").await.unwrap();
        assert_eq!(binding.chat_key, "feishu:oc_1");
        let rt = state.inner.runtime.lock().await;
        let sessions = rt.as_ref().unwrap().sessions.lock().await;
        assert_eq!(sessions.get("feishu:oc_1").as_deref(), Some("c_new"));

        wait_pushes(&transport, 1).await;
        let pushes = transport.pushes.lock();
        assert_eq!(pushes[0].0, "oc_1");
        assert!(
            pushes[0].1.contains("已开启新会话"),
            "got {:?}",
            pushes[0].1
        );
    }

    /// 关镜像不断绑定(brief ⑧):enabled=false 后 mirror_on_turn_start
    /// 直接 None,sessions 条目保留(重开命中 Keep)。
    #[tokio::test]
    async fn mirror_disable_returns_none_but_keeps_binding() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport,
        )
        .await;

        state.set_mirror_enabled_for_test(false);
        assert!(state.mirror_on_turn_start("c_1").await.is_none());
        let rt = state.inner.runtime.lock().await;
        let sessions = rt.as_ref().unwrap().sessions.lock().await;
        assert_eq!(
            sessions.get("feishu:oc_1").as_deref(),
            Some("c_1"),
            "关镜像不得清 sessions 绑定"
        );
    }

    /// 回归锁(review Fix,2026-08-23):stop_inner 不得 abort 桌面镜像
    /// 绑定的 conv。场景:sessions 里 feishu:oc_2 → c_im(IM 创建的
    /// 会话),桌面 turn 经 mirror_on_turn_start 把 feishu:oc_1 绑定到
    /// 桌面 conv c_desktop —— 此后 conv_ids() 同时包含两者;stop_inner
    /// 只 abort c_im,c_desktop 的在途 turn(用户正在生成的回复)必须
    /// 完好。
    #[tokio::test]
    async fn stop_inner_skips_desktop_mirror_convs() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_2", "c_im")),
            Some("feishu:oc_1"),
            transport,
        )
        .await;

        // 桌面 llm_chat 入口:Bind 路径把桌面 conv 写进 sessions。
        let binding = state.mirror_on_turn_start("c_desktop").await.unwrap();
        assert_eq!(binding.chat_key, "feishu:oc_1");

        // 两个 conv 各有一条在途 turn(abort_flags 有条目)。
        let (im_tx, im_rx) = watch::channel(false);
        let (desktop_tx, desktop_rx) = watch::channel(false);
        {
            let rt = state.inner.runtime.lock().await;
            let mut flags = rt.as_ref().unwrap().abort_flags.lock().await;
            flags.insert("c_im".to_string(), Arc::new(im_tx));
            flags.insert("c_desktop".to_string(), Arc::new(desktop_tx));
        }

        assert!(stop_inner(&state.inner).await, "有 runtime 应返回 true");

        assert!(*im_rx.borrow(), "IM 创建的 conv 在途 turn 应被定向 abort");
        assert!(
            !*desktop_rx.borrow(),
            "桌面镜像 conv 在途 turn 不得被 abort(修复前这里会被误杀)"
        );
    }

    #[tokio::test]
    async fn mirror_binding_cannot_cross_bot_restart_even_for_same_chat_id() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            Arc::new(NullTransport),
        )
        .await;
        let binding = state.mirror_on_turn_start("c_1").await.unwrap();
        // 新实例可能有相同的渠道名与 chat_id，旧回合不得借用它的 transport。
        state
            .inner
            .runtime
            .lock()
            .await
            .as_mut()
            .unwrap()
            .session_binding_epoch = Arc::new(AtomicU64::new(0));
        assert!(build_mirror_sink(&state, &binding, false).await.is_none());
    }

    /// build_mirror_sink:无 runtime(未运行)→ None,调用方退化单 sink。
    #[tokio::test]
    async fn build_mirror_sink_none_without_runtime() {
        let state = ChannelState::new();
        let binding = MirrorBinding {
            chat_key: "feishu:oc_1".into(),
            channel_instance: Arc::default(),
        };
        assert!(build_mirror_sink(&state, &binding, false).await.is_none());
    }

    /// build_mirror_sink 正路径:运行中 → 装配出 sink;访问器与
    /// mirror_chat_key 一并锁定。
    #[tokio::test]
    async fn build_mirror_sink_some_with_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport,
        )
        .await;
        assert!(state.mirror_enabled());
        assert_eq!(state.mirror_chat_key().as_deref(), Some("feishu:oc_1"));
        assert!(state.current_transport().await.is_some());
        let binding = state.mirror_on_turn_start("c_1").await.unwrap();
        assert!(build_mirror_sink(&state, &binding, false).await.is_some());
    }

    /// 终评 C1 跨层契约回归(2026-08-22):镜像 sink(ChannelEventSink +
    /// spawn_writer)接到**带代次守卫的真实 FeishuTransport**(wiremock
    /// 假 open API:tenant token / 发卡片 / PATCH)。修复前
    /// build_mirror_sink 从不发 Start → 代次守卫把后续 Delta/Finish
    /// 全部静默吞掉,镜像正文死路;修复后 Start 直发登记活跃上下文,
    /// Delta 进卡片内容、Finish 走卡片收尾。负半面(无 Start 被吞)与
    /// 正半面(有 Start 放行)都锁死。
    #[tokio::test]
    async fn mirror_sink_start_unblocks_delta_and_finish_on_real_feishu_transport() {
        use kaya_core::channels::feishu::{build_lark_client, FeishuConfig, FeishuTransport};
        use kaya_core::llm::events::LlmEvent;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // build_lark_client 经应用代理适配器构造:测试进程未跑 Tauri
        // bootstrap,代理运行态默认 Loading(fail-closed)。固定 Direct,
        // 与 usage upload 等 src-tauri 出口测试同契约。
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "msg": "ok", "expire": 7200, "tenant_access_token": "t-mirror-test"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "msg": "ok",
                "data": {
                    "message_id": "om_mirror_card",
                    "msg_type": "interactive",
                    "create_time": "0", "update_time": "0",
                    "deleted": false, "updated": false,
                    "chat_id": "oc_1",
                    "sender": { "id": "a", "id_type": "app_id", "sender_type": "app", "tenant_key": "t" },
                    "body": { "content": "{}" }
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_mirror_card"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "msg": "ok"
            })))
            .mount(&server)
            .await;

        let transport = Arc::new(FeishuTransport::new(
            Arc::new(
                build_lark_client(&FeishuConfig {
                    app_id: "cli_mirror".into(),
                    app_secret: "secret".into(),
                    base_url: Some(server.uri()),
                    ws_endpoint_url: None,
                    locale: Locale::ZhCn,
                })
                .expect("lark client via proxy adapter"),
            ),
            Locale::ZhCn,
        ));

        // 负半面:没有 Start 登记时,Delta/Finish 被代次守卫静默吞掉
        // (全新代次、无活跃上下文 → Ok 且零状态)。
        let orphan_gen = next_generation();
        transport
            .send_update(
                "oc_1",
                &TaggedUpdate::new(orphan_gen, OutboundUpdate::Delta("孤儿增量".into())),
            )
            .await
            .unwrap();
        transport
            .send_update(
                "oc_1",
                &TaggedUpdate::new(orphan_gen, OutboundUpdate::Finish("孤儿全文".into())),
            )
            .await
            .unwrap();
        assert!(
            transport.chat_state("oc_1").await.is_none(),
            "没有 Start 时 Delta/Finish 必须被吞,不得凭空创建上下文"
        );

        // 正半面:Start 与 Delta 在同一队列投递，调用方无需等待建卡。
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;
        let binding = state.mirror_on_turn_start("c_1").await.unwrap();
        let sink = build_mirror_sink(&state, &binding, false)
            .await
            .expect("运行中 + 已知 chat → 镜像 sink 必须装配成功");
        // Delta 经 sink → writer(首条立即刷新)→ push_delta:正文进卡片。
        sink.emit(LlmEvent::TextDelta {
            conversation_id: "c_1".into(),
            message_id: "m1".into(),
            delta: "镜像正文第一段".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((_, message_id, content)) = transport.chat_state("oc_1").await {
                if content.contains("镜像正文第一段") {
                    assert_eq!(message_id.as_deref(), Some("om_mirror_card"));
                    break;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Start 登记后 Delta 仍被吞(修复未生效)"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Finish(累计全文)走卡片收尾:占位 id 被取走、正文清空。
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c_1".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            // 2026-09-06(finish_reply 收尾即删条目):成功收尾的判定从
            // 「条目在但内容清空」变为「条目已删」—— 两种形态都接受,
            // 反对面是守卫吞掉 Finish(内容/占位 id 原样残留)。
            let closed = match transport.chat_state("oc_1").await {
                None => true,
                Some((_, message_id, content)) => message_id.is_none() && content.is_empty(),
            };
            if closed {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Finish 未走卡片收尾路径(代次守卫仍在吞)"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 2026-09-29 复审 #1(静默协议 P0,spec §4.1):lazy_start=true 的
    /// 镜像 sink 不 upfront 发 Start;静默 host 回合(零 delta + 空
    /// Finish)零出站 —— 不在镜像 chat 留「(本次回复为空)」卡;
    /// 有内容的回合首个 Delta 触发惰性 Start(同代次、先于 Delta)。
    #[tokio::test]
    async fn build_mirror_sink_lazy_start_silent_turn_sends_nothing() {
        use kaya_core::llm::events::LlmEvent;

        /// 记录 send_update 更新序列的最小 transport(本测试只关心
        /// 卡片状态机入口,不关心 push_text)。
        #[derive(Default)]
        struct UpdatesTransport {
            updates: StdMutex<Vec<OutboundUpdate>>,
        }
        #[async_trait]
        impl ChannelTransport for UpdatesTransport {
            async fn send_update(
                &self,
                _chat_id: &str,
                update: &TaggedUpdate,
            ) -> Result<(), String> {
                self.updates.lock().push(update.update.clone());
                Ok(())
            }
            async fn push_text(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(UpdatesTransport::default());
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;
        let binding = state.mirror_on_turn_start("c_1").await.unwrap();
        let sink = build_mirror_sink(&state, &binding, true)
            .await
            .expect("运行中 + 已知 chat → 镜像 sink 必须装配成功");
        assert!(
            transport.updates.lock().is_empty(),
            "lazy 装配不得 upfront 发 Start"
        );
        // 静默回合:零 delta + 空 Finish → writer 投递完仍零出站。
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c_1".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        // 断言「什么都没发生」只能给窗口:writer 收 Finish 即处理退出,
        // 300ms 足够覆盖投递调度(对照:若空 Finish 被转发,transport
        // 在同窗口内必有记录)。
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            transport.updates.lock().is_empty(),
            "静默 host 回合的镜像不得有任何出站: {:?}",
            transport.updates.lock()
        );

        // 有内容的回合:首个 Delta 触发惰性 Start,且 Start 先于 Delta。
        let sink2 = build_mirror_sink(&state, &binding, true)
            .await
            .expect("第二回合装配");
        sink2.emit(LlmEvent::TextDelta {
            conversation_id: "c_1".into(),
            message_id: "m1".into(),
            delta: "镜像正文".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let got = transport.updates.lock().clone();
            if got.iter().any(|u| matches!(u, OutboundUpdate::Delta(_))) {
                assert_eq!(
                    got.first(),
                    Some(&OutboundUpdate::Start),
                    "首个更新必须是惰性补发的 Start: {got:?}"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Delta 未触发惰性 Start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// fix round 1 并发回归:两个不同 conv 并发调 mirror_on_turn_start。
    /// 修复前读改写非原子 —— 双方都按旧 bound 判定,两条「已镜像」/
    /// 「已开启新会话」重复通知、最终 bound 取决于谁后 flush。修复后
    /// get→判定→put→flush 一把锁:先到者 Bind(「已镜像」),后到者
    /// 在锁内读到已落盘的 bound → Migrate(「已开启新会话」)——
    /// 恰好各一条通知,最终 bound 确定为后到者的 conv(后者胜)。
    #[tokio::test]
    async fn mirror_concurrent_turns_single_migration_notice_deterministic_bound() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state =
            Arc::new(state_with_runtime(&dir, None, Some("feishu:oc_1"), transport.clone()).await);

        let s_a = state.clone();
        let s_b = state.clone();
        let (r_a, r_b) = tokio::join!(
            tokio::spawn(async move { s_a.mirror_on_turn_start("c_a").await }),
            tokio::spawn(async move { s_b.mirror_on_turn_start("c_b").await }),
        );
        assert!(r_a.unwrap().is_some() && r_b.unwrap().is_some());

        wait_pushes(&transport, 2).await;
        // guard 收窄到无 await 的块内(clippy await_holding_lock)。
        let (total, binds, migrates) = {
            let pushes = transport.pushes.lock();
            (
                pushes.len(),
                pushes.iter().filter(|(_, t)| t.contains("已镜像")).count(),
                pushes
                    .iter()
                    .filter(|(_, t)| t.contains("已开启新会话"))
                    .count(),
            )
        };
        assert_eq!(total, 2, "通知恰好两条:一条绑定 + 一条迁移");
        assert_eq!(binds, 1, "绑定通知恰好一条(修复前会是两条)");
        assert_eq!(migrates, 1, "迁移通知恰好一条,不重复");

        // 最终 bound 确定:必是 c_a / c_b 之一;且胜者的下一 turn 是
        // Keep(零新通知)—— 锁内重读保证判定始终基于已落盘状态。
        let winner = {
            let rt = state.inner.runtime.lock().await;
            let sessions = rt.as_ref().unwrap().sessions.lock().await;
            sessions.get("feishu:oc_1").expect("绑定必须存在")
        };
        assert!(winner == "c_a" || winner == "c_b", "got {winner}");
        let pushes_before = transport.pushes.lock().len();
        assert!(state.mirror_on_turn_start(&winner).await.is_some());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            transport.pushes.lock().len(),
            pushes_before,
            "胜者的下一 turn 必须命中 Keep,不再通知"
        );
    }

    /// fix round 1 顺序等价验证:第二次判定基于第一次的落盘 ——
    /// c_a 先 Bind,c_b 随后读到 bound=c_a → Migrate(后者胜)。
    #[tokio::test]
    async fn mirror_sequential_second_call_sees_first_committed_bound() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, Some("feishu:oc_1"), transport.clone()).await;

        assert!(state.mirror_on_turn_start("c_a").await.is_some());
        assert!(state.mirror_on_turn_start("c_b").await.is_some());

        wait_pushes(&transport, 2).await;
        // guard 收窄到无 await 的块内(clippy await_holding_lock)。
        let (first_is_bind, second_is_migrate) = {
            let pushes = transport.pushes.lock();
            (
                pushes[0].1.contains("已镜像"),
                pushes[1].1.contains("已开启新会话"),
            )
        };
        assert!(first_is_bind, "第一次是绑定");
        assert!(second_is_migrate, "第二次基于已落盘的 bound=c_a 判定为迁移");
        let rt = state.inner.runtime.lock().await;
        let sessions = rt.as_ref().unwrap().sessions.lock().await;
        assert_eq!(
            sessions.get("feishu:oc_1").as_deref(),
            Some("c_b"),
            "后者胜"
        );
    }

    /// chat_id_of(fix round 1 Minor-1):复合键取 chat_id 段;无「:」
    /// 分隔时返回 None(调用方各自决定兜底/拒绝)。
    #[test]
    fn chat_id_of_splits_session_key() {
        assert_eq!(chat_id_of("feishu:oc_x"), Some("oc_x"));
        assert_eq!(chat_id_of("wecom:wr_1"), Some("wr_1"));
        assert_eq!(chat_id_of("no-separator"), None);
    }

    // ── Task 14(2026-08-22)卡片回调路由测试 ─────────────────────────
    //
    // dispatch_card_action 直接 await push_text(无 spawn),断言无需
    // wait_pushes 轮询。app_log 决议留痕走真实 ~/.kaya/logs(与
    // terminal_write.rs 既有测试同款,append-only、不含 secret)。

    fn tw_action(operator: &str, d: &str, open_chat_id: Option<&str>) -> CardAction {
        // 2026-09-06(授权卡 TTL):指纹必须带新鲜 iat,否则回调侧按
        // 「旧格式一律过期」拒批(生产签发侧 events_sink 已带 iat)。
        let now = chrono::Utc::now().timestamp();
        CardAction {
            operator_open_id: operator.into(),
            fingerprint: format!(
                r#"{{"t":"tw","tab":"tab9","agent":"kimi-code","pid":42,"d":"{d}","iat":{now}}}"#
            ),
            token: None,
            open_message_id: None,
            open_chat_id: open_chat_id.map(str::to_string),
        }
    }

    fn card_test_stores() -> (
        kaya_core::llm::control_grants::ControlGrantStore,
        kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
        kaya_core::pty::TerminalWriterStore,
    ) {
        (
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
            kaya_core::pty::TerminalWriterStore::new(),
        )
    }

    /// deny 路径(brief 必测):拒绝**不写 grant**、清 pending 去重标记
    /// (之后可重新发起请求)、确认消息文案为「🚫 已拒绝」。
    #[tokio::test]
    async fn card_deny_writes_no_grant_clears_pending_and_confirms_rejection() {
        let (grants, edit_grants, writers) = card_test_stores();
        // 预置 pending 去重标记(模拟授权请求已发出)。
        assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
            &writers,
            "tab9",
            "kimi-code",
            42
        ));
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });

        let resume = dispatch_card_action(
            tw_action("ou_alice", "deny", Some("oc_1")),
            &["ou_alice".to_string()],
            "zh-CN",
            Some("oc_fallback".into()),
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        assert!(resume.is_none(), "deny 不补回合(与桌面 respond 一致)");

        assert!(
            !kaya_core::llm::control_grants::is_granted(&grants, "tab9", "kimi-code", 42),
            "deny 绝不能写 grant"
        );
        assert!(
            kaya_core::pty::writer_store::mark_grant_request_pending(
                &writers,
                "tab9",
                "kimi-code",
                42
            ),
            "pending 必须已清(拒绝后 LLM 重试可立即重新发起请求)"
        );
        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, "oc_1", "open_chat_id 优先于 fallback");
        assert!(
            pushes[0]
                .1
                .starts_with("🚫 已拒绝:terminal_write kimi-code @ tab9"),
            "got {:?}",
            pushes[0].1
        );
    }

    /// allow 路径:写 grant、清 pending、确认消息「✅ 已批准」,
    /// 并返回补回合载荷(2026-08-23:批准后自动补 host turn)。
    #[tokio::test]
    async fn card_allow_writes_grant_and_confirms_approval() {
        let (grants, edit_grants, writers) = card_test_stores();
        assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
            &writers,
            "tab9",
            "kimi-code",
            42
        ));
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });

        let resume = dispatch_card_action(
            tw_action("ou_alice", "allow", Some("oc_1")),
            &["ou_alice".to_string()],
            "zh-CN",
            None,
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        assert!(
            kaya_core::llm::control_grants::is_granted(&grants, "tab9", "kimi-code", 42),
            "allow 必须写共享 grant store(桌面 terminal_write 工具随即放行)"
        );
        assert!(
            kaya_core::pty::writer_store::mark_grant_request_pending(
                &writers,
                "tab9",
                "kimi-code",
                42
            ),
            "pending 必须已清"
        );
        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert!(
            pushes[0]
                .1
                .starts_with("✅ 已批准:terminal_write kimi-code @ tab9"),
            "got {:?}",
            pushes[0].1
        );
        drop(pushes);
        // 补回合载荷:目标 chat = open_chat_id,sender = 操作者,
        // 文案指明授权已落定、请重试被暂停的写入。
        let resume = resume.expect("allow 必须返回补回合载荷");
        assert_eq!(resume.chat_id, "oc_1");
        assert_eq!(resume.sender, "ou_alice");
        assert!(resume.text.contains("tab9"), "got {:?}", resume.text);
        assert!(resume.text.contains("kimi-code"), "got {:?}", resume.text);
        assert!(resume.text.contains("重试"), "got {:?}", resume.text);
    }

    /// 非 allowlist 操作者:fail closed —— 不写 grant、不清 pending、
    /// 不回复(回复会向陌生人证实 bot 在线)。
    #[tokio::test]
    async fn card_action_from_non_allowlisted_operator_is_dropped_silently() {
        let (grants, edit_grants, writers) = card_test_stores();
        assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
            &writers,
            "tab9",
            "kimi-code",
            42
        ));
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });

        let resume = dispatch_card_action(
            tw_action("ou_evil", "allow", Some("oc_1")),
            &["ou_alice".to_string()],
            "zh-CN",
            None,
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        assert!(resume.is_none(), "陌生人的回调不得产生补回合载荷");

        assert!(!kaya_core::llm::control_grants::is_granted(
            &grants,
            "tab9",
            "kimi-code",
            42
        ));
        assert!(
            !kaya_core::pty::writer_store::mark_grant_request_pending(
                &writers,
                "tab9",
                "kimi-code",
                42
            ),
            "陌生人的回调不得触碰 pending(去重标记原样保留)"
        );
        assert!(transport.pushes.lock().is_empty(), "不得回复陌生人");
    }

    /// 无法解析的指纹:只丢弃,不写 grant、不回复(fail closed)。
    #[tokio::test]
    async fn card_action_with_unparseable_fingerprint_is_dropped() {
        let (grants, edit_grants, writers) = card_test_stores();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let mut action = tw_action("ou_alice", "allow", Some("oc_1"));
        action.fingerprint = r#"{"t":"evil","d":"allow"}"#.into();

        let resume = dispatch_card_action(
            action,
            &["ou_alice".to_string()],
            "zh-CN",
            None,
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        assert!(resume.is_none(), "无法解析的指纹不得产生补回合载荷");

        assert!(!kaya_core::llm::control_grants::is_granted(
            &grants,
            "tab9",
            "kimi-code",
            42
        ));
        assert!(transport.pushes.lock().is_empty());
    }

    /// open_chat_id 缺失时确认消息走 fallback(last_chat 的 chat 段),
    /// 补回合载荷同样落到 fallback chat。
    #[tokio::test]
    async fn card_confirmation_falls_back_to_last_chat() {
        let (grants, edit_grants, writers) = card_test_stores();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });

        let resume = dispatch_card_action(
            tw_action("ou_alice", "allow", None),
            &["ou_alice".to_string()],
            "zh-CN",
            Some("oc_last".into()),
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, "oc_last");
        drop(pushes);
        assert_eq!(
            resume.expect("allow 有目标必返回补回合载荷").chat_id,
            "oc_last"
        );
    }

    /// allow 但没有任何目标 chat(open_chat_id 缺失且无 fallback):
    /// grant 照写、确认跳过,但不返回补回合载荷 —— 用户下一条消息
    /// 自然吃到新授权。
    #[tokio::test]
    async fn card_allow_without_any_chat_target_writes_grant_but_no_resume() {
        let (grants, edit_grants, writers) = card_test_stores();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });

        let resume = dispatch_card_action(
            tw_action("ou_alice", "allow", None),
            &["ou_alice".to_string()],
            "zh-CN",
            None,
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        assert!(
            kaya_core::llm::control_grants::is_granted(&grants, "tab9", "kimi-code", 42),
            "无目标 chat 不影响 grant 写入"
        );
        assert!(resume.is_none(), "无目标 chat 时不补回合");
        assert!(transport.pushes.lock().is_empty());
    }

    /// open_chat_id 为空串时视同缺失(终评 T14):平台回调缺 chat 可能
    /// 给 "" 而不是缺字段,空串必须回退 fallback,而不是 push_text("")。
    #[tokio::test]
    async fn card_confirmation_empty_open_chat_id_falls_back() {
        let (grants, edit_grants, writers) = card_test_stores();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });

        let resume = dispatch_card_action(
            tw_action("ou_alice", "allow", Some("")),
            &["ou_alice".to_string()],
            "zh-CN",
            Some("oc_last".into()),
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert_eq!(
            pushes[0].0, "oc_last",
            "空串 open_chat_id 必须回退 fallback"
        );
        drop(pushes);
        assert_eq!(
            resume.expect("allow 有目标必返回补回合载荷").chat_id,
            "oc_last",
            "补回合同样回退 fallback"
        );
    }

    /// ce(config edit)allow 路径:批准键集写入共享 store、清 pending、
    /// 确认文案带 agent_config edit 摘要。
    #[tokio::test]
    async fn card_config_edit_allow_grants_keys_and_clears_pending() {
        let (grants, edit_grants, writers) = card_test_stores();
        assert!(
            kaya_core::llm::config_edit_grants::mark_edit_request_pending(
                &edit_grants,
                "conv1",
                "kimi-code"
            )
        );
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let action = CardAction {
            operator_open_id: "ou_alice".into(),
            fingerprint: format!(
                r#"{{"t":"ce","conv":"conv1","agent":"kimi-code","path":"/a/b.json","keys":["model","env"],"d":"allow","iat":{}}}"#,
                chrono::Utc::now().timestamp()
            ),
            token: None,
            open_message_id: None,
            open_chat_id: Some("oc_1".into()),
        };

        let resume = dispatch_card_action(
            action,
            &["ou_alice".to_string()],
            "zh-CN",
            None,
            &grants,
            &edit_grants,
            &writers,
            &(transport.clone() as Arc<dyn ChannelTransport>),
            &Arc::new(StdMutex::new(CardActionDedup::default())),
        )
        .await;

        assert!(kaya_core::llm::config_edit_grants::covers(
            &edit_grants,
            "conv1",
            "kimi-code",
            &["model".to_string(), "env".to_string()]
        ));
        assert!(
            kaya_core::llm::config_edit_grants::mark_edit_request_pending(
                &edit_grants,
                "conv1",
                "kimi-code"
            ),
            "pending 必须已清"
        );
        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert!(
            pushes[0]
                .1
                .starts_with("✅ 已批准:agent_config edit kimi-code"),
            "got {:?}",
            pushes[0].1
        );
        drop(pushes);
        let resume = resume.expect("ce allow 必须返回补回合载荷");
        assert_eq!(resume.chat_id, "oc_1");
        assert!(resume.text.contains("kimi-code"), "got {:?}", resume.text);
        assert!(
            resume.text.contains("model") && resume.text.contains("env"),
            "补回合文案应带批准键集,got {:?}",
            resume.text
        );
    }

    /// resume_eligible(2026-08-23 二审):目标 chat 解析出的 conversation
    /// 已有在途 turn 时跳过补回合(桌面 !llmStreaming 同义);无映射 / 无
    /// 在途 turn 则补。
    #[tokio::test]
    async fn resume_eligible_skips_when_turn_in_flight() {
        let (dir, sessions, abort_flags, _convs) = setup_dispatch_env().await;
        let resume = CardGrantResume {
            chat_id: "oc_1".into(),
            sender: "ou_alice".into(),
            text: "[host] 重试".into(),
            write_watch: None,
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };
        let kind = ChannelKind::Feishu;
        let key = session_key(kind, &resume.chat_id);

        // 1. 无会话映射 → 补。
        assert!(resume_eligible(&resume, &sessions, &abort_flags, kind).await);

        // 2. 映射存在但无在途 turn → 补。
        sessions.lock().await.put(&key, "conv1".into());
        assert!(resume_eligible(&resume, &sessions, &abort_flags, kind).await);

        // 3. 映射存在且有在途 turn(abort_flags 有条目,AbortFlagGuard
        //    存在期即回合进行中)→ 跳过。
        abort_flags
            .lock()
            .await
            .insert("conv1".into(), Arc::new(watch::channel(false).0));
        assert!(!resume_eligible(&resume, &sessions, &abort_flags, kind).await);

        let _ = dir;
    }

    /// 延迟补回合(2026-08-25):批准时正值在途 turn 收尾 → 不丢弃,
    /// 等 turn 结束(abort flag 移除)后应补。
    #[tokio::test]
    async fn deferred_resume_fires_after_in_flight_turn_ends() {
        let (dir, sessions, abort_flags, _convs) = setup_dispatch_env().await;
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let resume = CardGrantResume {
            chat_id: "oc_1".into(),
            sender: "ou_alice".into(),
            text: "[host] 重试".into(),
            write_watch: Some(("tab9".into(), std::time::Instant::now())),
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };
        let kind = ChannelKind::Feishu;
        sessions
            .lock()
            .await
            .put(&session_key(kind, &resume.chat_id), "conv1".into());
        abort_flags
            .lock()
            .await
            .insert("conv1".into(), Arc::new(watch::channel(false).0));

        let task = {
            let abort_flags = abort_flags.clone();
            tokio::spawn(async move {
                deferred_resume_should_fire(
                    &resume,
                    &sessions,
                    &abort_flags,
                    &writers,
                    kind,
                    Duration::from_secs(10),
                    watch::channel(false).1,
                )
                .await
            })
        };
        // 100ms 后在途 turn 结束(AbortFlagGuard 移除条目)。
        tokio::time::sleep(Duration::from_millis(100)).await;
        abort_flags.lock().await.remove("conv1");
        let verdict = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("turn 结束后应在轮询周期内判定补回合")
            .unwrap();
        assert_eq!(
            verdict,
            DeferredResumeVerdict::Fire,
            "在途 turn 结束且授权未被消费 → 必须补回合"
        );
        let _ = dir;
    }

    /// 消费检查:决议时刻之后该 tab 已有成功写入(在途 turn 自己吃到
    /// 了授权,二审假设成立的场景)→ 不补,避免重复写入。
    #[tokio::test]
    async fn deferred_resume_skipped_when_grant_consumed_by_in_flight_turn() {
        let (dir, sessions, abort_flags, _convs) = setup_dispatch_env().await;
        let writers = kaya_core::pty::TerminalWriterStore::new();
        writers.insert(
            "tab9".to_string(),
            kaya_core::pty::writer_store::WriterEntry {
                writer: std::sync::Arc::new(parking_lot::Mutex::new(
                    Box::new(Vec::<u8>::new()) as Box<dyn std::io::Write + Send>
                )),
                alive: std::sync::Arc::new(AtomicBool::new(true)),
                fg_fd: kaya_core::pty::writer_store::FgDetectFd::for_test(),
                domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let decided_at = std::time::Instant::now();
        let resume = CardGrantResume {
            chat_id: "oc_1".into(),
            sender: "ou_alice".into(),
            text: "[host] 重试".into(),
            write_watch: Some(("tab9".into(), decided_at)),
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };
        let kind = ChannelKind::Feishu;
        sessions
            .lock()
            .await
            .put(&session_key(kind, &resume.chat_id), "conv1".into());
        abort_flags
            .lock()
            .await
            .insert("conv1".into(), Arc::new(watch::channel(false).0));
        // 决议之后在途 turn 重试 terminal_write 成功(消费了授权)。
        kaya_core::pty::writer_store::record_write(&writers, "tab9");

        assert_eq!(
            deferred_resume_should_fire(
                &resume,
                &sessions,
                &abort_flags,
                &writers,
                kind,
                Duration::from_secs(10),
                watch::channel(false).1,
            )
            .await,
            DeferredResumeVerdict::DropConsumed,
            "授权已被在途 turn 消费 → 不得再补回合"
        );
        let _ = dir;
    }

    /// 兜底:在途 turn 超 max_wait 仍未结束 → 放弃补回合(grant 已在
    /// store,用户下一条消息自然吃到)。测试用小 max_wait 立即到期。
    #[tokio::test]
    async fn deferred_resume_gives_up_after_deadline() {
        let (dir, sessions, abort_flags, _convs) = setup_dispatch_env().await;
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let resume = CardGrantResume {
            chat_id: "oc_1".into(),
            sender: "ou_alice".into(),
            text: "[host] 重试".into(),
            write_watch: None,
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };
        let kind = ChannelKind::Feishu;
        sessions
            .lock()
            .await
            .put(&session_key(kind, &resume.chat_id), "conv1".into());
        abort_flags
            .lock()
            .await
            .insert("conv1".into(), Arc::new(watch::channel(false).0));

        assert_eq!(
            deferred_resume_should_fire(
                &resume,
                &sessions,
                &abort_flags,
                &writers,
                kind,
                Duration::from_millis(1),
                watch::channel(false).1,
            )
            .await,
            DeferredResumeVerdict::DropTimeout,
            "超 max_wait 必须放弃,不得无限等待"
        );
        let _ = dir;
    }

    /// 生命周期挂钩(review Fix 1):等待期间渠道 stop/restart
    /// (shutdown 触发)→ 放弃,已停止实例不得再外发消息。
    #[tokio::test]
    async fn deferred_resume_dropped_when_channel_stops() {
        let (dir, sessions, abort_flags, _convs) = setup_dispatch_env().await;
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let resume = CardGrantResume {
            chat_id: "oc_1".into(),
            sender: "ou_alice".into(),
            text: "[host] 重试".into(),
            write_watch: None,
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };
        let kind = ChannelKind::Feishu;
        sessions
            .lock()
            .await
            .put(&session_key(kind, &resume.chat_id), "conv1".into());
        abort_flags
            .lock()
            .await
            .insert("conv1".into(), Arc::new(watch::channel(false).0));

        // 1. stop 已在轮询前发出 → fast path 立即放弃。
        let (tx, rx) = watch::channel(true);
        assert_eq!(
            deferred_resume_should_fire(
                &resume,
                &sessions,
                &abort_flags,
                &writers,
                kind,
                Duration::from_secs(10),
                rx,
            )
            .await,
            DeferredResumeVerdict::DropStopped,
            "shutdown 已触发 → fast path 放弃"
        );
        drop(tx);

        // 2. 轮询中途 stop → select 分支放弃(不得等满 max_wait)。
        let (tx, rx) = watch::channel(false);
        let task = {
            let sessions = sessions.clone();
            let abort_flags = abort_flags.clone();
            tokio::spawn(async move {
                deferred_resume_should_fire(
                    &resume,
                    &sessions,
                    &abort_flags,
                    &writers,
                    kind,
                    Duration::from_secs(30),
                    rx,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(true);
        let verdict = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("shutdown 后应立即放弃,不得等满 max_wait")
            .unwrap();
        assert_eq!(verdict, DeferredResumeVerdict::DropStopped);
        let _ = dir;
    }

    /// 去重登记(review Fix 4):同 key 重复登记被拒;task 退出移除后
    /// 可再登记。key 粒度:TerminalWrite 带 tab,ConfigEdit 退化 chat 级。
    #[tokio::test]
    async fn deferred_resume_registration_dedups_until_removed() {
        let keys: Arc<Mutex<std::collections::HashSet<String>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));
        let tw_resume = CardGrantResume {
            chat_id: "oc_1".into(),
            sender: "ou_alice".into(),
            text: "[host] 重试".into(),
            write_watch: Some(("tab9".into(), std::time::Instant::now())),
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };
        let ce_resume = CardGrantResume {
            write_watch: None,
            ..tw_resume.clone()
        };
        let tw_key = deferred_resume_key(ChannelKind::Feishu, &tw_resume);
        let ce_key = deferred_resume_key(ChannelKind::Feishu, &ce_resume);
        assert_ne!(tw_key, ce_key, "tw 按 (chat, tab) 粒度,ce 退化 chat 级");
        // 不同 tab 的 key 互不阻塞(review Fix 2)。
        let other_tab = CardGrantResume {
            write_watch: Some(("tab10".into(), std::time::Instant::now())),
            ..tw_resume.clone()
        };
        let other_key = deferred_resume_key(ChannelKind::Feishu, &other_tab);
        assert_ne!(tw_key, other_key);

        assert!(try_register_deferred_resume(&keys, &tw_key).await);
        assert!(
            !try_register_deferred_resume(&keys, &tw_key).await,
            "同 key 已有等待中的 task → 不再 spawn"
        );
        assert!(
            try_register_deferred_resume(&keys, &other_key).await,
            "不同 tab 的批准不得被去重吞掉"
        );
        keys.lock().await.remove(&tw_key);
        assert!(
            try_register_deferred_resume(&keys, &tw_key).await,
            "task 退出移除 key 后可再登记"
        );
    }

    /// 终评 C-1(2026-09-20):Slack 卡片批准的补回合全链路走 slack
    /// 键 —— deferred key / resume_eligible 读 `slack:` 前缀,合成
    /// host 消息 dispatch 后会话映射与镜像目标都落 `slack:<channel>`,
    /// 绝不动 `feishu:` 键。此前 dispatch 链路六处硬编码
    /// ChannelKind::Feishu,Slack 批准会新建零上下文的 `feishu:` 会话
    /// 并污染 sessions.json 与镜像 last_chat;本测试锁死回归。
    #[tokio::test]
    async fn slack_grant_resume_uses_slack_kind_end_to_end() {
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        let app = tauri::test::mock_app();
        let state = ChannelState::new();
        let resume = CardGrantResume {
            chat_id: "C0123".into(),
            sender: "U0123".into(),
            text: "[host] 重试".into(),
            write_watch: None,
            remote_grant_id: None,
            expected_conversation_id: None,
            remote_target_pin: None,
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };

        // 1. 键形与在途判定都走 slack 键。
        assert_eq!(
            session_key(ChannelKind::Slack, &resume.chat_id),
            "slack:C0123"
        );
        assert!(
            deferred_resume_key(ChannelKind::Slack, &resume).starts_with("slack:"),
            "deferred 去重 key 必须是 slack 前缀"
        );
        sessions.lock().await.put(
            &session_key(ChannelKind::Slack, &resume.chat_id),
            "conv1".into(),
        );
        abort_flags
            .lock()
            .await
            .insert("conv1".into(), Arc::new(watch::channel(false).0));
        assert!(
            !resume_eligible(&resume, &sessions, &abort_flags, ChannelKind::Slack).await,
            "slack 键下有在途 turn → 不得补(在途判定不再恒真)"
        );
        abort_flags.lock().await.remove("conv1");
        assert!(
            resume_eligible(&resume, &sessions, &abort_flags, ChannelKind::Slack).await,
            "在途结束后 slack 键放行"
        );

        // 2. dispatch:kind 随行传递 → 合成 host 消息的 kind 是 Slack,
        //    映射 / 镜像目标落 `slack:C0123`,`feishu:C0123` 零条目。
        dispatch_grant_resume(
            ChannelKind::Slack,
            "zh-CN",
            resume.clone(),
            &["U0123".to_string()],
            app.handle(),
            &state,
            sessions.clone(),
            conversations.clone(),
            Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags.clone(),
            cfg,
            counting_factory(calls.clone()),
            Arc::new(NullTransport),
            ResumeRevocationCtx::new_live(),
        )
        .await;
        assert_eq!(
            state.mirror_chat_key().as_deref(),
            Some("slack:C0123"),
            "准入通过的合成 host 消息应把镜像目标指向 slack chat"
        );
        assert!(
            sessions
                .lock()
                .await
                .get(&session_key(ChannelKind::Slack, &resume.chat_id))
                .is_some(),
            "slack 键会话映射必须存在"
        );
        assert!(
            sessions
                .lock()
                .await
                .get(&session_key(ChannelKind::Feishu, &resume.chat_id))
                .is_none(),
            "Slack 批准绝不得在 feishu 键下新建会话"
        );
        // handle_inbound 是 fire-and-forget:轮询等 turn 走到 client
        // 构建,证明补回合真的进了 slack 会话的 agent loop。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for slack grant-resume turn to reach client factory"
            );
            if calls.load(std::sync::atomic::Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// review Fix 2(2026-08-22):镜像通知与卡片确认文案按渠道 locale
    /// 快照出 zh/en —— 纯函数层锁定双语映射。
    #[test]
    fn notice_and_confirm_texts_are_locale_aware() {
        assert_eq!(card_confirm_text("zh-CN", true), "✅ 已批准");
        assert_eq!(card_confirm_text("zh-CN", false), "🚫 已拒绝");
        assert_eq!(card_confirm_text("en", true), "✅ Approved");
        assert_eq!(card_confirm_text("en", false), "🚫 Denied");
        assert_eq!(
            mirror_notice_text("zh-CN", &Migration::Migrate, false),
            "kaya 已开启新会话,后续消息进入新上下文。"
        );
        assert_eq!(
            mirror_notice_text("zh-CN", &Migration::Bind, false),
            "kaya 桌面会话已镜像到本聊天。"
        );
        assert_eq!(
            mirror_notice_text("en", &Migration::Migrate, false),
            "kaya started a new session; subsequent messages continue in the new context."
        );
        assert_eq!(
            mirror_notice_text("en", &Migration::Bind, false),
            "kaya desktop session is now mirrored to this chat."
        );
    }

    // ── Task 16(2026-08-22 P3)主动通知测试 ────────────────────────────

    /// 冷却矩阵(brief Step 1):首次放行;同 (tab, kind) 窗口内拦截;
    /// 异 kind / 异 tab 各自独立放行;过窗放行。
    #[test]
    fn notify_cooldown_per_tab_and_kind() {
        let mut cd = NotifyCooldown::default();
        let now = std::time::Instant::now();
        assert!(cd.should_fire("tab1", "waiting", now)); // 首次放行
        assert!(!cd.should_fire("tab1", "waiting", now + Duration::from_secs(30))); // 60s 内拦截
        assert!(cd.should_fire("tab1", "idle", now + Duration::from_secs(30))); // 异 kind 放行
        assert!(cd.should_fire("tab2", "waiting", now + Duration::from_secs(30))); // 异 tab 放行
        assert!(cd.should_fire("tab1", "waiting", now + Duration::from_secs(61)));
        // 过窗放行
    }

    /// 各 kind 冷却窗口:waiting 60s / idle 300s / 上线、退出 30s。
    #[test]
    fn notify_cooldown_windows_by_kind() {
        let now = std::time::Instant::now();
        let mut cd = NotifyCooldown::default();
        assert!(cd.should_fire("t", "idle", now));
        assert!(!cd.should_fire("t", "idle", now + Duration::from_secs(200)));
        assert!(cd.should_fire("t", "idle", now + Duration::from_secs(301)));
        let mut cd = NotifyCooldown::default();
        assert!(cd.should_fire("t", "agent_exited", now));
        assert!(!cd.should_fire("t", "agent_exited", now + Duration::from_secs(20)));
        assert!(cd.should_fire("t", "agent_exited", now + Duration::from_secs(31)));
    }

    /// 双语文案(brief Step 1):zh/en 均含 tab 标识;busy 不通知。
    #[test]
    fn notify_text_bilingual() {
        assert!(notify_text("zh-CN", "waiting", "kimi", "kimi-code", "").contains("kimi"));
        assert!(notify_text("en", "idle", "kimi", "kimi-code", "").contains("kimi"));
        assert_eq!(notify_text("zh-CN", "busy", "t", "a", ""), ""); // busy 不通知
    }

    /// 文案细节:四种通知 kind 的 zh/en 关键短语;resolved 与未知 kind
    /// fail closed;excerpt 非空追加引用行;locale 其余值兜底中文。
    #[test]
    fn notify_text_kind_matrix_and_excerpt() {
        assert!(notify_text("zh-CN", "waiting", "t1", "kimi", "").contains("在等你输入"));
        assert!(notify_text("zh-CN", "idle", "t1", "kimi", "").contains("画面空闲"));
        assert!(notify_text("zh-CN", "agent_appeared", "t1", "kimi", "").contains("已上线"));
        assert!(notify_text("zh-CN", "agent_exited", "t1", "kimi", "").contains("已退出"));
        assert!(
            notify_text("en-US", "waiting", "t1", "kimi", "").contains("waiting for your input")
        );
        assert!(notify_text("en", "agent_exited", "t1", "kimi", "").contains("exited"));
        assert_eq!(notify_text("zh-CN", "resolved", "t1", "kimi", ""), "");
        assert_eq!(notify_text("en", "weird_kind", "t1", "kimi", ""), "");
        // 其余 locale 值兜底中文(与 parse_locale 的 ZhCn 兜底语义一致)。
        assert!(notify_text("fr-FR", "idle", "t1", "kimi", "").contains("画面空闲"));
        // excerpt 追加一行引用(已过 watcher 侧 scrub)。
        let with_excerpt = notify_text("zh-CN", "waiting", "t1", "kimi", "1. Allow");
        assert!(
            with_excerpt.contains("\n> 1. Allow"),
            "got {with_excerpt:?}"
        );
    }

    fn notify_view(kind: &str, tab: &str) -> TuiInteractionPayloadView {
        TuiInteractionPayloadView {
            kind: kind.into(),
            tab_id: tab.into(),
            agent_id: "kimi-code".into(),
            excerpt: String::new(),
        }
    }

    #[tokio::test]
    async fn agy_local_only_skips_im_presence_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;
        for kind in ["agent_appeared", "agent_exited"] {
            let mut event = notify_view(kind, "tab9");
            event.agent_id = kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID.into();
            state.notify_interaction(&event).await;
        }
        // 同 pane、同 kind 的旧协作实例仍通知；本机 AGY 不能消耗冷却位。
        state
            .notify_interaction(&notify_view("agent_exited", "tab9"))
            .await;
        wait_pushes(&transport, 1).await;
        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert!(pushes[0].1.contains("kimi-code"));
    }

    /// 端到端正路径:镜像开 + 运行中 + 已知 chat → waiting 事件推一条
    /// 中文通知到镜像 chat;窗口内第二个同 (tab, kind) 事件被冷却吞掉;
    /// 异 kind(idle)不受同 tab waiting 冷却影响。
    #[tokio::test]
    async fn notify_interaction_pushes_and_cools_down() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;

        // push 是 spawn 即发即弃(不占 watcher 轮询节奏),断言前等它落地。
        state
            .notify_interaction(&notify_view("waiting", "tab9"))
            .await;
        wait_pushes(&transport, 1).await;
        {
            let pushes = transport.pushes.lock();
            assert_eq!(pushes[0].0, "oc_1");
            assert!(pushes[0].1.contains("在等你输入"), "got {:?}", pushes[0].1);
        }
        // 同 (tab, kind) 窗口内拦截。
        state
            .notify_interaction(&notify_view("waiting", "tab9"))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(transport.pushes.lock().len(), 1, "冷却窗口内不得重复推送");
        // 异 kind 放行。
        state.notify_interaction(&notify_view("idle", "tab9")).await;
        wait_pushes(&transport, 2).await;
        assert!(transport.pushes.lock()[1].1.contains("画面空闲"));
    }

    /// 负路径:busy / resolved 不通知;镜像关不通知;locale=en 出英文。
    #[tokio::test]
    async fn notify_interaction_filters_kind_mirror_and_locale() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            Some("feishu:oc_1"),
            transport.clone(),
        )
        .await;

        // busy / resolved 不通知(kind 过滤)。
        state.notify_interaction(&notify_view("busy", "tab9")).await;
        state
            .notify_interaction(&notify_view("resolved", "tab9"))
            .await;
        assert!(transport.pushes.lock().is_empty());

        // 镜像关 → 绝不外推(镜像是全项目唯一「对话内容出本机」路径)。
        state.set_mirror_enabled_for_test(false);
        state
            .notify_interaction(&notify_view("waiting", "tab9"))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(transport.pushes.lock().is_empty(), "镜像关时绝不通知");
        state.set_mirror_enabled_for_test(true);

        // locale=en → 英文文案(改 runtime 快照模拟英文渠道)。
        state.inner.runtime.lock().await.as_mut().unwrap().locale = "en".into();
        state
            .notify_interaction(&notify_view("agent_exited", "tab9"))
            .await;
        wait_pushes(&transport, 1).await;
        let pushes = transport.pushes.lock();
        assert_eq!(pushes.len(), 1);
        assert!(pushes[0].1.contains("exited"), "got {:?}", pushes[0].1);
    }

    // ─── 2026-08-28 interaction host 注入测试 ─────────────────────────
    //
    // watcher waiting/idle 事件 → 合成 host 消息注入活跃 IM 会话
    // (try_inject_interaction)。覆盖:有绑定会话+无在途回合 → 注入;
    // 有在途回合 → 延迟补;无绑定会话 / 桌面镜像 conv / coding 总闸关 →
    // 不注入维持 push;冷却 + 指纹去重;Resolved 语义(等待中菜单解除
    // 不补)。

    use kaya_core::llm::types::FinishReason;

    /// 有限脚本假 client(注入测试):按队列依次返回预设事件流,让注入的
    /// host 回合跑完一个完整 turn(HangingClient 永不产出,无法断言
    /// 「回合真的跑了」)。calls 记录 stream_chat 调用次数 —— 「未注入」
    /// 的负路径断言靠它保持 0。
    struct ScriptedClient {
        responses: StdMutex<std::collections::VecDeque<Vec<StreamEvent>>>,
        calls: Arc<AtomicUsize>,
    }

    impl ScriptedClient {
        fn factory(responses: Vec<Vec<StreamEvent>>) -> (ClientFactory, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let client = Arc::new(Self {
                responses: StdMutex::new(responses.into()),
                calls: calls.clone(),
            });
            // 显式标注参数类型(HRTB 推导,同 scripted_factory/counting_factory)。
            let factory: ClientFactory =
                Arc::new(move |_cfg: &TurnConfig| client.clone() as Arc<dyn LLMClient>);
            (factory, calls)
        }
    }

    #[async_trait]
    impl LLMClient for ScriptedClient {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
        {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let events = self
                .responses
                .lock()
                .pop_front()
                .expect("ScriptedClient 脚本耗尽:注入了计划外的回合");
            Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
        }
    }

    /// 注入测试 transport:push_text 与 send_update 都记录(注入的回合
    /// 出站走 send_update,回退路径走 push_text,两侧都要能断言)。
    #[derive(Default)]
    struct InjectTransport {
        pushes: StdMutex<Vec<(String, String)>>,
        updates: StdMutex<Vec<(String, TaggedUpdate)>>,
    }

    #[async_trait]
    impl ChannelTransport for InjectTransport {
        async fn send_update(&self, chat_id: &str, update: &TaggedUpdate) -> Result<(), String> {
            self.updates
                .lock()
                .push((chat_id.to_string(), update.clone()));
            Ok(())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .push((chat_id.to_string(), text.to_string()));
            Ok(())
        }
    }

    impl InjectTransport {
        fn finish_count(&self) -> usize {
            self.updates
                .lock()
                .iter()
                .filter(|(_, t)| matches!(t.update, OutboundUpdate::Finish(_)))
                .count()
        }
    }

    /// 构造带注入能力的 runtime(与 state_with_runtime 同形,inject ctx
    /// 用调用方给的 scripted client):返回 conversations 供断言 host
    /// 消息落盘。last_chat 恒为 "feishu:oc_1"。
    async fn state_with_inject_runtime(
        dir: &tempfile::TempDir,
        bound: Option<(&str, &str)>,
        transport: Arc<dyn ChannelTransport>,
        clients: ClientFactory,
    ) -> (
        ChannelState,
        kaya_core::llm::conversation::ConversationStore,
    ) {
        let state = ChannelState::new();
        state.set_mirror_enabled_for_test(true);
        let mut map = SessionMap::load(dir.path().join("sessions.json")).await;
        if let Some((k, v)) = bound {
            map.put(k, v.to_string());
        }
        let conversations = kaya_core::llm::conversation::ConversationStore::new_persistent(
            dir.path().join("convs"),
        )
        .await;
        let (shutdown, shutdown_rx) = watch::channel(false);
        *state.inner.last_chat.lock() = Some("feishu:oc_1".to_string());
        *state.inner.runtime.lock().await = Some(RuntimeHandle {
            kind: "feishu".into(),
            session_revocation_gate: Arc::new(StdMutex::new(shutdown)),
            shutdown_rx,
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            abort_flags: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(map)),
            mirror_convs: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            transport,
            locale: "zh-CN".into(),
            inject: InteractionInjectCtx {
                conversations: conversations.clone(),
                dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
                cfg: dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned()),
                clients,
            },
            interaction_inject_fp: Arc::new(StdMutex::new(HashMap::new())),
            interaction_deferred: Arc::new(Mutex::new(std::collections::HashSet::new())),
            pending_notify: Arc::new(StdMutex::new(HashMap::new())),
            turn_serializer: Arc::new(ConvSerialize::default()),
            liveness: None,
            remote_pending: Arc::new(StdMutex::new(HashMap::new())),
            remote_card_epochs: Arc::new(StdMutex::new(HashMap::new())),
            early_resolved_cards: Arc::new(StdMutex::new(HashMap::new())),
            join: tokio::spawn(async {}),
        });
        (state, conversations)
    }

    /// 带画面摘要的事件视图(notify_view 的 excerpt 恒空,注入测试需要
    /// 指纹区分内容)。
    fn inject_view(kind: &str, tab: &str, excerpt: &str) -> TuiInteractionPayloadView {
        TuiInteractionPayloadView {
            kind: kind.into(),
            tab_id: tab.into(),
            agent_id: "kimi-code".into(),
            excerpt: excerpt.into(),
        }
    }

    fn scripted_answer(answer: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta {
                message_id: "m1".into(),
                delta: answer.into(),
            },
            StreamEvent::Finish {
                message_id: "m1".into(),
                finish_reason: FinishReason::Stop,
                usage: None,
            },
        ]
    }

    /// 等第 `want` 个出站 Finish(轮询替代 sleep 定时,同 wait_pushes)。
    async fn wait_finishes(transport: &InjectTransport, want: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {want} Finish update(s); got {:?}",
                transport.updates.lock()
            );
            if transport.finish_count() >= want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 给绑定 conv 登记一个在途回合的 abort flag(模拟在途回合;
    /// AbortFlagGuard 在回合结束时移除条目,测试手动 remove 即「回合
    /// 结束」)。返回 flag 表的克隆供移除。
    async fn mark_turn_in_flight(state: &ChannelState, conv: &str) -> AbortFlags {
        let abort_flags = state
            .inner
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .abort_flags
            .clone();
        abort_flags
            .lock()
            .await
            .insert(conv.to_string(), Arc::new(watch::channel(false).0));
        abort_flags
    }

    /// 正路径:有绑定会话 + coding 开 + 无在途回合 → 合成 host 消息起一
    /// 轮 turn(Finish 到达),**不再 push**;host 文本落盘含 [host]
    /// 身份、tab/agent 标识与「自动报告」时间戳。
    #[tokio::test]
    async fn inject_waiting_runs_host_turn_instead_of_push() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, _calls) = ScriptedClient::factory(vec![scripted_answer("收到,我来转达")]);
        let (state, conversations) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);

        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        wait_finishes(&transport, 1).await;

        assert!(
            transport.pushes.lock().is_empty(),
            "已注入的事件不得再 push(双倍打扰): {:?}",
            transport.pushes.lock()
        );
        let msgs = conversations.messages("c_1").await;
        let host = msgs
            .iter()
            .find(|m| matches!(m.role, kaya_core::llm::types::Role::User))
            .expect("host 消息应落盘为 user role");
        for needle in ["[host]", "kaya 自动报告", "tab9", "kimi-code", "1. Allow"] {
            assert!(
                host.content.contains(needle),
                "host 文本缺 {needle}: {:?}",
                host.content
            );
        }
    }

    /// 延迟路径:目标 conv 有在途回合 → 立即不注入不 push,登记延迟;
    /// 在途回合结束(abort flag 移除)后补注入。
    #[tokio::test]
    async fn inject_defers_while_turn_in_flight_then_fires() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) = ScriptedClient::factory(vec![scripted_answer("补报")]);
        let (state, _convs) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        let abort_flags = mark_turn_in_flight(&state, "c_1").await;

        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        // 在途期间:不起回合、不 push;延迟登记已挂。
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "在途回合期间不得注入"
        );
        assert!(
            transport.pushes.lock().is_empty(),
            "已登记延迟的事件不得再 push"
        );
        {
            let rt = state.inner.runtime.lock().await;
            assert_eq!(
                rt.as_ref().unwrap().interaction_deferred.lock().await.len(),
                1,
                "在途期间应登记一条延迟注入"
            );
        }

        // 在途回合结束 → 延迟判定 Fire → 补注入。
        abort_flags.lock().await.remove("c_1");
        wait_finishes(&transport, 1).await;
        assert!(transport.pushes.lock().is_empty());
    }

    /// 回退路径①:无绑定会话(sessions 无该 chat 映射)→ 不注入,维持
    /// 原 push 行为。
    #[tokio::test]
    async fn inject_falls_back_to_push_without_bound_session() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) = ScriptedClient::factory(vec![scripted_answer("不应到达")]);
        let (state, _convs) =
            state_with_inject_runtime(&dir, None, transport.clone(), factory).await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);

        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while transport.pushes.lock().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "无绑定会话应回退 push"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(transport.pushes.lock()[0].1.contains("在等你输入"));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "无绑定会话不得起回合"
        );
        assert_eq!(transport.finish_count(), 0);
    }

    /// 回退路径②(2026-10-07 降噪 ② 改语义):绑定 conv 是桌面托管的
    /// 镜像 conv(mirror_convs)→ 不注入(桌面 coding host 回合链路负责
    /// 感知,两边各起一回合会 signal-prev 互踢),也**不再立即 push**
    /// —— 登记 NOTIFY_DEFER 延迟通知(pending_notify),等桌面 host
    /// 回合镜像消费;真正的不漏由延迟任务兜底(见
    /// deferred_notify_fires_after_window_when_not_consumed)。
    #[tokio::test]
    async fn inject_falls_back_to_deferred_push_for_mirror_owned_conv() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) = ScriptedClient::factory(vec![scripted_answer("不应到达")]);
        let (state, _convs) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        // 登记为桌面镜像 conv(桌面 turn 经 mirror_on_turn_start 登记)。
        state
            .inner
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .mirror_convs
            .lock()
            .insert("c_1".to_string());

        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        // 不立即 push(延迟窗口内),但 pending 已登记。
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            transport.pushes.lock().is_empty(),
            "镜像 conv 通知应延迟待发,不得立即 push: {:?}",
            transport.pushes.lock()
        );
        {
            let rt = state.inner.runtime.lock().await;
            let pending = rt.as_ref().unwrap().pending_notify.lock();
            assert!(
                pending.get("tab9").is_some_and(|p| p.kind == "waiting"),
                "镜像 conv 事件必须登记延迟通知: {:?}",
                pending.keys().collect::<Vec<_>>()
            );
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "镜像 conv 不得注入"
        );
        // 收尾:消费掉 pending,防延迟任务在测试结束后才 fire(噪音)。
        assert!(state.consume_pending_notify("tab9", "waiting").await);
    }

    /// 降噪 ②:延迟通知到点未被消费 → 补发(前端没起 host 回合时的
    /// 不漏兜底;测试注入小 defer,不等真实 5s)。
    #[tokio::test]
    async fn deferred_notify_fires_after_window_when_not_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, Some("feishu:oc_1"), transport.clone()).await;
        let pending = {
            let rt = state.inner.runtime.lock().await;
            rt.as_ref().unwrap().pending_notify.clone()
        };
        schedule_deferred_notify(
            pending,
            transport.clone(),
            "feishu".into(),
            "tab1".into(),
            "waiting".into(),
            "oc_1".into(),
            "⏳ kimi-code 在等你输入".into(),
            Duration::from_millis(30),
        );
        // 窗口内不得 push。
        assert!(transport.pushes.lock().is_empty());
        // 到点补发。
        wait_pushes(&transport, 1).await;
        assert_eq!(transport.pushes.lock()[0].0, "oc_1");
    }

    /// 降噪 ②:consume_pending_notify 取消待发通知(host 回合镜像到达
    /// → 不再双发);kind 不匹配不消费(waiting 回合不吃 idle 通知);
    /// 无 pending no-op。
    #[tokio::test]
    async fn consume_pending_notify_cancels_deferred_push() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, Some("feishu:oc_1"), transport.clone()).await;
        let pending = {
            let rt = state.inner.runtime.lock().await;
            rt.as_ref().unwrap().pending_notify.clone()
        };

        // kind 不匹配 → 不消费,通知到点照发。
        schedule_deferred_notify(
            pending.clone(),
            transport.clone(),
            "feishu".into(),
            "tab1".into(),
            "idle".into(),
            "oc_1".into(),
            "空闲".into(),
            Duration::from_millis(30),
        );
        assert!(!state.consume_pending_notify("tab1", "waiting").await);
        wait_pushes(&transport, 1).await;

        // kind 匹配 → 取消,零出站。
        schedule_deferred_notify(
            pending,
            transport.clone(),
            "feishu".into(),
            "tab2".into(),
            "waiting".into(),
            "oc_1".into(),
            "等待".into(),
            Duration::from_millis(30),
        );
        assert!(state.consume_pending_notify("tab2", "waiting").await);
        // 无 pending → no-op。
        assert!(!state.consume_pending_notify("tab2", "waiting").await);
        assert!(!state.consume_pending_notify("tab-none", "idle").await);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            transport.pushes.lock().len(),
            1,
            "被消费的延迟通知不得再 push: {:?}",
            transport.pushes.lock()
        );
    }

    /// 降噪 ②:stop_handle 清掉待发延迟通知(实例已停不外发)。
    #[tokio::test]
    async fn stop_handle_clears_pending_notify() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, Some("feishu:oc_1"), transport.clone()).await;
        let pending = {
            let rt = state.inner.runtime.lock().await;
            rt.as_ref().unwrap().pending_notify.clone()
        };
        schedule_deferred_notify(
            pending.clone(),
            transport.clone(),
            "feishu".into(),
            "tab1".into(),
            "waiting".into(),
            "oc_1".into(),
            "等待".into(),
            Duration::from_millis(30),
        );
        assert_eq!(pending.lock().len(), 1);

        assert!(stop_inner(&state.inner).await);
        assert!(pending.lock().is_empty(), "stop 必须清掉待发延迟通知");
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            transport.pushes.lock().is_empty(),
            "stop 后延迟通知不得外发: {:?}",
            transport.pushes.lock()
        );
    }

    /// 回退路径③:coding 模式共享总闸关 → 不注入,维持 push(与桌面
    /// codingMode.ts 判闸对齐)。
    #[tokio::test]
    async fn inject_skipped_when_coding_mode_off_keeps_push() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) = ScriptedClient::factory(vec![scripted_answer("不应到达")]);
        let (state, _convs) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        // coding_mode 默认 false(derive Default,fail closed)。

        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while transport.pushes.lock().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "coding 关应回退 push"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "coding 关不得注入"
        );
    }

    /// 去重:同一 (chat, tab, 事件指纹) 不重复注入 —— 窗口内靠冷却,
    /// 冷却过期后同指纹靠指纹表;resolved 清指纹后相同事件可再报。
    #[tokio::test]
    async fn inject_dedups_by_cooldown_and_fingerprint_until_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) =
            ScriptedClient::factory(vec![scripted_answer("第一次"), scripted_answer("第二次")]);
        let (state, _convs) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);

        // 第一次:注入。
        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        wait_finishes(&transport, 1).await;

        // 窗口内同事件:冷却吞掉(不注入也不 push)。
        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(transport.finish_count(), 1, "冷却窗口内不得重复注入");
        assert!(transport.pushes.lock().is_empty());

        // 冷却过期(测试直接清表)后同指纹:指纹去重吞掉(事件 LLM 已
        // 知晓,再 push 也是双倍打扰)。
        state.inner.notify_cooldown.lock().last.clear();
        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(transport.finish_count(), 1, "同指纹不得重复注入");
        assert!(transport.pushes.lock().is_empty(), "去重命中不得落回 push");

        // resolved(菜单解除)→ 指纹清除;相同事件再次到达可再报
        // (状态作废后重新进入 waiting 是新决策点)。
        state
            .notify_interaction(&inject_view("resolved", "tab9", ""))
            .await;
        state.inner.notify_cooldown.lock().last.clear();
        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        wait_finishes(&transport, 2).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(transport.pushes.lock().is_empty());
    }

    /// Resolved 语义(延迟路径):登记延迟后、在途回合结束前菜单已解除
    /// (resolved 清掉指纹)→ 延迟判定 DropResolved,不补。
    #[tokio::test]
    async fn inject_deferred_dropped_when_resolved_while_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) = ScriptedClient::factory(vec![scripted_answer("不应到达")]);
        let (state, _convs) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        let abort_flags = mark_turn_in_flight(&state, "c_1").await;

        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        // 菜单解除 → 指纹清除(notify 入口,resolved 自身不通知不注入)。
        state
            .notify_interaction(&inject_view("resolved", "tab9", ""))
            .await;
        // 在途回合结束 → 延迟判定发现指纹已清 → 放弃,不补回合。
        abort_flags.lock().await.remove("c_1");
        tokio::time::sleep(Duration::from_millis(1200)).await; // > 2 个轮询 tick
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "菜单已解除不得补注入"
        );
        assert_eq!(transport.finish_count(), 0);
        assert!(transport.pushes.lock().is_empty());
        // 放弃后延迟登记已移除(同 (chat, tab) 将来可再登记)。
        let rt = state.inner.runtime.lock().await;
        assert!(rt
            .as_ref()
            .unwrap()
            .interaction_deferred
            .lock()
            .await
            .is_empty());
    }

    // ─── 2026-08-28 review 补测:deferred 判定三分支 / 指纹清理两路径 /
    // Important-1 更新事件不被吞 ─────────────────────────────────────

    /// should_fire 直测用的指纹表(单条目)。
    fn fp_table_with(
        chat_key: &str,
        tab: &str,
        fp: &str,
    ) -> Arc<StdMutex<HashMap<(String, String), String>>> {
        Arc::new(StdMutex::new(HashMap::from([(
            (chat_key.to_string(), tab.to_string()),
            fp.to_string(),
        )])))
    }

    /// DropStopped(review Minor-6,对齐 deferred resume 既有覆盖):
    /// fast path(spawn 前已 stop)与轮询中途 stop 两形态都立即放弃。
    #[tokio::test]
    async fn deferred_interaction_dropped_when_channel_stops() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        sessions.lock().await.put("feishu:oc_1", "c_1".into());
        let abort_flags: AbortFlags = Arc::new(Mutex::new(HashMap::new()));
        abort_flags
            .lock()
            .await
            .insert("c_1".into(), Arc::new(watch::channel(false).0));
        let fps = fp_table_with("feishu:oc_1", "tab9", "fp1");

        // 1. stop 已在轮询前发出 → fast path 立即放弃。
        let (_tx, rx) = watch::channel(true);
        let (verdict, conv) = deferred_interaction_should_fire(
            &sessions,
            &abort_flags,
            &fps,
            "feishu:oc_1",
            "tab9",
            "fp1",
            Duration::from_secs(10),
            rx,
        )
        .await;
        assert_eq!(verdict, DeferredInteractVerdict::DropStopped);
        assert!(conv.is_none());

        // 2. 轮询中途 stop → select 分支放弃(不得等满 max_wait)。
        let (tx, rx) = watch::channel(false);
        let task = {
            let sessions = sessions.clone();
            let abort_flags = abort_flags.clone();
            let fps = fps.clone();
            tokio::spawn(async move {
                deferred_interaction_should_fire(
                    &sessions,
                    &abort_flags,
                    &fps,
                    "feishu:oc_1",
                    "tab9",
                    "fp1",
                    Duration::from_secs(30),
                    rx,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(true);
        let (verdict, _) = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("shutdown 后应立即放弃,不得等满 max_wait")
            .unwrap();
        assert_eq!(verdict, DeferredInteractVerdict::DropStopped);
    }

    /// DropTimeout(review Minor-6):在途回合超 max_wait 仍未结束 → 放弃
    /// (事件已过期)。测试用小 max_wait 立即到期。
    #[tokio::test]
    async fn deferred_interaction_gives_up_after_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        sessions.lock().await.put("feishu:oc_1", "c_1".into());
        let abort_flags: AbortFlags = Arc::new(Mutex::new(HashMap::new()));
        abort_flags
            .lock()
            .await
            .insert("c_1".into(), Arc::new(watch::channel(false).0));
        let fps = fp_table_with("feishu:oc_1", "tab9", "fp1");

        let (verdict, conv) = deferred_interaction_should_fire(
            &sessions,
            &abort_flags,
            &fps,
            "feishu:oc_1",
            "tab9",
            "fp1",
            Duration::from_millis(1),
            watch::channel(false).1,
        )
        .await;
        assert_eq!(
            verdict,
            DeferredInteractVerdict::DropTimeout,
            "超 max_wait 必须放弃,不得无限等待"
        );
        assert!(conv.is_none());
    }

    /// DropUnbound(review Minor-6):等待期间会话绑定丢失(sessions 无该
    /// chat 映射)→ 首个 tick 即放弃。
    #[tokio::test]
    async fn deferred_interaction_dropped_when_session_unbound() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(Mutex::new(
            SessionMap::load(dir.path().join("sessions.json")).await,
        ));
        // 不 put 任何绑定。
        let abort_flags: AbortFlags = Arc::new(Mutex::new(HashMap::new()));
        let fps = fp_table_with("feishu:oc_1", "tab9", "fp1");

        let (verdict, conv) = deferred_interaction_should_fire(
            &sessions,
            &abort_flags,
            &fps,
            "feishu:oc_1",
            "tab9",
            "fp1",
            Duration::from_secs(10),
            watch::channel(false).1,
        )
        .await;
        assert_eq!(verdict, DeferredInteractVerdict::DropUnbound);
        assert!(conv.is_none());
    }

    /// 指纹清理两路径(review Minor-6):busy(画面转忙)与 agent_exited
    /// (agent 退出)到达 → 按 tab 清指纹,相同事件(冷却清掉后)可再报。
    #[tokio::test]
    async fn inject_fingerprint_cleared_by_busy_and_agent_exited() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        let (factory, calls) = ScriptedClient::factory(vec![
            scripted_answer("第一次"),
            scripted_answer("第二次"),
            scripted_answer("第三次"),
        ]);
        let (state, _convs) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        let view = inject_view("waiting", "tab9", "1. Allow");

        state.notify_interaction(&view).await;
        wait_finishes(&transport, 1).await;

        // busy → 指纹清除(busy 自身不通知不注入);同事件可再注入。
        state
            .notify_interaction(&inject_view("busy", "tab9", ""))
            .await;
        state.inner.notify_cooldown.lock().last.clear();
        state.notify_interaction(&view).await;
        wait_finishes(&transport, 2).await;

        // agent_exited → 指纹清除(自身走 push 通知,不注入);同事件
        // 可再注入。
        state
            .notify_interaction(&inject_view("agent_exited", "tab9", ""))
            .await;
        state.inner.notify_cooldown.lock().last.clear();
        state.notify_interaction(&view).await;
        wait_finishes(&transport, 3).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// Important-1 回归(2026-08-28 review):延迟等待期间到达**不同指纹**
    /// 的更新事件不得被静默吞掉 —— E1(fp1)登记 deferred 后,冷却外
    /// E2(fp2≠fp1)必须登记自己的 deferred task(dkey 带指纹);在途回合
    /// 结束后**后者** Fire,E1 因指纹失配 DropResolved。
    #[tokio::test]
    async fn inject_deferred_latest_event_wins_when_updated_while_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(InjectTransport::default());
        // 只脚本化一条响应:若新旧两条都 Fire,第二次 stream_chat 会
        // 撞「脚本耗尽」panic 且 calls 变 2,下方断言双重兜底。
        let (factory, calls) = ScriptedClient::factory(vec![scripted_answer("补报")]);
        let (state, conversations) = state_with_inject_runtime(
            &dir,
            Some(("feishu:oc_1", "c_1")),
            transport.clone(),
            factory,
        )
        .await;
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        let abort_flags = mark_turn_in_flight(&state, "c_1").await;

        // E1(fp1)→ 闸 4 在途 → 登记 deferred T1,不注入不 push。
        state
            .notify_interaction(&inject_view("waiting", "tab9", "1. Allow"))
            .await;
        // 冷却外 E2(fp2≠fp1)→ 闸 3 放行并覆写指纹 → 必须能登记自己的
        // T2(dkey 带指纹;只到 (chat, tab) 时这里会被 insert false 吞掉)。
        state.inner.notify_cooldown.lock().last.clear();
        state
            .notify_interaction(&inject_view("waiting", "tab9", "2. Deny"))
            .await;
        {
            let rt = state.inner.runtime.lock().await;
            assert_eq!(
                rt.as_ref().unwrap().interaction_deferred.lock().await.len(),
                2,
                "E1 / E2 应各登记一条 deferred task"
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "在途期间不得注入"
        );
        assert!(
            transport.pushes.lock().is_empty(),
            "已登记延迟的事件不得再 push"
        );

        // 在途回合结束 → T2 Fire(E2),T1 指纹失配 DropResolved。
        abort_flags.lock().await.remove("c_1");
        wait_finishes(&transport, 1).await;
        // 两个 task 都应在轮询周期内退出(T2 Fire 后移除、T1 放弃后移除)。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let pending = {
                let rt = state.inner.runtime.lock().await;
                let n = rt.as_ref().unwrap().interaction_deferred.lock().await.len();
                n
            };
            if pending == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "deferred tasks 应在轮询周期内退出"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "只有最新事件补注入(E1 指纹失配放弃)"
        );
        assert!(transport.pushes.lock().is_empty());
        // 落盘的 host 消息是 E2 的内容,不含 E1。
        let msgs = conversations.messages("c_1").await;
        let host = msgs
            .iter()
            .find(|m| matches!(m.role, kaya_core::llm::types::Role::User))
            .expect("host 消息应落盘为 user role");
        assert!(
            host.content.contains("2. Deny"),
            "Fire 的应是 E2: {:?}",
            host.content
        );
        assert!(
            !host.content.contains("1. Allow"),
            "E1 应被放弃: {:?}",
            host.content
        );
    }

    /// host 文案双语 + 必备要素(身份 / 时间戳 / tab / agent / excerpt /
    /// 「不擅自代办」纪律)。
    #[test]
    fn interaction_host_text_bilingual() {
        let zh_wait =
            interaction_host_text("zh-CN", &inject_view("waiting", "t1", "1. Allow"), "t1");
        for needle in [
            "[host]",
            "kaya 自动报告",
            "t1",
            "kimi-code",
            "1. Allow",
            "不要擅自",
        ] {
            assert!(
                zh_wait.contains(needle),
                "zh waiting 缺 {needle}: {zh_wait:?}"
            );
        }
        let zh_idle = interaction_host_text("zh-CN", &inject_view("idle", "t1", "done"), "t1");
        assert!(zh_idle.contains("已完成当前任务"), "got {zh_idle:?}");
        let en_wait = interaction_host_text("en", &inject_view("waiting", "t1", "1. Allow"), "t1");
        for needle in ["[host]", "kaya auto-report", "t1", "kimi-code", "1. Allow"] {
            assert!(
                en_wait.contains(needle),
                "en waiting 缺 {needle}: {en_wait:?}"
            );
        }
        let en_idle = interaction_host_text("en", &inject_view("idle", "t1", "done"), "t1");
        assert!(
            en_idle.contains("finished its current task"),
            "got {en_idle:?}"
        );
        // 其余 locale 兜底中文(与 parse_locale 语义一致)。
        assert!(
            interaction_host_text("fr-FR", &inject_view("idle", "t1", "x"), "t1")
                .contains("画面已空闲")
        );
    }

    // ─── 2026-08-25 门禁 wiring 测试(2026-11-09 收敛为登录门)───────────
    //
    // channel_start / channel_set_coding_mode 命令本体持 `AppHandle<Wry>`,
    // `tauri::test::mock_app()` 只给 `AppHandle<MockRuntime>`,无法直接
    // 调用 —— 门禁抽成 `require_channel_login_access` /
    // `coding_mode_toggle_gate`(只依赖 `State<AuthState>`),这里用
    // mock_app + `.manage(AuthState)` 锁定 wiring:`entitlement:` err
    // 前缀、「已登录即放行(BYOK 全功能)」、「关闭永远放行」fail-safe
    // 语义。

    use crate::auth_state::{EntitlementSnapshot, Plan, Status};

    /// 仿 auth_tauri.rs::tests::gate_test_snapshot。
    fn gate_snapshot(plan: Plan, status: Status) -> EntitlementSnapshot {
        let now = chrono::Utc::now();
        EntitlementSnapshot {
            user_id: "usr_gate".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan,
            status,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: Some(now + chrono::Duration::days(5)),
            subscription_expires_at: Some(now + chrono::Duration::days(5)),
            verified_at: now,
        }
    }

    /// channel_start 门禁:未登录(snapshot=None)按「not logged in」拒
    /// (任意路由都在登录门被拒,builtin 付费门不可达)。
    #[tokio::test]
    async fn channel_login_gate_rejects_anonymous_as_not_logged_in() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        for route in [
            ChannelModelRoute::Library,
            ChannelModelRoute::Byok,
            ChannelModelRoute::Builtin,
        ] {
            let err = require_channel_login_access(&auth, route)
                .await
                .expect_err("未登录必须被拒");
            assert_eq!(err, "entitlement: not logged in", "got: {err}");
        }
    }

    /// channel_start 登录门:已登录即放行(2026-11-09 BYOK 全功能)——
    /// expired / cancelled 快照不再要求 feature=channel 订阅。
    #[tokio::test]
    async fn channel_login_gate_allows_logged_in_expired() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        require_channel_login_access(&auth, ChannelModelRoute::Byok)
            .await
            .expect("已登录非付费(expired)+ BYOK 路由必须放行");
    }

    /// channel_start 登录门:任意已登录快照(含 cancelled)都放行。
    #[tokio::test]
    async fn channel_login_gate_allows_any_logged_in_snapshot() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        for (plan, status) in [
            (Plan::Trial, Status::Active),
            (Plan::Monthly, Status::Active),
            (Plan::Monthly, Status::Cancelled),
        ] {
            *app.state::<AuthState>().snapshot.write().await = Some(gate_snapshot(plan, status));
            let auth = app.state::<AuthState>();
            require_channel_login_access(&auth, ChannelModelRoute::Byok)
                .await
                .expect("已登录快照(BYOK 路由)必须放行");
        }
    }

    /// 2026-11-09:IM 内置回合不经过 llm_chat 的内置付费门(JWT 缓存
    /// 命中不重新核查订阅),启动门禁必须按路由补 builtin_chat 付费门 ——
    /// expired + 内置路由(api_key 空、无 provider_id)按 feature=builtin_chat 拒。
    #[tokio::test]
    async fn channel_login_gate_rejects_expired_builtin_route_with_feature_tag() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        let err = require_channel_login_access(&auth, ChannelModelRoute::Builtin)
            .await
            .expect_err("已登录非付费 + 内置路由必须被拒");
        assert!(
            err.starts_with("entitlement: subscription required"),
            "got: {err}"
        );
        assert!(err.contains("feature=builtin_chat"), "got: {err}");
    }

    /// 同上的放行半区:expired + BYOK / 库 provider 路由登录即放行
    /// (BYOK 全功能,不得误要求订阅)。
    #[tokio::test]
    async fn channel_login_gate_allows_expired_byok_and_library_routes() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        for route in [ChannelModelRoute::Byok, ChannelModelRoute::Library] {
            require_channel_login_access(&auth, route)
                .await
                .expect("已登录非付费 + BYOK / 库路由必须放行");
        }
    }

    /// 路由推导与 provider 构建分支同源(2026-11-09 抽出共用 helper):
    /// provider_id 非空(即使 api_key 也非空)→ Library;api_key 非空 → Byok;
    /// 皆空 → Builtin。fixture 走 serde wire 形状,顺带锁反序列化口径。
    #[test]
    fn channel_model_route_matches_provider_build_branches() {
        fn args(extra: serde_json::Value) -> ChannelStartArgs {
            let mut v = serde_json::json!({
                "kind": "feishu",
                "app_id": "cli_a",
                "allowlist": ["ou_x"],
                "model": "m",
                "thinking_enabled": false,
                "locale": "zh-CN",
            });
            if let Some(obj) = extra.as_object() {
                for (k, val) in obj {
                    v[k] = val.clone();
                }
            }
            serde_json::from_value(v).expect("ChannelStartArgs wire")
        }
        // 皆空(api_key / provider_id 省略)= 内置。
        assert_eq!(
            channel_model_route(&args(serde_json::json!({}))),
            ChannelModelRoute::Builtin
        );
        // api_key 非空 → BYOK。
        assert_eq!(
            channel_model_route(&args(serde_json::json!({ "api_key": "k" }))),
            ChannelModelRoute::Byok
        );
        // provider_id 非空(即使 api_key 也非空)→ 库路由(provider 构建
        // 的 resolver 分支优先于 BYOK,helper 必须同款优先级)。
        assert_eq!(
            channel_model_route(&args(serde_json::json!({
                "api_key": "k", "provider_id": "p_00000001"
            }))),
            ChannelModelRoute::Library
        );
        // 空白 provider_id 视为空 → 落 BYOK / 内置。
        assert_eq!(
            channel_model_route(&args(serde_json::json!({
                "api_key": "k", "provider_id": "   "
            }))),
            ChannelModelRoute::Byok
        );
    }

    /// channel_set_coding_mode:enabled=true 只要求登录(2026-11-09 BYOK
    /// 全功能)——expired 快照开启也放行。
    #[tokio::test]
    async fn coding_mode_toggle_gate_allows_expired_on_enable() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        coding_mode_toggle_gate(&auth, true)
            .await
            .expect("已登录非付费开启 coding 必须放行");
    }

    /// channel_set_coding_mode 登录门:**关闭永远放行**(fail-safe)——
    /// 未登录 / 非付费两种快照下 enabled=false 都必须 Ok。
    #[tokio::test]
    async fn coding_mode_toggle_gate_always_allows_disable() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        // 未登录(snapshot=None)。
        coding_mode_toggle_gate(&app.state::<AuthState>(), false)
            .await
            .expect("关闭永远放行(未登录)");
        // 已登录非付费。
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        coding_mode_toggle_gate(&app.state::<AuthState>(), false)
            .await
            .expect("关闭永远放行(非付费)");
    }

    /// channel_set_coding_mode 登录门:trial active 用户 enabled=true 放行。
    #[tokio::test]
    async fn coding_mode_toggle_gate_allows_trial_active_enable() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Active));
        coding_mode_toggle_gate(&app.state::<AuthState>(), true)
            .await
            .expect("trial active 开启 coding 必须放行");
    }

    // ─── 2026-09-06 运行期登录看门狗(login_watchdog_tick)────────────────
    //
    // tick 命中时会经 `kaya_core::app_log::io::append_line` 写
    // $HOME/.kaya/logs —— 照 interaction_watch_tauri HomeGuard 模式双钉
    // HOME/USERPROFILE 到 tempdir(共享 HOME_LOCK),不落真实 home。
    //
    // 2026-11-09(BYOK 全功能):看门狗只看**登录丢失**(snapshot=None)。
    // 订阅 expired / cancelled 但快照仍在 → 渠道继续跑;登出才停。

    struct WatchdogHomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
    }

    impl WatchdogHomeGuard {
        fn new(tmp: &std::path::Path) -> Self {
            let previous = std::env::var("HOME").ok();
            // SAFETY:Drop 恢复;并行测试共享 HOME_LOCK + 各自独立 tempdir。
            std::env::set_var("HOME", tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", tmp);
            Self {
                previous,
                previous_userprofile,
            }
        }
    }

    impl Drop for WatchdogHomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    /// 运行 + 订阅过期(expired 快照仍在)→ 不停渠道(BYOK 全功能,
    /// 2026-11-09),返回 false。
    #[tokio::test]
    async fn login_watchdog_tick_keeps_channel_when_subscription_expired() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, None, transport).await;
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(gate_snapshot(
            Plan::Monthly,
            Status::Expired,
        ))));

        assert!(!login_watchdog_tick(&state.inner, &snapshot).await);
        assert!(
            state.inner.runtime.lock().await.is_some(),
            "订阅过期(expired 快照)不得停渠道"
        );
    }

    /// 运行 + 登出(snapshot=None)→ 停渠道(fail closed),返回 true。
    #[tokio::test]
    async fn login_watchdog_tick_stops_channel_on_logout() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, None, transport).await;
        let snapshot = Arc::new(tokio::sync::RwLock::new(None));

        assert!(login_watchdog_tick(&state.inner, &snapshot).await);
        assert!(state.inner.runtime.lock().await.is_none());
    }

    /// 运行 + 已登录(含付费 active)→ 不动渠道,返回 false。
    #[tokio::test]
    async fn login_watchdog_tick_keeps_channel_when_logged_in() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let transport = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let state = state_with_runtime(&dir, None, None, transport).await;
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(gate_snapshot(
            Plan::Monthly,
            Status::Active,
        ))));

        assert!(!login_watchdog_tick(&state.inner, &snapshot).await);
        assert!(state.inner.runtime.lock().await.is_some());
    }

    /// 渠道未运行 → tick 空转(看门狗是 app 生命周期单实例,不能
    /// 因快照恰好无付费而对空气 stop / 写日志)。
    #[tokio::test]
    async fn login_watchdog_tick_noop_when_not_running() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let state = ChannelState::new();
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(gate_snapshot(
            Plan::Monthly,
            Status::Expired,
        ))));

        assert!(!login_watchdog_tick(&state.inner, &snapshot).await);
    }

    /// 回归锁(v2.1.16 启动即崩事故):setup 钩子在主线程**同步**执行,
    /// 不在 tokio runtime 上下文 —— spawn_channel_login_watchdog 若退回
    /// `tokio::spawn`,本同步测试(无 runtime)会 panic
    /// "there is no reactor running";正确实现走 `tauri::async_runtime::spawn`
    /// (对齐 spawn_background_refresh),离 runtime 上下文也能起 task。
    /// 既有 login_watchdog_tick_* 全是 #[tokio::test](自带 runtime),
    /// 盖不住这个调用点语义。
    #[test]
    fn spawn_channel_login_watchdog_works_outside_tokio_context() {
        let app = tauri::test::mock_app();
        app.manage(ChannelState::new());
        app.manage(AuthState::new(false));
        spawn_channel_login_watchdog(app.handle().clone());
    }

    fn channel_sse_response(text: &str) -> wiremock::ResponseTemplate {
        let body = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        wiremock::ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }

    fn seed_channel_gateway_snapshot(
        gw: &crate::gateway_tauri::GatewayTauriState,
        provider_id: &str,
        model_id: &str,
        base_url: String,
        api_key: &str,
    ) {
        use kaya_core::gateway::config;
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};

        let route = EntryRoute {
            base_url,
            model: model_id.to_string(),
            api_key: Some(api_key.to_string()),
            auth: RouteAuth::Bearer,
            provider_id: provider_id.to_string(),
            protocol: Some(Protocol::OpenAiChat),
            route_id: format!("{provider_id}:{model_id}"),
            alias: model_id.to_string(),
            ..EntryRoute::default()
        };
        let mut catalog = HashMap::new();
        catalog.insert(
            format!("{provider_id}:{model_id}"),
            CatalogEntry {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
                slug: Some(model_id.to_string()),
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
    }

    fn sample_channel_args(
        provider_id: Option<&str>,
        base_url: &str,
        api_key: &str,
        model: &str,
    ) -> ChannelStartArgs {
        ChannelStartArgs {
            kind: "feishu".into(),
            app_id: "cli_test".into(),
            allowlist: vec!["ou_1".into()],
            model: model.into(),
            reasoning_model: None,
            thinking_enabled: false,
            api_key: api_key.into(),
            base_url: base_url.into(),
            provider_id: provider_id.map(str::to_string),
            locale: "zh-CN".into(),
            coding_mode: false,
            mirror_enabled: false,
        }
    }

    #[tokio::test]
    async fn channel_route_spec_gateway_off_fails_closed_zero_upstream() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(5), async {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use wiremock::matchers::method as wm_method;
            use wiremock::{Mock, MockServer};

            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .respond_with(move |_: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    channel_sse_response("never")
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.ch.off".into(),
            );
            let refresher: kaya_core::llm::yunhou_chat::TokenRefresher =
                Arc::new(|_| Box::pin(async { Ok("jwt-unused".to_string()) }));

            let lib_args = sample_channel_args(Some("p_ch"), "", "", "m_ch");
            let lib_spec =
                build_channel_route_spec(&lib_args, crate::auth_region::Region::Cn, false);
            assert_eq!(
                crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                    &gw, lib_spec, None, None
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );

            let byok_args =
                sample_channel_args(None, &format!("{}/v1", upstream.uri()), "sk-ch", "m_byok");
            let byok_spec =
                build_channel_route_spec(&byok_args, crate::auth_region::Region::Cn, false);
            assert_eq!(
                crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                    &gw, byok_spec, None, None
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );

            let builtin_args = sample_channel_args(None, "", "", "deepseek-v4-flash");
            let builtin_spec =
                build_channel_route_spec(&builtin_args, crate::auth_region::Region::Cn, false);
            assert_eq!(
                crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                    &gw,
                    builtin_spec,
                    Some(refresher),
                    None
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );

            assert_eq!(hits.load(Ordering::SeqCst), 0);
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn channel_client_routes_via_gateway_survives_snapshot_swap_and_fails_closed_on_stop() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(5), async {
            use futures::StreamExt;
            use kaya_core::gateway::config::{self, GatewayConfig};
            use kaya_core::gateway::state::RouteSnapshot;
            use kaya_core::llm::client::{ChatRequest, LlmError};
            use kaya_core::llm::types::StreamEvent;
            use std::sync::atomic::{AtomicUsize, Ordering};
            use wiremock::matchers::{header, method as wm_method, path as wm_path};
            use wiremock::{Mock, MockServer};

            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .and(header("authorization", "Bearer sk-im-real"))
                .respond_with(move |req: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    if body["model"] == "m_byok" {
                        channel_sse_response("im-byok-ok")
                    } else {
                        channel_sse_response("im-lib-ok")
                    }
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.ch.on".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let mut dummy_cfg = TurnConfig {
                turn_lifecycle: Arc::new(
                    kaya_core::llm::turn_lifecycle::TurnLifecycleRegistry::default(),
                ),
                model: "m_byok".into(),
                reasoning_model: None,
                thinking_enabled: false,
                api_key: String::new(),
                base_url: String::new(),
                locale: Locale::ZhCn,
                scrub_level: ScrubLevel::Strict,
                trusted_root: tmp.path().to_string_lossy().into_owned(),
                search_cfg: None,
                coding_mode: Arc::new(AtomicBool::new(false)),
                terminal_history: kaya_core::pty::new_terminal_history_store(),
                terminal_writers: kaya_core::pty::TerminalWriterStore::new(),
                control_grants: kaya_core::llm::control_grants::new_control_grant_store(),
                config_edit_grants: kaya_core::llm::config_edit_grants::new_config_edit_grant_store(
                ),
                shared_tasks: Default::default(),
                tab_titles: Arc::new(parking_lot::RwLock::new(HashMap::new())),
                turn_origins: None,
                env_snapshot: Arc::new(HashMap::new()),
                agent_registry: None,
                situation_fingerprints: None,
                write_dedup: None,
                shared_todos: Default::default(),
                coordination: None,
                remote_bridge: None,
                inbound_gate: None,
                remote_grant_hook: None,
                expected_conversation_id: None,
            };

            // 1. BYOK 经本地网关转发。
            let byok_args = sample_channel_args(
                None,
                &format!("{}/v1", upstream.uri()),
                "sk-im-real",
                "m_byok",
            );
            let byok_spec =
                build_channel_route_spec(&byok_args, crate::auth_region::Region::Cn, false);
            let byok_client = crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                &gw, byok_spec, None, None,
            )
            .await
            .unwrap()
            .client;
            let byok_factory: ClientFactory =
                Arc::new(move |_cfg: &TurnConfig| byok_client.clone());
            let (_tx, rx) = watch::channel(false);
            let mut s1 = byok_factory(&dummy_cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_byok".into(), "hi".into(), Vec::new()),
                    rx.clone(),
                )
                .await
                .unwrap();
            let mut txt1 = String::new();
            while let Some(ev) = s1.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    txt1.push_str(&delta);
                }
            }
            drop(s1);
            assert_eq!(txt1, "im-byok-ok");

            // 2. Library 经本地网关转发并跨 swap_snapshot 存活；模型摘除后立即 fail-closed。
            seed_channel_gateway_snapshot(
                &gw,
                "p_ch",
                "m_lib",
                format!("{}/v1", upstream.uri()),
                "sk-im-real",
            );
            dummy_cfg.model = "m_lib".into();
            let lib_args = sample_channel_args(Some("p_ch"), "", "", "m_lib");
            let lib_spec =
                build_channel_route_spec(&lib_args, crate::auth_region::Region::Cn, false);
            let lib_client = crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                &gw, lib_spec, None, None,
            )
            .await
            .unwrap()
            .client;
            let lib_factory: ClientFactory = Arc::new(move |_cfg: &TurnConfig| lib_client.clone());

            // 触发一次 snapshot 换代（仍保留 p_ch:m_lib），长活 ClientFactory 应自动续签新 grant。
            seed_channel_gateway_snapshot(
                &gw,
                "p_ch",
                "m_lib",
                format!("{}/v1", upstream.uri()),
                "sk-im-real",
            );
            let mut s2 = lib_factory(&dummy_cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_lib".into(), "hi".into(), Vec::new()),
                    rx.clone(),
                )
                .await
                .unwrap();
            let mut txt2 = String::new();
            while let Some(ev) = s2.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    txt2.push_str(&delta);
                }
            }
            drop(s2);
            assert_eq!(txt2, "im-lib-ok");
            assert_eq!(hits.load(Ordering::SeqCst), 2);

            // 模型从快照摘除后下一跳立即 fail-closed。
            gw.core.swap_snapshot(RouteSnapshot::default());
            let revoked_err = match lib_factory(&dummy_cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_lib".into(), "hi".into(), Vec::new()),
                    rx.clone(),
                )
                .await
            {
                Ok(_) => panic!("模型摘除后下一跳必须 fail-closed"),
                Err(e) => e,
            };
            assert!(
                matches!(revoked_err, LlmError::Api(ref m) if m == "gateway_route_revoked"),
                "unexpected err: {revoked_err:?}"
            );

            // 停网关后 BYOK 下一跳立即 fail-closed，零直连。
            gw.stop_live_listener_for_test().await;
            let stopped_err = match byok_factory(&dummy_cfg)
                .stream_chat(
                    ChatRequest::one_shot("m_byok".into(), "hi".into(), Vec::new()),
                    rx,
                )
                .await
            {
                Ok(_) => panic!("停网关后下一跳必须 fail-closed"),
                Err(e) => e,
            };
            assert!(
                matches!(stopped_err, LlmError::Api(ref m) if m == "gateway_unavailable"),
                "unexpected err: {stopped_err:?}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        })
        .await
        .expect("test timed out");
    }

    fn channel_start_test_llm(home: &std::path::Path) -> LLMState {
        let home_str = home.to_string_lossy().into_owned();
        let kaya = home.join(".kaya").to_string_lossy().into_owned();
        LLMState::new(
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
                trusted_root: kaya,
                restrict_sensitive_reads: false,
            },
            home.join(".kaya/auth").to_string_lossy().into_owned(),
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(HashMap::new()),
            kaya_core::pty::new_terminal_history_store(),
            kaya_core::pty::TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_r1_matching_bot_exit_revokes_factory_through_rapid_restart() {
        use futures::StreamExt;
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        kaya_core::gateway::config::save_config(
            home.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(crate::gateway_tauri::GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.im-authority".into(),
        ));
        let auth = app.state::<AuthState>();
        auth.replace_snapshot(Some(gate_snapshot(Plan::Trial, Status::Expired)))
            .await;
        let gateway = app.state::<crate::gateway_tauri::GatewayTauriState>();
        gateway.core.set_audit(false);
        gateway.core.set_app_log(false);
        gateway.core.set_usage(false);
        gateway.core.set_privacy(false);
        gateway.start_live_listener_for_test().await.unwrap();

        let upstream = MockServer::start().await;
        Mock::given(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                "text/event-stream",
            )).mount(&upstream).await;
        let llm = channel_start_test_llm(home.path());
        let state = ChannelState::new();
        let args = sample_channel_args(
            None,
            &format!("{}/v1", upstream.uri()),
            "fixture-key",
            "fixture",
        );
        let prepare = || {
            prepare_channel_start_with_seams(
                &state,
                &llm,
                &args,
                ChannelKind::Feishu,
                "fixture-secret".into(),
                crate::auth_region::Region::Cn,
                false,
                |spec, instance| {
                    let app = app.handle();
                    let auth = &auth;
                    async move {
                        let principal =
                            require_channel_login_access(auth, ChannelModelRoute::Byok).await?;
                        crate::native_gateway_chat::resolve_native_im_gateway_client(
                            app,
                            spec,
                            ChannelKind::Feishu,
                            principal,
                            instance,
                        )
                        .await
                        .map(|resolved| resolved.client)
                    }
                },
                || async { Ok("unused".into()) },
            )
        };
        let publish = |prepared: &PreparedChannelStart| {
            let state = &state;
            let home = &home;
            let transport = prepared.transport.clone();
            let gate = prepared.session_revocation_gate.clone();
            let shutdown = prepared.shutdown_rx.clone();
            async move {
                let fixture = state_with_runtime(home, None, None, transport).await;
                let mut handle = fixture.inner.runtime.lock().await.take().unwrap();
                handle.session_revocation_gate = gate;
                handle.shutdown_rx = shutdown;
                *state.inner.runtime.lock().await = Some(handle);
            }
        };
        let stale = prepare().await.unwrap();
        publish(&stale).await;
        let old_client = (stale.clients)(&stale.cfg);
        on_channel_bot_exit(&state.inner, &stale.shutdown_rx, None).await;
        assert!(state.inner.runtime.lock().await.is_none());
        let running = prepare().await.unwrap();
        publish(&running).await;
        on_channel_bot_exit(
            &state.inner,
            &stale.shutdown_rx,
            Some("late old exit".into()),
        )
        .await;
        assert!(state
            .inner
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .shutdown_rx
            .same_channel(&running.shutdown_rx));
        let current_client = (running.clients)(&running.cfg);
        let req = || ChatRequest::one_shot("fixture".into(), "hello".into(), Vec::new());
        let (_abort, rx) = watch::channel(false);
        if let Ok(mut stream) = old_client.stream_chat(req(), rx.clone()).await {
            while stream.next().await.is_some() {}
        }
        assert!(
            upstream.received_requests().await.unwrap().is_empty(),
            "retired IM factory sent"
        );

        let mut stream = current_client.stream_chat(req(), rx).await.unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
        gateway.stop_live_listener_for_test().await;
    }

    #[tokio::test]
    async fn failed_prepare_channel_start_leaves_coding_mode_arc_pointer_and_value_intact() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        let llm = channel_start_test_llm(tmp.path());
        let state = ChannelState::new();
        state.inner.coding_mode.store(true, Ordering::Relaxed);
        let before_arc = Arc::clone(&state.inner.coding_mode);

        // 1. 网关未就绪时失败：既有 coding_mode 的 Arc 指针与值都必须保持不变。
        let gw_off = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.ch.r1_11.off".into(),
        );
        let mut args = sample_channel_args(None, "https://api.example.com/v1", "sk-ch", "m");
        args.coding_mode = false;
        let err = match prepare_channel_start_with_seams(
            &state,
            &llm,
            &args,
            ChannelKind::Feishu,
            "sec-1".into(),
            crate::auth_region::Region::Cn,
            false,
            |spec, _| async {
                crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                    &gw_off, spec, None, None,
                )
                .await
                .map(|r| r.client)
            },
            || async { Ok("xapp-unused".into()) },
        )
        .await
        {
            Ok(_) => panic!("网关关闭时必须失败"),
            Err(e) => e,
        };
        assert_eq!(err, "gateway_unavailable");
        assert!(
            Arc::ptr_eq(&before_arc, &state.inner.coding_mode),
            "失败的 start 不得替换 state.inner.coding_mode Arc"
        );
        assert!(
            state.inner.coding_mode.load(Ordering::Relaxed),
            "失败的 start 不得覆写既有实例的 coding_mode 值"
        );

        // 2. 网关就绪但 Slack 第二钥匙缺失时失败：同样不得触碰既有 coding_mode。
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        let gw_on = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.ch.r1_11.on".into(),
        );
        gw_on.core.set_app_log(false);
        gw_on.core.set_audit(false);
        gw_on.core.set_usage(false);
        gw_on.core.set_privacy(false);
        let _endpoint = gw_on.start_live_listener_for_test().await.unwrap();

        let slack_err = match prepare_channel_start_with_seams(
            &state,
            &llm,
            &args,
            ChannelKind::Slack,
            "xoxb-1".into(),
            crate::auth_region::Region::Cn,
            false,
            |spec, _| async {
                crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                    &gw_on, spec, None, None,
                )
                .await
                .map(|r| r.client)
            },
            || async { Err("slack app token missing".into()) },
        )
        .await
        {
            Ok(_) => panic!("Slack app_token 缺失时必须失败"),
            Err(e) => e,
        };
        assert_eq!(slack_err, "slack app token missing");
        assert!(Arc::ptr_eq(&before_arc, &state.inner.coding_mode));
        assert!(state.inner.coding_mode.load(Ordering::Relaxed));

        // 3. 全部校验与构建通过并执行 stop_inner 后，才将 args.coding_mode 写入同源共享 Arc。
        let prepared = prepare_channel_start_with_seams(
            &state,
            &llm,
            &args,
            ChannelKind::Feishu,
            "sec-1".into(),
            crate::auth_region::Region::Cn,
            false,
            |spec, _| async {
                crate::native_gateway_chat::resolve_native_gateway_client_with_state(
                    &gw_on, spec, None, None,
                )
                .await
                .map(|r| r.client)
            },
            || async { Ok("xapp-unused".into()) },
        )
        .await
        .expect("成功路径必须装配成功");
        assert!(Arc::ptr_eq(&before_arc, &state.inner.coding_mode));
        assert!(Arc::ptr_eq(
            &prepared.cfg.coding_mode,
            &state.inner.coding_mode
        ));
        assert!(
            !state.inner.coding_mode.load(Ordering::Relaxed),
            "成功切换后应更新为 args.coding_mode=false"
        );

        gw_on.stop_live_listener_for_test().await;
    }

    struct QuickFinishClient(Arc<AtomicUsize>);

    #[async_trait]
    impl LLMClient for QuickFinishClient {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
        {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::TextDelta {
                    message_id: "m1".into(),
                    delta: "done".into(),
                }),
                Ok(StreamEvent::Finish {
                    message_id: "m1".into(),
                    finish_reason: kaya_core::llm::types::FinishReason::Stop,
                    usage: None,
                }),
            ])))
        }
    }

    fn quick_finish_factory(calls: Arc<AtomicUsize>) -> ClientFactory {
        let client: Arc<dyn LLMClient> = Arc::new(QuickFinishClient(calls));
        Arc::new(move |_cfg: &TurnConfig| client.clone())
    }

    struct DummyRemoteBridge;

    #[async_trait]
    impl RemoteAgentBridge for DummyRemoteBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<kaya_core::remote::peer_agent_access::RemoteAgentEntry> {
            vec![]
        }
        fn resolve_remote(
            &self,
            _pane_id: &str,
            _device_id: Option<&str>,
        ) -> kaya_core::remote::peer_agent_access::TargetResolution {
            kaya_core::remote::peer_agent_access::TargetResolution::NotFound
        }
        async fn read_screen(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn read_report(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn write_input(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _input: kaya_core::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteWriteOutcome, PeerErrorCode>
        {
            Err(PeerErrorCode::Internal)
        }
        async fn answer_menu(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn send_grant_decision(
            &self,
            _device_id: &str,
            _grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            _approved: bool,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn remote_grant_continuation_prompt_includes_full_target_identity_and_verifies_context() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let (grants, edit_grants, writers) = card_test_stores();
        let transport_concrete = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let bridge = DummyRemoteBridge;

        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let iat = chrono::Utc::now().timestamp();
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved.clone(),
            transport.clone(),
        );
        let meta1 = RemoteGrantCardMeta {
            grant_id: "g-ident-1".into(),
            device_id: dev_id.into(),
            pane_id: "tab-42".into(),
            agent_id: "claude-code".into(),
            generation: "77:9".into(),
            conversation_id: None,
        };
        hook.on_sending("oc_ident", &meta1);
        hook.on_sent("oc_ident", &meta1, "om_ident".into());
        let fp = serde_json::json!({
            "t": "tw",
            "grant_id": "g-ident-1",
            "device_id": dev_id,
            "pane_id": "tab-42",
            "agent_id": "claude-code",
            "generation": "77:9",
            "d": "allow",
            "iat": iat
        })
        .to_string();
        assert!(dispatch_card_action_with_remote(
            CardAction {
                token: Some("tok-ident-1".into()),
                open_message_id: Some("om_ident".into()),
                open_chat_id: Some("oc_ident".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: fp,
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
        )
        .await
        .is_none());

        // 1. 篡改 generation 必须被上下文校验拒绝，不得返回续跑载荷，且不得驱逐合法待决卡。
        let mismatch = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-ident-1".into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-42".into(),
                    agent_id: "claude-code".into(),
                    generation: "99:9".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-ident".into(),
                    chat_id: "oc_ident".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
        )
        .await;
        assert!(mismatch.is_none(), "目标 generation 不匹配时不得放行续跑");
        assert!(
            remote_pending
                .lock()
                .contains_key(&remote_pending_key(dev_id, "g-ident-1")),
            "失配通知绝不得驱逐合法待决卡"
        );

        // 2. 正向解析：续跑 prompt 必须完整包含 (grant_id, device_id, pane_id, agent_id, generation)。
        let meta2 = RemoteGrantCardMeta {
            grant_id: "g-ident-2".into(),
            device_id: dev_id.into(),
            pane_id: "tab-42".into(),
            agent_id: "claude-code".into(),
            generation: "77:9".into(),
            conversation_id: None,
        };
        hook.on_sending("oc_ident", &meta2);
        hook.on_sent("oc_ident", &meta2, "om_ident_2".into());
        let fp2 = serde_json::json!({
            "t": "tw",
            "grant_id": "g-ident-2",
            "device_id": dev_id,
            "pane_id": "tab-42",
            "agent_id": "claude-code",
            "generation": "77:9",
            "d": "allow",
            "iat": iat
        })
        .to_string();
        assert!(dispatch_card_action_with_remote(
            CardAction {
                token: Some("tok-ident-2".into()),
                open_message_id: Some("om_ident_2".into()),
                open_chat_id: Some("oc_ident".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: fp2,
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
        )
        .await
        .is_none());
        let resume = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-ident-2".into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-42".into(),
                    agent_id: "claude-code".into(),
                    generation: "77:9".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-ident".into(),
                    chat_id: "oc_ident".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
        )
        .await
        .expect("完整匹配的远程授权必须生成续跑载荷");

        for token in ["g-ident-2", dev_id, "tab-42", "claude-code", "77:9"] {
            assert!(
                resume.text.contains(token),
                "en 续跑 prompt 必须包含 {token}, got: {}",
                resume.text
            );
        }
        assert_eq!(
            resume.expected_conversation_id.as_deref(),
            Some("conv-ident")
        );

        let zh_prompt = remote_grant_resume_text(
            "zh-CN",
            "g-ident-2",
            dev_id,
            "tab-42",
            "claude-code",
            "77:9",
        );
        for token in ["g-ident-2", dev_id, "tab-42", "claude-code", "77:9"] {
            assert!(
                zh_prompt.contains(token),
                "zh 续跑 prompt 必须包含 {token}, got: {zh_prompt}"
            );
        }

        // 3. Ambiguous 必须给出清晰的非自动重试警告，且不得触发续跑。
        for locale in ["zh-CN", "en"] {
            let (msg, fire) = remote_grant_resolution_text(
                locale,
                &PeerGrantResolution::WriteFailed {
                    code: PeerErrorCode::Ambiguous,
                },
                "remote terminal_write claude-code @ tab-42",
            );
            assert!(!fire, "Ambiguous 结果绝不能触发自动续跑");
            assert!(msg.contains("ambiguous"), "应保留 ambiguous 短码: {msg}");
            assert!(
                msg.contains("切勿盲目重试") || msg.contains("do NOT blindly retry"),
                "Ambiguous 必须明确警示不可盲目重试: {msg}"
            );
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn remote_grant_continuation_blocked_after_conversation_reset() {
        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        let app = tauri::test::mock_app();
        let state = ChannelState::new();
        let transport_concrete = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let revocation = ResumeRevocationCtx {
            shutdown_rx: shutdown_rx.clone(),
            session_revocation_gate: Arc::new(StdMutex::new(_shutdown_tx)),
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            after_precheck_hook: None,
        };
        let serializer = Arc::new(ConvSerialize::default());
        let deferred_keys = Arc::new(Mutex::new(std::collections::HashSet::new()));

        let conv_old = conversations.create().await;
        let conv_new = conversations.create().await;
        let chat_key = session_key(ChannelKind::Feishu, "oc_reset");

        // 1. 授权在 conv_old 发起，但在决议到达前会话已被 /new 或轮转切换到 conv_new。
        sessions.lock().await.put(&chat_key, conv_new.clone());
        let resume_after_reset = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-reset-1".into(),
                    device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
                    pane_id: "tab-1".into(),
                    agent_id: "claude-code".into(),
                    generation: "11:1".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: conv_old.clone(),
                    chat_id: "oc_reset".into(),
                }),
            },
            &["ou_owner".into()],
            "zh-CN",
            None,
            &transport,
            &remote_pending,
        )
        .await
        .expect("notice resolves");

        schedule_card_grant_resume(
            ChannelKind::Feishu,
            "zh-CN".into(),
            resume_after_reset,
            vec!["ou_owner".into()],
            app.handle().clone(),
            ChannelState {
                inner: state.inner.clone(),
            },
            sessions.clone(),
            conversations.clone(),
            dedup.clone(),
            abort_flags.clone(),
            cfg.clone(),
            quick_finish_factory(calls.clone()),
            transport.clone(),
            revocation.clone(),
            serializer.clone(),
            deferred_keys.clone(),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "会话重置后绝不得向新会话注入续跑 turn"
        );
        assert!(
            conversations.messages(&conv_new).await.is_empty(),
            "新会话不得出现旧授权续跑消息"
        );
        assert!(
            transport_concrete
                .pushes
                .lock()
                .iter()
                .any(|(c, t)| c == "oc_reset" && t.contains("已跳过旧授权的自动续跑")),
            "应通知用户因会话切换已跳过续跑: {:?}",
            *transport_concrete.pushes.lock()
        );

        // 2. 延迟等待在途回合期间发生会话重置：conv_old 在途 → 登记 deferred → 轮转为 conv_new →
        //    结束旧回合时必须放弃注入 conv_new。
        sessions.lock().await.put(&chat_key, conv_old.clone());
        abort_flags
            .lock()
            .await
            .insert(conv_old.clone(), Arc::new(watch::channel(false).0));
        let resume_deferred = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-reset-2".into(),
                    device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
                    pane_id: "tab-1".into(),
                    agent_id: "claude-code".into(),
                    generation: "11:1".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: conv_old.clone(),
                    chat_id: "oc_reset".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
        )
        .await
        .expect("notice resolves");

        let verdict_task = {
            let sessions = sessions.clone();
            let abort_flags = abort_flags.clone();
            let writers = cfg.terminal_writers.clone();
            let shutdown_rx = shutdown_rx.clone();
            tokio::spawn(async move {
                deferred_resume_should_fire(
                    &resume_deferred,
                    &sessions,
                    &abort_flags,
                    &writers,
                    ChannelKind::Feishu,
                    Duration::from_secs(10),
                    shutdown_rx,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        sessions.lock().await.put(&chat_key, conv_new.clone());
        abort_flags.lock().await.remove(&conv_old);
        let verdict = tokio::time::timeout(Duration::from_secs(5), verdict_task)
            .await
            .expect("should exit promptly on conversation change")
            .unwrap();
        assert_eq!(verdict, DeferredResumeVerdict::DropConversationChanged);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(conversations.messages(&conv_new).await.is_empty());
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn two_concurrent_remote_grants_in_same_chat_settle_independently() {
        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        let app = tauri::test::mock_app();
        let state = ChannelState::new();
        let (grants, edit_grants, writers) = card_test_stores();
        let transport_concrete = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let bridge = DummyRemoteBridge;
        let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let revocation = ResumeRevocationCtx {
            shutdown_rx: shutdown_rx.clone(),
            session_revocation_gate: Arc::new(StdMutex::new(shutdown_tx)),
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            after_precheck_hook: None,
        };
        let serializer = Arc::new(ConvSerialize::default());
        let deferred_keys = Arc::new(Mutex::new(std::collections::HashSet::new()));

        let conv_id = conversations.create().await;
        let chat_id = "oc_concurrent";
        let chat_key = session_key(ChannelKind::Feishu, chat_id);
        sessions.lock().await.put(&chat_key, conv_id.clone());
        // 模拟同 chat 有一轮在途 turn，迫使两笔远程授权都走 deferred_resume_keys 登记。
        abort_flags
            .lock()
            .await
            .insert(conv_id.clone(), Arc::new(watch::channel(false).0));

        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let iat = chrono::Utc::now().timestamp();
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved,
            transport.clone(),
        );
        for (grant_id, pane_id, generation, msg_id, tok) in [
            ("g-conc-1", "tab-a", "10:1", "om_1", "tok-1"),
            ("g-conc-2", "tab-b", "20:2", "om_2", "tok-2"),
        ] {
            let meta = RemoteGrantCardMeta {
                grant_id: grant_id.into(),
                device_id: dev_b.into(),
                pane_id: pane_id.into(),
                agent_id: "claude-code".into(),
                generation: generation.into(),
                conversation_id: Some(conv_id.clone()),
            };
            hook.on_sending(chat_id, &meta);
            hook.on_sent(chat_id, &meta, msg_id.into());
            let fp = serde_json::json!({
                "t": "tw",
                "grant_id": grant_id,
                "device_id": dev_b,
                "pane_id": pane_id,
                "agent_id": "claude-code",
                "generation": generation,
                "d": "allow",
                "iat": iat
            })
            .to_string();
            assert!(dispatch_card_action_internal(
                CardAction {
                    token: Some(tok.into()),
                    open_message_id: Some(msg_id.into()),
                    open_chat_id: Some(chat_id.into()),
                    operator_open_id: "ou_owner".into(),
                    fingerprint: fp,
                },
                &["ou_owner".into()],
                "en",
                None,
                &grants,
                &edit_grants,
                &writers,
                &transport,
                &card_dedup,
                Some(&bridge),
                Some(&remote_pending),
                Some(conv_id.clone()),
                true,
            )
            .await
            .is_none());
        }
        assert_eq!(remote_pending.lock().len(), 2, "两笔待决卡必须独立保留");

        let mut resumes = Vec::new();
        for (grant_id, pane_id, generation) in
            [("g-conc-1", "tab-a", "10:1"), ("g-conc-2", "tab-b", "20:2")]
        {
            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: grant_id.into(),
                        device_id: dev_b.into(),
                        pane_id: pane_id.into(),
                        agent_id: "claude-code".into(),
                        generation: generation.into(),
                        resolution: PeerGrantResolution::Approved,
                        origin_kind: Some("im_channel"),
                    },
                    origin: Some(RemoteGrantOrigin::Feishu {
                        conversation_id: conv_id.clone(),
                        chat_id: chat_id.into(),
                    }),
                },
                &["ou_owner".into()],
                "en",
                None,
                &transport,
                &remote_pending,
            )
            .await
            .expect("each grant must yield its own resume");
            resumes.push(resume);
        }
        assert_ne!(
            deferred_resume_key(ChannelKind::Feishu, &resumes[0]),
            deferred_resume_key(ChannelKind::Feishu, &resumes[1]),
            "同 chat 不同 grant 必须拥有独立去重键"
        );

        let factory = quick_finish_factory(calls.clone());
        for resume in resumes {
            schedule_card_grant_resume(
                ChannelKind::Feishu,
                "en".into(),
                resume,
                vec!["ou_owner".into()],
                app.handle().clone(),
                ChannelState {
                    inner: state.inner.clone(),
                },
                sessions.clone(),
                conversations.clone(),
                dedup.clone(),
                abort_flags.clone(),
                cfg.clone(),
                factory.clone(),
                transport.clone(),
                revocation.clone(),
                serializer.clone(),
                deferred_keys.clone(),
            )
            .await;
        }
        assert_eq!(
            deferred_keys.lock().await.len(),
            2,
            "两笔同 chat 并发 grant 必须同时登记在 deferred_keys，绝不互吞"
        );

        // 结束在途 turn，等待两笔续跑串行落地。
        abort_flags.lock().await.remove(&conv_id);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if calls.load(std::sync::atomic::Ordering::SeqCst) == 2
                && deferred_keys.lock().await.is_empty()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for both concurrent grant continuations: calls={}",
                calls.load(std::sync::atomic::Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let msgs = conversations.messages(&conv_id).await;
        let user_texts: Vec<String> = msgs
            .into_iter()
            .filter(|m| m.role == kaya_core::llm::types::Role::User)
            .map(|m| m.content)
            .collect();
        assert!(
            user_texts
                .iter()
                .any(|t| t.contains("g-conc-1") && t.contains("10:1")),
            "conv 必须包含 g-conc-1 续跑: {user_texts:?}"
        );
        assert!(
            user_texts
                .iter()
                .any(|t| t.contains("g-conc-2") && t.contains("20:2")),
            "conv 必须包含 g-conc-2 续跑: {user_texts:?}"
        );
    }

    /// 回归锁（#3a P1）：非飞书渠道（Slack / 企微）的 `build_mirror_sink` 必须过滤带跨机字段的
    /// `TuiControlGrantRequested`，避免桌面镜像发出无法续跑的死授权卡片，同时放行本机授权卡与正文。
    #[tokio::test]
    async fn build_mirror_sink_non_feishu_filters_remote_grant_cards_while_keeping_local() {
        use kaya_core::llm::events::LlmEvent;

        #[derive(Default)]
        struct CaptureUpdatesTransport {
            updates: StdMutex<Vec<OutboundUpdate>>,
        }
        #[async_trait]
        impl ChannelTransport for CaptureUpdatesTransport {
            async fn send_update(
                &self,
                _chat_id: &str,
                update: &TaggedUpdate,
            ) -> Result<(), String> {
                self.updates.lock().push(update.update.clone());
                Ok(())
            }
            async fn push_text(&self, _chat_id: &str, _text: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let transport = Arc::new(CaptureUpdatesTransport::default());
        let state = state_with_runtime(
            &dir,
            Some(("slack:C_SLACK", "c_slack")),
            Some("slack:C_SLACK"),
            transport.clone(),
        )
        .await;
        state.inner.runtime.lock().await.as_mut().unwrap().kind = "slack".into();

        let binding = state.mirror_on_turn_start("c_slack").await.unwrap();
        let sink = build_mirror_sink(&state, &binding, true)
            .await
            .expect("Slack 镜像 sink 必须装配成功");

        // 1. 远端授权请求（含 device_id / grant_id / generation）必须被过滤。
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c_slack".into(),
            tab_id: "tab-rem".into(),
            agent_id: "claude-code".into(),
            pid: 0,
            ts: 0,
            grant_id: Some("g-slack-dead".into()),
            device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into()),
            device_name: Some("RemoteMac".into()),
            generation: Some("10:1".into()),
            preview: Some("ls".into()),
        });
        // 2. 本机终端授权请求 + 正文必须放行。
        sink.emit(LlmEvent::TuiControlGrantRequested {
            conversation_id: "c_slack".into(),
            tab_id: "tab-local".into(),
            agent_id: "claude-code".into(),
            pid: 42,
            ts: 0,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        });
        sink.emit(LlmEvent::TextDelta {
            conversation_id: "c_slack".into(),
            message_id: "m1".into(),
            delta: "mirror-ok".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "c_slack".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let done = transport
                .updates
                .lock()
                .iter()
                .any(|u| matches!(u, OutboundUpdate::Finish(_)));
            if done {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for non-feishu mirror finish"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let updates = transport.updates.lock().clone();
        let grant_cards: Vec<&String> = updates
            .iter()
            .filter_map(|u| match u {
                OutboundUpdate::GrantRequest { fingerprint, .. } => Some(fingerprint),
                _ => None,
            })
            .collect();
        assert_eq!(
            grant_cards.len(),
            1,
            "非飞书镜像只能保留 1 张本机授权卡，跨机授权卡必须被过滤: {grant_cards:?}"
        );
        assert!(grant_cards[0].contains("tab-local"));
        assert!(!grant_cards[0].contains("g-slack-dead"));
    }

    /// 回归锁（#3b P1）：非飞书渠道（Slack / 企微）的 `WsInbound::Card` 处理入口必须直接拒绝
    /// `GrantDecision::RemoteTerminalWrite`，绝不转发 `send_grant_decision` 或写入 `remote_pending`。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn non_feishu_ws_inbound_card_rejects_remote_terminal_write_without_forwarding_or_leaking(
    ) {
        struct SpyRemoteBridge {
            decisions: StdMutex<Vec<(String, String, bool)>>,
        }
        #[async_trait]
        impl RemoteAgentBridge for SpyRemoteBridge {
            fn self_device_id(&self) -> Option<String> {
                Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
            }
            fn list_agents(
                &self,
                _device_id: Option<&str>,
            ) -> Vec<kaya_core::remote::peer_agent_access::RemoteAgentEntry> {
                vec![]
            }
            fn resolve_remote(
                &self,
                _pane_id: &str,
                _device_id: Option<&str>,
            ) -> kaya_core::remote::peer_agent_access::TargetResolution {
                kaya_core::remote::peer_agent_access::TargetResolution::NotFound
            }
            async fn read_screen(
                &self,
                _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
                _tail_kb: Option<u64>,
                _strict_scrub: bool,
            ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode>
            {
                Err(PeerErrorCode::Internal)
            }
            async fn read_report(
                &self,
                _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
                _tail_kb: Option<u64>,
                _strict_scrub: bool,
            ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode>
            {
                Err(PeerErrorCode::Internal)
            }
            async fn write_input(
                &self,
                _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
                _input: kaya_core::remote::peer_agent_access::RemoteWriteInput,
            ) -> Result<kaya_core::remote::peer_agent_access::RemoteWriteOutcome, PeerErrorCode>
            {
                Err(PeerErrorCode::Internal)
            }
            async fn answer_menu(
                &self,
                _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
                _key: String,
                _waiting_token: String,
            ) -> Result<(), PeerErrorCode> {
                Err(PeerErrorCode::Internal)
            }
            async fn send_grant_decision(
                &self,
                device_id: &str,
                grant_id: &str,
                _pane_id: &str,
                _agent_id: &str,
                _generation: &str,
                approved: bool,
            ) -> Result<(), String> {
                self.decisions
                    .lock()
                    .push((device_id.into(), grant_id.into(), approved));
                Ok(())
            }
        }

        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, _abort_flags, _conversations) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let mut cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        let bridge = Arc::new(SpyRemoteBridge {
            decisions: StdMutex::new(Vec::new()),
        });
        cfg.remote_bridge = Some(bridge.clone());
        let spy_pushes = Arc::new(RecordingTransport {
            pushes: StdMutex::new(Vec::new()),
        });
        let spy_transport: Arc<dyn ChannelTransport> = spy_pushes.clone();
        let state = state_with_runtime(&dir, None, None, spy_transport.clone()).await;
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let remote_card_epochs: RemoteCardEpochMap = Arc::new(StdMutex::new(HashMap::new()));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let account_epoch = Arc::new(AtomicU64::new(0));
        let binding_epoch = Arc::new(AtomicU64::new(0));

        let iat = chrono::Utc::now().timestamp();
        let fp = serde_json::json!({
            "t": "tw",
            "grant_id": "g-nonfeishu-1",
            "device_id": "01ARZ3NDEKTSV4RRFFQ69G5FAB",
            "pane_id": "tab-r1",
            "agent_id": "claude-code",
            "generation": "9:1",
            "d": "allow",
            "iat": iat
        })
        .to_string();

        for (kind, chat_id, tok) in [
            (ChannelKind::Slack, "C_SLACK", "tok-slack"),
            (ChannelKind::Wecom, "W_CHAT", "tok-wecom"),
        ] {
            let resume = handle_ws_inbound_card(
                kind,
                CardAction {
                    token: Some(tok.into()),
                    open_message_id: Some("om_nf".into()),
                    open_chat_id: Some(chat_id.into()),
                    operator_open_id: "ou_owner".into(),
                    fingerprint: fp.clone(),
                },
                &["ou_owner".into()],
                "en",
                &state,
                &sessions,
                &cfg,
                &spy_transport,
                &card_dedup,
                &remote_pending,
                &remote_card_epochs,
                &shutdown_rx,
                &account_epoch,
                &binding_epoch,
            )
            .await;
            assert!(
                resume.is_none(),
                "{kind:?} 不得接受或补回合 RemoteTerminalWrite"
            );
        }
        assert!(
            bridge.decisions.lock().is_empty(),
            "非飞书渠道绝不得向远端转发 send_grant_decision"
        );
        assert!(
            remote_pending.lock().is_empty(),
            "非飞书渠道绝不得向 remote_pending 写入泄漏条目"
        );
        let pushes = spy_pushes.pushes.lock().clone();
        assert_eq!(pushes.len(), 2, "非飞书渠道应各自收到不支持提示");
        assert!(pushes[0].1.contains("not supported in this channel"));

        // 对照基线：同一套载荷在 Feishu 下经发送钩子预登记后正常转发给远端桥接并更新 remote_pending。
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook {
            remote_pending: remote_pending.clone(),
            remote_card_epochs: remote_card_epochs.clone(),
            early_resolved_cards: early_resolved,
            transport: spy_transport.clone(),
            account_epoch: account_epoch.clone(),
            session_binding_epoch: binding_epoch.clone(),
        };
        let meta = RemoteGrantCardMeta {
            grant_id: "g-nonfeishu-1".into(),
            device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
            pane_id: "tab-r1".into(),
            agent_id: "claude-code".into(),
            generation: "9:1".into(),
            conversation_id: None,
        };
        hook.on_sending("oc_1", &meta);
        hook.on_sent("oc_1", &meta, "om_fs".into());
        let resume_feishu = handle_ws_inbound_card(
            ChannelKind::Feishu,
            CardAction {
                token: Some("tok-feishu".into()),
                open_message_id: Some("om_fs".into()),
                open_chat_id: Some("oc_1".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: fp,
            },
            &["ou_owner".into()],
            "en",
            &state,
            &sessions,
            &cfg,
            &spy_transport,
            &card_dedup,
            &remote_pending,
            &remote_card_epochs,
            &shutdown_rx,
            &account_epoch,
            &binding_epoch,
        )
        .await;
        assert!(resume_feishu.is_none());
        assert_eq!(bridge.decisions.lock().len(), 1);
        assert_eq!(remote_pending.lock().len(), 1);
    }

    /// 既记录 `push_text` 也记录 `resolve_card_action` 终态 PATCH 的测试传输替身。
    #[derive(Default)]
    struct SpyCardTransport {
        pushes: StdMutex<Vec<(String, String)>>,
        patched: StdMutex<Vec<(String, String, String)>>,
    }

    #[async_trait]
    impl ChannelTransport for SpyCardTransport {
        async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
            Ok(())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .push((chat_id.to_string(), text.to_string()));
            Ok(())
        }

        async fn resolve_card_action(
            &self,
            chat_id: &str,
            message_id: &str,
            resolved_text: &str,
        ) -> Result<(), String> {
            self.patched.lock().push((
                chat_id.to_string(),
                message_id.to_string(),
                resolved_text.to_string(),
            ));
            Ok(())
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn click_mirrored_remote_card(
        grant_id: &str,
        device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        decision: &str,
        open_message_id: &str,
        open_chat_id: &str,
        bound_conversation_id: Option<String>,
        token: &str,
        transport: &Arc<dyn ChannelTransport>,
        card_dedup: &Arc<StdMutex<CardActionDedup>>,
        remote_pending: &RemoteCardPendingMap,
    ) {
        let (grants, edit_grants, writers) = card_test_stores();
        let bridge = DummyRemoteBridge;
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved,
            transport.clone(),
        );
        let meta = RemoteGrantCardMeta {
            grant_id: grant_id.into(),
            device_id: device_id.into(),
            pane_id: pane_id.into(),
            agent_id: agent_id.into(),
            generation: generation.into(),
            conversation_id: bound_conversation_id.clone(),
        };
        hook.on_sending(open_chat_id, &meta);
        hook.on_sent(open_chat_id, &meta, open_message_id.into());
        let iat = chrono::Utc::now().timestamp();
        let fp = serde_json::json!({
            "t": "tw",
            "grant_id": grant_id,
            "device_id": device_id,
            "pane_id": pane_id,
            "agent_id": agent_id,
            "generation": generation,
            "d": decision,
            "iat": iat
        })
        .to_string();
        let immediate = dispatch_card_action_internal(
            CardAction {
                token: Some(token.into()),
                open_message_id: Some(open_message_id.into()),
                open_chat_id: Some(open_chat_id.into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: fp,
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            transport,
            card_dedup,
            Some(&bridge),
            Some(remote_pending),
            bound_conversation_id,
            true,
        )
        .await;
        assert!(
            immediate.is_none(),
            "跨机授权卡片点击只转发决议与登记 pending，不得立即补回合"
        );
    }

    /// 回归锁（PR #223 R3 #14）：桌面发起并镜像到飞书的跨机授权卡片被点击后，
    /// 不论 B 端最终决议是 Approved / Denied / Expired / WriteFailed，
    /// 都必须将原飞书卡片 PATCH 为终态并回推确认文案，同时严禁触发 IM 自动补回合。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn mirrored_desktop_remote_grant_card_settles_without_im_resume_across_resolutions() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        let cases = [
            (
                "g-desk-approved",
                "allow",
                "om_desk_1",
                "tok-desk-1",
                PeerGrantResolution::Approved,
                "✅ Approved:",
            ),
            (
                "g-desk-denied",
                "deny",
                "om_desk_2",
                "tok-desk-2",
                PeerGrantResolution::Denied,
                "🚫 Denied:",
            ),
            (
                "g-desk-expired",
                "allow",
                "om_desk_3",
                "tok-desk-3",
                PeerGrantResolution::Expired,
                "⚠️ Remote authorization expired:",
            ),
            (
                "g-desk-ambiguous",
                "allow",
                "om_desk_4",
                "tok-desk-4",
                PeerGrantResolution::WriteFailed {
                    code: PeerErrorCode::Ambiguous,
                },
                "uncertain (ambiguous)",
            ),
            (
                "g-desk-failed",
                "allow",
                "om_desk_5",
                "tok-desk-5",
                PeerGrantResolution::WriteFailed {
                    code: PeerErrorCode::StaleInstance,
                },
                "⚠️ Remote write failed (stale_instance):",
            ),
        ];

        for (grant_id, decision, msg_id, tok, resolution, expected_substr) in cases {
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));

            click_mirrored_remote_card(
                grant_id,
                dev_id,
                "tab-desk-1",
                "claude-code",
                "12:3",
                decision,
                msg_id,
                "oc_mirror",
                Some("conv-desktop-mirror".into()),
                tok,
                &transport,
                &card_dedup,
                &remote_pending,
            )
            .await;

            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: grant_id.into(),
                        device_id: dev_id.into(),
                        pane_id: "tab-desk-1".into(),
                        agent_id: "claude-code".into(),
                        generation: "12:3".into(),
                        resolution,
                        origin_kind: Some("desktop_llm"),
                    },
                    origin: Some(RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-desktop-mirror".into(),
                    }),
                },
                &["ou_owner".into()],
                "en",
                Some("oc_mirror".into()),
                &transport,
                &remote_pending,
            )
            .await;

            assert!(
                resume.is_none(),
                "桌面起源的镜像授权卡片绝不得触发 IM 自动补回合 ({grant_id})"
            );
            assert!(
                remote_pending.lock().is_empty(),
                "结算后 remote_pending 必须释放 ({grant_id})"
            );
            let patched = transport_concrete.patched.lock().clone();
            assert_eq!(
                patched.len(),
                1,
                "必须将原镜像卡片 PATCH 为终态 ({grant_id})"
            );
            assert_eq!(patched[0].0, "oc_mirror");
            assert_eq!(patched[0].1, msg_id);
            assert!(
                patched[0].2.contains(expected_substr),
                "卡片终态文案应包含 {expected_substr}, got: {}",
                patched[0].2
            );
            let pushes = transport_concrete.pushes.lock().clone();
            assert_eq!(pushes.len(), 1, "必须推送确认文案 ({grant_id})");
            assert_eq!(pushes[0].0, "oc_mirror");
            assert_eq!(pushes[0].1, patched[0].2);
        }
    }

    /// 回归锁（PR #223 R3 #14）：TodoDock / DirectSlash 起源以及仅携带 `origin_kind`
    /// 的非 IM 镜像卡片同样必须完成卡片终态 PATCH 与确认推送，且零 IM 自动补回合。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn mirrored_tododock_directslash_and_origin_kind_cards_settle_without_im_resume() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        let cases = [
            (
                "g-todo-1",
                "om_todo_1",
                "tok-todo-1",
                PeerGrantResolution::ApprovedAndExecuted,
                Some("todo_dock"),
                Some(RemoteGrantOrigin::TodoDock {
                    todo_id: "todo-42".into(),
                }),
                "✅ Approved & executed:",
            ),
            (
                "g-slash-1",
                "om_slash_1",
                "tok-slash-1",
                PeerGrantResolution::Approved,
                Some("direct_slash"),
                Some(RemoteGrantOrigin::DirectSlash {
                    conversation_id: Some("conv-slash".into()),
                }),
                "✅ Approved:",
            ),
            // 纵深防御：即使 notice.origin 缺失，只要 payload.origin_kind 属于非 IM 来源，也绝不补回合。
            (
                "g-fallback-desk",
                "om_fb_desk",
                "tok-fb-desk",
                PeerGrantResolution::Approved,
                Some("desktop_llm"),
                None,
                "✅ Approved:",
            ),
            (
                "g-fallback-todo",
                "om_fb_todo",
                "tok-fb-todo",
                PeerGrantResolution::Approved,
                Some("todo_dock"),
                None,
                "✅ Approved:",
            ),
            (
                "g-fallback-slash",
                "om_fb_slash",
                "tok-fb-slash",
                PeerGrantResolution::Approved,
                Some("direct_slash"),
                None,
                "✅ Approved:",
            ),
        ];

        for (grant_id, msg_id, tok, resolution, origin_kind, origin, expected_substr) in cases {
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));

            click_mirrored_remote_card(
                grant_id,
                dev_id,
                "tab-nonfeishu",
                "codex",
                "3:1",
                "allow",
                msg_id,
                "oc_mirror",
                Some("conv-bound".into()),
                tok,
                &transport,
                &card_dedup,
                &remote_pending,
            )
            .await;

            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: grant_id.into(),
                        device_id: dev_id.into(),
                        pane_id: "tab-nonfeishu".into(),
                        agent_id: "codex".into(),
                        generation: "3:1".into(),
                        resolution,
                        origin_kind,
                    },
                    origin,
                },
                &["ou_owner".into()],
                "en",
                Some("oc_mirror".into()),
                &transport,
                &remote_pending,
            )
            .await;

            assert!(
                resume.is_none(),
                "非 Feishu 来源绝不得触发 IM 补回合 ({grant_id})"
            );
            let patched = transport_concrete.patched.lock().clone();
            assert_eq!(patched.len(), 1, "卡片必须 PATCH 终态 ({grant_id})");
            assert_eq!(patched[0].1, msg_id);
            assert!(patched[0].2.contains(expected_substr));
            let pushes = transport_concrete.pushes.lock().clone();
            assert_eq!(pushes.len(), 1, "必须推送确认文案 ({grant_id})");
            assert_eq!(pushes[0].0, "oc_mirror");
        }
    }

    /// 负路径（PR #223 R3 #14）：桌面 / TodoDock / DirectSlash 授权若用户未曾在飞书点击卡片
    /// （`remote_pending` 无记录），`resolve_remote_card_notice` 必须静默忽略：零 PATCH、零推送、零续跑。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn non_feishu_remote_grant_without_pending_card_is_silent_noop() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        let cases = [
            (
                "g-noop-desk",
                Some("desktop_llm"),
                Some(RemoteGrantOrigin::Desktop {
                    conversation_id: "conv-desk".into(),
                }),
            ),
            (
                "g-noop-todo",
                Some("todo_dock"),
                Some(RemoteGrantOrigin::TodoDock {
                    todo_id: "todo-1".into(),
                }),
            ),
            (
                "g-noop-slash",
                Some("direct_slash"),
                Some(RemoteGrantOrigin::DirectSlash {
                    conversation_id: Some("conv-slash".into()),
                }),
            ),
            ("g-noop-early-desk", Some("desktop_llm"), None),
        ];

        for (grant_id, origin_kind, origin) in cases {
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));

            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: grant_id.into(),
                        device_id: dev_id.into(),
                        pane_id: "tab-desk".into(),
                        agent_id: "claude-code".into(),
                        generation: "8:1".into(),
                        resolution: PeerGrantResolution::Approved,
                        origin_kind,
                    },
                    origin,
                },
                &["ou_owner".into()],
                "en",
                Some("oc_mirror".into()),
                &transport,
                &remote_pending,
            )
            .await;

            assert!(resume.is_none());
            assert!(
                transport_concrete.patched.lock().is_empty(),
                "无飞书待决卡时绝不得调用 resolve_card_action ({grant_id})"
            );
            assert!(
                transport_concrete.pushes.lock().is_empty(),
                "无飞书待决卡时绝不得向镜像 chat 推送确认文案 ({grant_id})"
            );
        }
    }

    /// 安全不变量（PR #223 R3 #14）：桌面镜像卡片即便在 `remote_pending` 有记录，
    /// 只要五元组 `(grant_id, device_id, pane_id, agent_id, generation)` 任一字段不匹配，
    /// 必须直接拒绝，零卡片 PATCH、零确认推送、零补回合。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn mirrored_desktop_remote_grant_card_rejects_five_tuple_mismatch() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        let mismatches = [
            ("g-mm-gen", "tab-orig", "claude-code", "99:9", "tok-mm-gen"),
            (
                "g-mm-pane",
                "tab-other",
                "claude-code",
                "10:1",
                "tok-mm-pane",
            ),
            ("g-mm-agent", "tab-orig", "codex", "10:1", "tok-mm-agent"),
        ];

        for (grant_id, notice_pane, notice_agent, notice_gen, tok) in mismatches {
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));

            click_mirrored_remote_card(
                grant_id,
                dev_id,
                "tab-orig",
                "claude-code",
                "10:1",
                "allow",
                "om_mm",
                "oc_mirror",
                Some("conv-desk".into()),
                tok,
                &transport,
                &card_dedup,
                &remote_pending,
            )
            .await;

            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: grant_id.into(),
                        device_id: dev_id.into(),
                        pane_id: notice_pane.into(),
                        agent_id: notice_agent.into(),
                        generation: notice_gen.into(),
                        resolution: PeerGrantResolution::Approved,
                        origin_kind: Some("desktop_llm"),
                    },
                    origin: Some(RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-desk".into(),
                    }),
                },
                &["ou_owner".into()],
                "en",
                None,
                &transport,
                &remote_pending,
            )
            .await;

            assert!(resume.is_none());
            assert!(
                transport_concrete.patched.lock().is_empty(),
                "五元组不匹配时不得 PATCH 原飞书卡片 ({grant_id})"
            );
            assert!(
                transport_concrete.pushes.lock().is_empty(),
                "五元组不匹配时不得推送确认文案 ({grant_id})"
            );
        }

        // 同样覆盖 grant_id / device_id 字段不匹配（即便错误落在同一索引键下）。
        for (tag, ctx_grant, ctx_dev) in [
            ("grant_id", "g-other", dev_id),
            ("device_id", "g-mm-id", "01ARZ3NDEKTSV4RRFFQ69G5FAC"),
        ] {
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
            record_pending_remote_card(
                &remote_pending,
                remote_pending_key(dev_id, "g-mm-id"),
                PendingRemoteCardContext {
                    grant_id: ctx_grant.into(),
                    device_id: ctx_dev.into(),
                    pane_id: "tab-orig".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    chat_id: Some("oc_mirror".into()),
                    expected_conversation_id: Some("conv-desk".into()),
                    open_message_id: Some("om_mm_id".into()),
                    operator_open_id: "ou_owner".into(),
                    summary: "remote terminal_write claude-code @ tab-orig".into(),
                    created_at: std::time::Instant::now(),
                },
            );
            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: "g-mm-id".into(),
                        device_id: dev_id.into(),
                        pane_id: "tab-orig".into(),
                        agent_id: "claude-code".into(),
                        generation: "10:1".into(),
                        resolution: PeerGrantResolution::Approved,
                        origin_kind: Some("desktop_llm"),
                    },
                    origin: Some(RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-desk".into(),
                    }),
                },
                &["ou_owner".into()],
                "en",
                None,
                &transport,
                &remote_pending,
            )
            .await;
            assert!(resume.is_none());
            assert!(
                transport_concrete.patched.lock().is_empty(),
                "{tag} 不匹配时不得 PATCH 原飞书卡片"
            );
            assert!(
                transport_concrete.pushes.lock().is_empty(),
                "{tag} 不匹配时不得推送确认文案"
            );
        }
    }

    /// 正向基线（PR #223 R3 #14）：Feishu 原生发起的远程授权在批准后，
    /// 仍须完成卡片终态 PATCH、确认推送，并返回完整 `CardGrantResume` 触发 IM 自动续跑。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn feishu_origin_remote_grant_card_settles_and_returns_resume_baseline() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let grant_id = "g-feishu-baseline";
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));

        click_mirrored_remote_card(
            grant_id,
            dev_id,
            "tab-fs-1",
            "claude-code",
            "21:4",
            "allow",
            "om_fs_base",
            "oc_feishu",
            Some("conv-feishu".into()),
            "tok-fs-base",
            &transport,
            &card_dedup,
            &remote_pending,
        )
        .await;

        let resume = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: grant_id.into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-fs-1".into(),
                    agent_id: "claude-code".into(),
                    generation: "21:4".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-feishu".into(),
                    chat_id: "oc_feishu".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
        )
        .await
        .expect("Feishu 起源且 Approved 的授权必须返回 CardGrantResume");

        assert_eq!(resume.chat_id, "oc_feishu");
        assert_eq!(resume.sender, "ou_owner");
        assert_eq!(
            resume.expected_conversation_id.as_deref(),
            Some("conv-feishu")
        );
        assert_eq!(
            resume.remote_grant_id.as_deref(),
            Some(remote_pending_key(dev_id, grant_id).as_str())
        );
        for token in [grant_id, dev_id, "tab-fs-1", "claude-code", "21:4"] {
            assert!(resume.text.contains(token));
        }

        let patched = transport_concrete.patched.lock().clone();
        assert_eq!(patched.len(), 1);
        assert_eq!(patched[0].0, "oc_feishu");
        assert_eq!(patched[0].1, "om_fs_base");
        assert!(patched[0].2.starts_with("✅ Approved:"));
        let pushes = transport_concrete.pushes.lock().clone();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, "oc_feishu");
        assert_eq!(pushes[0].1, patched[0].2);
    }

    /// 可返回发卡 `message_id` 并记录 PATCH / 推送的测试传输替身（验证 #18b 全链路）。
    struct SpyGrantCardTransport {
        next_msg_id: StdMutex<Option<String>>,
        pushes: StdMutex<Vec<(String, String)>>,
        patched: StdMutex<Vec<(String, String, String)>>,
    }

    impl SpyGrantCardTransport {
        fn new(next_msg_id: Option<&str>) -> Self {
            Self {
                next_msg_id: StdMutex::new(next_msg_id.map(str::to_owned)),
                pushes: StdMutex::new(Vec::new()),
                patched: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ChannelTransport for SpyGrantCardTransport {
        async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
            Ok(())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .push((chat_id.to_string(), text.to_string()));
            Ok(())
        }

        async fn resolve_card_action(
            &self,
            chat_id: &str,
            message_id: &str,
            resolved_text: &str,
        ) -> Result<(), String> {
            self.patched.lock().push((
                chat_id.to_string(),
                message_id.to_string(),
                resolved_text.to_string(),
            ));
            Ok(())
        }

        async fn send_grant_card(
            &self,
            _chat_id: &str,
            _generation: u64,
            _title: &str,
            _detail: &str,
            _fingerprint: &str,
        ) -> Result<Option<String>, String> {
            Ok(self.next_msg_id.lock().clone())
        }
    }

    /// 带 `lookup_grant_origin` 与决策调用计数的测试桥接（验证 #18c Check 2 与 #9-Rust）。
    struct OriginAwareRemoteBridge {
        decisions: StdMutex<Vec<(String, String, bool)>>,
        origins: StdMutex<
            HashMap<String, kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot>,
        >,
        registry: kaya_core::remote::peer_agent_access::RemoteAgentRegistry,
        writes: AtomicUsize,
    }

    impl OriginAwareRemoteBridge {
        fn new() -> Self {
            Self {
                decisions: StdMutex::new(Vec::new()),
                origins: StdMutex::new(HashMap::new()),
                registry: kaya_core::remote::peer_agent_access::RemoteAgentRegistry::new(),
                writes: AtomicUsize::new(0),
            }
        }

        fn insert_origin(
            &self,
            snap: kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot,
        ) {
            let key = remote_pending_key(&snap.device_id, &snap.grant_id);
            self.origins.lock().insert(key, snap);
        }
    }

    #[async_trait]
    impl RemoteAgentBridge for OriginAwareRemoteBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }

        fn list_agents(
            &self,
            device_id: Option<&str>,
        ) -> Vec<kaya_core::remote::peer_agent_access::RemoteAgentEntry> {
            self.registry.list(device_id)
        }

        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> kaya_core::remote::peer_agent_access::TargetResolution {
            self.registry.resolve_remote(pane_id, device_id)
        }

        async fn read_screen(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Ok(kaya_core::remote::peer_agent_access::RemoteReadOutput {
                text: "screen".into(),
                truncated: false,
            })
        }

        async fn read_report(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Ok(kaya_core::remote::peer_agent_access::RemoteReadOutput {
                text: "report".into(),
                truncated: false,
            })
        }

        async fn write_input(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _input: kaya_core::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteWriteOutcome, PeerErrorCode>
        {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(
                kaya_core::remote::peer_agent_access::RemoteWriteOutcome::Ok {
                    duplicate_warning: None,
                },
            )
        }

        async fn answer_menu(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), PeerErrorCode> {
            Ok(())
        }

        async fn send_grant_decision(
            &self,
            device_id: &str,
            grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            approved: bool,
        ) -> Result<(), String> {
            self.decisions
                .lock()
                .push((device_id.into(), grant_id.into(), approved));
            Ok(())
        }

        fn lookup_grant_origin(
            &self,
            device_id: &str,
            grant_id: &str,
        ) -> Option<kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot> {
            self.origins
                .lock()
                .get(&remote_pending_key(device_id, grant_id))
                .cloned()
        }
    }

    /// 回归锁（#18b）：未点击的飞书授权卡（包括原生 IM 回合与经 `build_mirror_sink` 发出的桌面镜像回合）
    /// 在 B 端/桌面端批准、拒绝、过期或写入失败时，均须通过发卡钩子登记的 `open_message_id`
    /// 完成终态 PATCH；桌面镜像起源必须零 IM 补回合，原生飞书起源 Approved 必须返回带代际钉死的续跑。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn unclicked_feishu_native_and_mirrored_desktop_cards_patch_on_resolution() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        // 1. 桌面镜像回合：经真实 build_mirror_sink -> spawn_writer_with_grant_hook -> FeishuRemoteGrantCardHook
        //    自动把 open_message_id 写入 RuntimeHandle.remote_pending；用户从未点击飞书卡片，
        //    但在 B 端/桌面端完成决议 → 必须 PATCH 卡片终态且零 IM 补回合。
        for (grant_id, msg_id, resolution, expected_substr) in [
            (
                "g-unclicked-desk-ok",
                "om_mirror_ok",
                PeerGrantResolution::Approved,
                "✅ Approved:",
            ),
            (
                "g-unclicked-desk-exp",
                "om_mirror_exp",
                PeerGrantResolution::Expired,
                "⚠️ Remote authorization expired:",
            ),
            (
                "g-unclicked-desk-fail",
                "om_mirror_fail",
                PeerGrantResolution::WriteFailed {
                    code: PeerErrorCode::StaleInstance,
                },
                "⚠️ Remote write failed (stale_instance):",
            ),
        ] {
            let transport_concrete = Arc::new(SpyGrantCardTransport::new(Some(msg_id)));
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let state = state_with_runtime(
                &dir,
                Some(("feishu:oc_mirror_unclicked", "conv-desk-1")),
                Some("feishu:oc_mirror_unclicked"),
                transport.clone(),
            )
            .await;
            let binding = state.mirror_on_turn_start("conv-desk-1").await.unwrap();
            let sink = build_mirror_sink(&state, &binding, true)
                .await
                .expect("feishu mirror sink");
            sink.emit(kaya_core::llm::events::LlmEvent::TuiControlGrantRequested {
                conversation_id: "conv-desk-1".into(),
                tab_id: "tab-desk-u1".into(),
                agent_id: "claude-code".into(),
                pid: 0,
                grant_id: Some(grant_id.into()),
                device_id: Some(dev_id.into()),
                device_name: Some("RemoteBox".into()),
                generation: Some("33:1".into()),
                preview: Some("cargo test".into()),
                ts: 0,
            });
            sink.emit(kaya_core::llm::events::LlmEvent::ChatFinished {
                conversation_id: "conv-desk-1".into(),
                finish_reason: "stop".into(),
                error: None,
                warnings: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 0,
            });

            let (remote_pending, early_resolved) = {
                let rt = state.inner.runtime.lock().await;
                let h = rt.as_ref().unwrap();
                (h.remote_pending.clone(), h.early_resolved_cards.clone())
            };
            let key = remote_pending_key(dev_id, grant_id);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                if remote_pending
                    .lock()
                    .get(&key)
                    .and_then(|c| c.open_message_id.as_deref())
                    == Some(msg_id)
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "build_mirror_sink 必须经 FeishuRemoteGrantCardHook 把 open_message_id 登记进共享 remote_pending"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let resume = resolve_remote_card_notice_with_early(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: grant_id.into(),
                        device_id: dev_id.into(),
                        pane_id: "tab-desk-u1".into(),
                        agent_id: "claude-code".into(),
                        generation: "33:1".into(),
                        resolution,
                        origin_kind: Some("desktop_llm"),
                    },
                    origin: Some(RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-desk-1".into(),
                    }),
                },
                &["ou_owner".into()],
                "en",
                None,
                &transport,
                &remote_pending,
                Some(&early_resolved),
            )
            .await;

            assert!(resume.is_none(), "桌面镜像授权不得触发 IM 补回合");
            let patched = transport_concrete.patched.lock().clone();
            assert_eq!(patched.len(), 1, "未点击的镜像卡也必须 PATCH 为终态");
            assert_eq!(patched[0].0, "oc_mirror_unclicked");
            assert_eq!(patched[0].1, msg_id);
            assert!(patched[0].2.contains(expected_substr));
        }

        // 2. 原生飞书回合：经钩子发卡后从未在飞书点击，在 B 端直接批准 →
        //    必须 PATCH 原飞书卡片，且以 allowlist 机主身份返回带 remote_target_pin 的续跑。
        let transport_concrete = Arc::new(SpyGrantCardTransport::new(Some("om_native_unclicked")));
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved.clone(),
            transport.clone(),
        );
        let meta = RemoteGrantCardMeta {
            grant_id: "g-native-unclicked".into(),
            device_id: dev_id.into(),
            pane_id: "tab-native-1".into(),
            agent_id: "codex".into(),
            generation: "44:2".into(),
            conversation_id: Some("conv-fs-native".into()),
        };
        hook.on_sending("oc_native", &meta);
        hook.on_sent("oc_native", &meta, "om_native_unclicked".into());

        let resume = resolve_remote_card_notice_with_early(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-native-unclicked".into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-native-1".into(),
                    agent_id: "codex".into(),
                    generation: "44:2".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-fs-native".into(),
                    chat_id: "oc_native".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
            Some(&early_resolved),
        )
        .await
        .expect("未点击但已在 B 端批准的飞书原生授权必须触发续跑");

        assert_eq!(resume.chat_id, "oc_native");
        assert_eq!(resume.sender, "ou_owner");
        assert_eq!(
            resume.remote_target_pin,
            Some(PinnedRemoteTarget {
                device_id: dev_id.into(),
                pane_id: "tab-native-1".into(),
                agent_id: "codex".into(),
                generation: "44:2".into(),
            })
        );
        let patched = transport_concrete.patched.lock().clone();
        assert_eq!(patched.len(), 1);
        assert_eq!(patched[0].0, "oc_native");
        assert_eq!(patched[0].1, "om_native_unclicked");
        assert!(patched[0].2.starts_with("✅ Approved:"));
    }

    /// 回归锁（#18b 早到结算竞态）：`resolve_remote_card_notice_with_early` 在发卡 HTTP 返回
    /// `message_id`（`on_sent`）之前到达时，把终态写入 `early_resolved_cards`；
    /// `on_sent` 随后到达必须立即 PATCH 该卡片终态，并清理暂存表。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn early_resolution_before_on_sent_patches_card_immediately_when_message_id_arrives() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved.clone(),
            transport.clone(),
        );
        let meta = RemoteGrantCardMeta {
            grant_id: "g-early-race".into(),
            device_id: dev_id.into(),
            pane_id: "tab-race".into(),
            agent_id: "claude-code".into(),
            generation: "55:1".into(),
            conversation_id: Some("conv-race".into()),
        };

        // 1. 发卡前预登记（open_message_id = None）。
        hook.on_sending("oc_race", &meta);
        assert!(remote_pending
            .lock()
            .get(&remote_pending_key(dev_id, "g-early-race"))
            .is_some_and(|c| c.open_message_id.is_none()));

        // 2. HTTP 尚未返回前，B 端已完成拒绝结算。
        let resume = resolve_remote_card_notice_with_early(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-early-race".into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-race".into(),
                    agent_id: "claude-code".into(),
                    generation: "55:1".into(),
                    resolution: PeerGrantResolution::Denied,
                    origin_kind: Some("desktop_llm"),
                },
                origin: Some(RemoteGrantOrigin::Desktop {
                    conversation_id: "conv-race".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
            Some(&early_resolved),
        )
        .await;
        assert!(resume.is_none());
        assert!(
            transport_concrete.patched.lock().is_empty(),
            "尚无 message_id，此时不能调用 resolve_card_action"
        );
        assert_eq!(early_resolved.lock().len(), 1);

        // 3. 发卡 HTTP 返回 message_id → on_sent 立即消费 early_resolved_cards 并发起 PATCH。
        hook.on_sent("oc_race", &meta, "om_late_id".into());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if transport_concrete.patched.lock().len() == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "on_sent 必须在收到 message_id 后立即 PATCH 早到结算卡片"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let patched = transport_concrete.patched.lock().clone();
        assert_eq!(patched[0].0, "oc_race");
        assert_eq!(patched[0].1, "om_late_id");
        assert!(patched[0].2.starts_with("🚫 Denied:"));
        assert!(early_resolved.lock().is_empty());
        assert!(remote_pending.lock().is_empty());

        // 4. on_send_failed：未点击卡片发卡失败自动清理，已点击条目不得误删。
        let meta_fail = RemoteGrantCardMeta {
            grant_id: "g-send-fail".into(),
            device_id: dev_id.into(),
            pane_id: "tab-fail".into(),
            agent_id: "claude-code".into(),
            generation: "55:2".into(),
            conversation_id: None,
        };
        hook.on_sending("oc_race", &meta_fail);
        assert_eq!(remote_pending.lock().len(), 1);
        hook.on_send_failed("oc_race", &meta_fail);
        assert!(remote_pending.lock().is_empty());
    }

    /// 回归锁（#18c Check 1）：未预登记、跨 chat 重放、消息 ID 失配、五元组失配或会话已切换的卡片点击，
    /// 全部必须在调用 `bridge.send_grant_decision` 之前拒绝（B 端零调用）。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn remote_card_click_rejects_cross_chat_switched_conv_and_missing_pending_before_b_side()
    {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let (grants, edit_grants, writers) = card_test_stores();
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let bridge = OriginAwareRemoteBridge::new();
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let iat = chrono::Utc::now().timestamp();

        let make_fp = |grant_id: &str, pane_id: &str, agent_id: &str, generation: &str| {
            serde_json::json!({
                "t": "tw",
                "grant_id": grant_id,
                "device_id": dev_id,
                "pane_id": pane_id,
                "agent_id": agent_id,
                "generation": generation,
                "d": "allow",
                "iat": iat
            })
            .to_string()
        };

        // Case 1: remote_pending 中无记录（未由本实例发出）→ 拒绝，0 B 端调用。
        assert!(dispatch_card_action_internal(
            CardAction {
                token: Some("tok-missing".into()),
                open_message_id: Some("om_unknown".into()),
                open_chat_id: Some("oc_orig".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: make_fp("g-unknown", "tab-1", "claude-code", "10:1"),
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
            Some("conv-orig".into()),
            true,
        )
        .await
        .is_none());
        assert!(bridge.decisions.lock().is_empty());

        // 预登记合法卡片：chat = oc_orig, conv = conv-orig, msg = om_orig。
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved,
            transport.clone(),
        );
        let meta = RemoteGrantCardMeta {
            grant_id: "g-check1".into(),
            device_id: dev_id.into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            conversation_id: Some("conv-orig".into()),
        };
        hook.on_sending("oc_orig", &meta);
        hook.on_sent("oc_orig", &meta, "om_orig".into());

        // Case 2: 跨 chat 重放/转发（oc_other != oc_orig）→ 拒绝，0 B 端调用。
        assert!(dispatch_card_action_internal(
            CardAction {
                token: Some("tok-cross-chat".into()),
                open_message_id: Some("om_orig".into()),
                open_chat_id: Some("oc_other".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: make_fp("g-check1", "tab-1", "claude-code", "10:1"),
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
            Some("conv-orig".into()),
            true,
        )
        .await
        .is_none());
        assert!(
            bridge.decisions.lock().is_empty(),
            "跨 chat 卡片点击绝不得触碰 B 端"
        );

        // Case 3: 消息 ID 不匹配 → 拒绝，0 B 端调用。
        assert!(dispatch_card_action_internal(
            CardAction {
                token: Some("tok-bad-msg".into()),
                open_message_id: Some("om_forged".into()),
                open_chat_id: Some("oc_orig".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: make_fp("g-check1", "tab-1", "claude-code", "10:1"),
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
            Some("conv-orig".into()),
            true,
        )
        .await
        .is_none());
        assert!(bridge.decisions.lock().is_empty());

        // Case 4: 五元组篡改（generation 改为 99:9）→ 拒绝，0 B 端调用。
        assert!(dispatch_card_action_internal(
            CardAction {
                token: Some("tok-bad-gen".into()),
                open_message_id: Some("om_orig".into()),
                open_chat_id: Some("oc_orig".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: make_fp("g-check1", "tab-1", "claude-code", "99:9"),
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
            Some("conv-orig".into()),
            true,
        )
        .await
        .is_none());
        assert!(bridge.decisions.lock().is_empty());

        // Case 5: /new 或会话切换（bound_conversation_id = conv-new != conv-orig）→
        // 拒绝且向用户推送会话切换提示，0 B 端调用。
        assert!(dispatch_card_action_internal(
            CardAction {
                token: Some("tok-conv-switched".into()),
                open_message_id: Some("om_orig".into()),
                open_chat_id: Some("oc_orig".into()),
                operator_open_id: "ou_owner".into(),
                fingerprint: make_fp("g-check1", "tab-1", "claude-code", "10:1"),
            },
            &["ou_owner".into()],
            "en",
            None,
            &grants,
            &edit_grants,
            &writers,
            &transport,
            &card_dedup,
            Some(&bridge),
            Some(&remote_pending),
            Some("conv-new".into()),
            true,
        )
        .await
        .is_none());
        assert!(
            bridge.decisions.lock().is_empty(),
            "会话切换后的旧卡片点击绝不得在 B 端批准"
        );
        assert!(
            transport_concrete
                .pushes
                .lock()
                .iter()
                .any(|(c, t)| c == "oc_orig" && t.contains("conversation was reset or switched")),
            "会话切换拒绝时应推送友好提示: {:?}",
            *transport_concrete.pushes.lock()
        );
    }

    /// 回归锁（#18c Check 2）：经 `bridge.lookup_grant_origin` 复核 origin 快照，
    /// 伪造的 TodoDock / DirectSlash / UnsupportedChannel 回调以及 origin 会话/chat 失配，
    /// 即便 `remote_pending` 已被预置也必须在调用 `send_grant_decision` 前拒绝（0 B 端调用）。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn remote_card_click_rejects_forged_non_card_origins_via_bridge_lookup_before_b_side() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let (grants, edit_grants, writers) = card_test_stores();
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let bridge = OriginAwareRemoteBridge::new();
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved,
            transport.clone(),
        );
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let iat = chrono::Utc::now().timestamp();

        let forbidden_cases = [
            (
                "g-forged-todo",
                "tok-forged-todo",
                RemoteGrantOrigin::TodoDock {
                    todo_id: "todo-7".into(),
                },
                "oc_chat",
                Some("conv-1"),
            ),
            (
                "g-forged-slash",
                "tok-forged-slash",
                RemoteGrantOrigin::DirectSlash {
                    conversation_id: Some("conv-1".into()),
                },
                "oc_chat",
                Some("conv-1"),
            ),
            (
                "g-forged-unsup",
                "tok-forged-unsup",
                RemoteGrantOrigin::UnsupportedChannel,
                "oc_chat",
                Some("conv-1"),
            ),
            // Feishu origin chat_id 与卡片回调 chat_id 不一致
            (
                "g-origin-chat-mm",
                "tok-origin-chat-mm",
                RemoteGrantOrigin::Feishu {
                    chat_id: "oc_real_origin".into(),
                    conversation_id: "conv-1".into(),
                },
                "oc_chat",
                Some("conv-1"),
            ),
            // Desktop origin conversation_id 与当前绑定会话不一致
            (
                "g-desk-conv-mm",
                "tok-desk-conv-mm",
                RemoteGrantOrigin::Desktop {
                    conversation_id: "conv-real-desktop".into(),
                },
                "oc_chat",
                Some("conv-1"),
            ),
        ];

        for (grant_id, tok, origin, chat_id, bound_conv) in forbidden_cases {
            let meta = RemoteGrantCardMeta {
                grant_id: grant_id.into(),
                device_id: dev_id.into(),
                pane_id: "tab-sec".into(),
                agent_id: "claude-code".into(),
                generation: "12:1".into(),
                conversation_id: bound_conv.map(str::to_owned),
            };
            hook.on_sending(chat_id, &meta);
            hook.on_sent(chat_id, &meta, format!("om_{grant_id}"));
            bridge.insert_origin(
                kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot {
                    grant_id: grant_id.into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-sec".into(),
                    agent_id: "claude-code".into(),
                    generation: "12:1".into(),
                    origin,
                },
            );
            let fp = serde_json::json!({
                "t": "tw",
                "grant_id": grant_id,
                "device_id": dev_id,
                "pane_id": "tab-sec",
                "agent_id": "claude-code",
                "generation": "12:1",
                "d": "allow",
                "iat": iat
            })
            .to_string();
            assert!(dispatch_card_action_internal(
                CardAction {
                    token: Some(tok.into()),
                    open_message_id: Some(format!("om_{grant_id}")),
                    open_chat_id: Some(chat_id.into()),
                    operator_open_id: "ou_owner".into(),
                    fingerprint: fp,
                },
                &["ou_owner".into()],
                "en",
                None,
                &grants,
                &edit_grants,
                &writers,
                &transport,
                &card_dedup,
                Some(&bridge),
                Some(&remote_pending),
                bound_conv.map(str::to_owned),
                true,
            )
            .await
            .is_none());
        }
        assert!(
            bridge.decisions.lock().is_empty(),
            "非法或失配 origin 的卡片回调绝不得调用 send_grant_decision"
        );
    }

    /// 回归锁（#18a 正向白名单）：`None`（非 `im_channel`）、`UnsupportedChannel`、
    /// `"unsupported_channel"` 等来源一律 `allow_im_resume = false`（绝不触发 IM 续跑）；
    /// 仅正表内的 Feishu / `im_channel` 才允许续跑。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn resolve_remote_card_notice_enforces_positive_allowlist_for_im_resume() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        let denied_cases: &[(&str, Option<RemoteGrantOrigin>, Option<&'static str>)] = &[
            ("g-wl-none-none", None, None),
            ("g-wl-none-unsup", None, Some("unsupported_channel")),
            ("g-wl-none-unknown", None, Some("unknown_origin")),
            (
                "g-wl-unsup-im",
                Some(RemoteGrantOrigin::UnsupportedChannel),
                Some("im_channel"),
            ),
            (
                "g-wl-unsup-none",
                Some(RemoteGrantOrigin::UnsupportedChannel),
                None,
            ),
            (
                "g-wl-feishu-desk-kind",
                Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-1".into(),
                    chat_id: "oc_wl".into(),
                }),
                Some("desktop_llm"),
            ),
            (
                "g-wl-feishu-unsup-kind",
                Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-1".into(),
                    chat_id: "oc_wl".into(),
                }),
                Some("unsupported_channel"),
            ),
        ];

        for (grant_id, origin, origin_kind) in denied_cases {
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
            let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
            let hook = FeishuRemoteGrantCardHook::for_test(
                remote_pending.clone(),
                early_resolved,
                transport.clone(),
            );
            let meta = RemoteGrantCardMeta {
                grant_id: (*grant_id).into(),
                device_id: dev_id.into(),
                pane_id: "tab-wl".into(),
                agent_id: "claude-code".into(),
                generation: "1:1".into(),
                conversation_id: Some("conv-1".into()),
            };
            hook.on_sending("oc_wl", &meta);
            hook.on_sent("oc_wl", &meta, format!("om_{grant_id}"));

            let resume = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: (*grant_id).into(),
                        device_id: dev_id.into(),
                        pane_id: "tab-wl".into(),
                        agent_id: "claude-code".into(),
                        generation: "1:1".into(),
                        resolution: PeerGrantResolution::Approved,
                        origin_kind: *origin_kind,
                    },
                    origin: origin.clone(),
                },
                &["ou_owner".into()],
                "en",
                None,
                &transport,
                &remote_pending,
            )
            .await;

            assert!(
                resume.is_none(),
                "白名单外来源 ({grant_id}) 绝不得触发 IM 续跑"
            );
            assert_eq!(
                transport_concrete.patched.lock().len(),
                1,
                "已发出的飞书卡仍须 PATCH 为终态 ({grant_id})"
            );
        }

        // 正向白名单对照：(None, Some("im_channel")) 且命中已发卡上下文 → 允许续跑。
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved,
            transport.clone(),
        );
        let meta = RemoteGrantCardMeta {
            grant_id: "g-wl-im-ok".into(),
            device_id: dev_id.into(),
            pane_id: "tab-wl".into(),
            agent_id: "claude-code".into(),
            generation: "1:1".into(),
            conversation_id: Some("conv-1".into()),
        };
        hook.on_sending("oc_wl", &meta);
        hook.on_sent("oc_wl", &meta, "om_wl_ok".into());
        let resume = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-wl-im-ok".into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-wl".into(),
                    agent_id: "claude-code".into(),
                    generation: "1:1".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: None,
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
        )
        .await;
        assert!(resume.is_some());
    }

    /// 回归锁（#18b）：失配的 `resolve_remote_card_notice` 绝不能驱逐 `remote_pending` 中合法的待决卡，
    /// 随后到达的合法结算通知仍能完成 PATCH 与续跑。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn mismatched_resolve_notice_does_not_evict_valid_pending_card() {
        let _lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let hook = FeishuRemoteGrantCardHook::for_test(
            remote_pending.clone(),
            early_resolved,
            transport.clone(),
        );
        let meta = RemoteGrantCardMeta {
            grant_id: "g-keep-pending".into(),
            device_id: dev_id.into(),
            pane_id: "tab-real".into(),
            agent_id: "claude-code".into(),
            generation: "7:1".into(),
            conversation_id: Some("conv-real".into()),
        };
        hook.on_sending("oc_real", &meta);
        hook.on_sent("oc_real", &meta, "om_real".into());

        // 发送多条失配通知（wrong generation / wrong pane / wrong origin chat_id）。
        for (pane, gen, origin_chat) in [
            ("tab-real", "99:9", "oc_real"),
            ("tab-fake", "7:1", "oc_real"),
            ("tab-real", "7:1", "oc_other"),
        ] {
            let res = resolve_remote_card_notice(
                RemoteGrantResolvedNotice {
                    payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                        grant_id: "g-keep-pending".into(),
                        device_id: dev_id.into(),
                        pane_id: pane.into(),
                        agent_id: "claude-code".into(),
                        generation: gen.into(),
                        resolution: PeerGrantResolution::Approved,
                        origin_kind: Some("im_channel"),
                    },
                    origin: Some(RemoteGrantOrigin::Feishu {
                        conversation_id: "conv-real".into(),
                        chat_id: origin_chat.into(),
                    }),
                },
                &["ou_owner".into()],
                "en",
                None,
                &transport,
                &remote_pending,
            )
            .await;
            assert!(res.is_none());
            assert!(
                remote_pending
                    .lock()
                    .contains_key(&remote_pending_key(dev_id, "g-keep-pending")),
                "失配通知绝不能把合法待决卡从 remote_pending 驱逐"
            );
        }
        assert!(transport_concrete.patched.lock().is_empty());

        // 合法通知随后到达，仍能正常 PATCH 并返回续跑。
        let ok = resolve_remote_card_notice(
            RemoteGrantResolvedNotice {
                payload: crate::peer_tauri::bridge::PeerGrantResolvedPayload {
                    grant_id: "g-keep-pending".into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-real".into(),
                    agent_id: "claude-code".into(),
                    generation: "7:1".into(),
                    resolution: PeerGrantResolution::Approved,
                    origin_kind: Some("im_channel"),
                },
                origin: Some(RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-real".into(),
                    chat_id: "oc_real".into(),
                }),
            },
            &["ou_owner".into()],
            "en",
            None,
            &transport,
            &remote_pending,
        )
        .await;
        assert!(ok.is_some());
        assert_eq!(transport_concrete.patched.lock().len(), 1);
        assert_eq!(transport_concrete.patched.lock()[0].1, "om_real");
        assert!(remote_pending.lock().is_empty());
    }

    /// 回归锁（#9-Rust IM 端）：远程 `CardGrantResume` 在续跑回合前必须把 `cfg.remote_bridge`
    /// 包装为 `GenerationPinnedRemoteBridge`；若对端换代为 gen-2，续跑回合内任何解析/写入
    /// 立即返回 `StaleInstance`，绝不误写新实例。
    #[tokio::test]
    async fn remote_card_grant_resume_pins_remote_bridge_generation() {
        use kaya_core::remote::peer_agent_access::{RemoteWriteInput, TargetResolution};
        use kaya_core::remote::peer_protocol::{
            PeerAccessMode, PeerAgentEventKind, PeerAgentEventV2,
        };

        let dir = tempfile::tempdir().unwrap();
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let bridge = Arc::new(OriginAwareRemoteBridge::new());
        let make_ev = |generation: &str| PeerAgentEventV2 {
            pane_id: "tab-pin".into(),
            agent_id: "claude-code".into(),
            generation: generation.into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Control,
            excerpt: None,
            cwd: Some("/work/repo".into()),
            project: Some("repo".into()),
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        };
        assert!(bridge
            .registry
            .apply_event(dev_id, "RemoteMac", &make_ev("10:1"), 1_000));

        let mut cfg = dispatch_test_cfg(dir.path().to_string_lossy().into_owned());
        cfg.remote_bridge = Some(bridge.clone());
        let resume = CardGrantResume {
            chat_id: "oc_pin".into(),
            sender: "ou_owner".into(),
            text: "[host] retry".into(),
            write_watch: None,
            remote_grant_id: Some(remote_pending_key(dev_id, "g-pin")),
            expected_conversation_id: Some("conv-pin".into()),
            remote_target_pin: Some(PinnedRemoteTarget {
                device_id: dev_id.into(),
                pane_id: "tab-pin".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
            }),
            captured_account_epoch: None,
            captured_binding_epoch: None,
        };

        pin_turn_cfg_for_resume(&mut cfg, &resume);
        let pinned = cfg.remote_bridge.as_ref().expect("pinned bridge");

        // gen=10:1 正常命中并写入。
        let entry_gen1 = match pinned.resolve_remote("tab-pin", Some(dev_id)) {
            TargetResolution::Remote(entry) => *entry,
            other => panic!("expected Remote for gen-1, got {other:?}"),
        };
        assert!(pinned
            .write_input(
                &entry_gen1,
                RemoteWriteInput {
                    text: Some("ok".into()),
                    key: None,
                    submit: true,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Feishu {
                        conversation_id: "conv-pin".into(),
                        chat_id: "oc_pin".into(),
                    },
                },
            )
            .await
            .is_ok());
        assert_eq!(bridge.writes.load(Ordering::SeqCst), 1);

        // 对端换代至 10:2 → 续跑桥接立即以 StaleInstance 拒绝。
        assert!(bridge
            .registry
            .apply_event(dev_id, "RemoteMac", &make_ev("10:2"), 2_000));
        assert_eq!(
            pinned.resolve_remote("tab-pin", Some(dev_id)),
            TargetResolution::StaleInstance
        );
        assert_eq!(
            pinned
                .write_input(
                    &entry_gen1,
                    RemoteWriteInput {
                        text: Some("stale".into()),
                        key: None,
                        submit: true,
                        queue_on_grant: false,
                        origin: RemoteGrantOrigin::Feishu {
                            conversation_id: "conv-pin".into(),
                            chat_id: "oc_pin".into(),
                        },
                    },
                )
                .await
                .unwrap_err(),
            PeerErrorCode::StaleInstance
        );
        assert_eq!(
            bridge.writes.load(Ordering::SeqCst),
            1,
            "换代后续跑桥接绝不得向新实例写入"
        );
    }

    // ─── #18 Window (a) & Window (b) 确定性回归测试（零固定 sleep）──────────

    /// 支持 `check_grant_decision_paid_access` 与 `try_send_grant_decision_sync` 的确定性桥接桩，
    /// 同时捕获透传给同步发送入口的 `extra_guard` 供测试验证队列发前取消语义。
    struct SyncDecisionSpyBridge {
        origins: StdMutex<
            HashMap<
                (String, String),
                kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot,
            >,
        >,
        sync_calls: StdMutex<Vec<(String, String, bool)>>,
        async_calls: StdMutex<Vec<(String, String, bool)>>,
        captured_guards: StdMutex<Vec<Arc<dyn Fn() -> bool + Send + Sync>>>,
        paid_checks: AtomicUsize,
    }

    impl SyncDecisionSpyBridge {
        fn new() -> Self {
            Self {
                origins: StdMutex::new(HashMap::new()),
                sync_calls: StdMutex::new(Vec::new()),
                async_calls: StdMutex::new(Vec::new()),
                captured_guards: StdMutex::new(Vec::new()),
                paid_checks: AtomicUsize::new(0),
            }
        }

        fn insert_origin(
            &self,
            snap: kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot,
        ) {
            self.origins
                .lock()
                .insert((snap.device_id.clone(), snap.grant_id.clone()), snap);
        }

        fn total_decisions(&self) -> usize {
            self.sync_calls.lock().len() + self.async_calls.lock().len()
        }
    }

    #[async_trait]
    impl RemoteAgentBridge for SyncDecisionSpyBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<kaya_core::remote::peer_agent_access::RemoteAgentEntry> {
            vec![]
        }
        fn resolve_remote(
            &self,
            _pane_id: &str,
            _device_id: Option<&str>,
        ) -> kaya_core::remote::peer_agent_access::TargetResolution {
            kaya_core::remote::peer_agent_access::TargetResolution::NotFound
        }
        async fn read_screen(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn read_report(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn write_input(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _input: kaya_core::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteWriteOutcome, PeerErrorCode>
        {
            Err(PeerErrorCode::Internal)
        }
        async fn answer_menu(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn send_grant_decision(
            &self,
            device_id: &str,
            grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            approved: bool,
        ) -> Result<(), String> {
            self.async_calls
                .lock()
                .push((device_id.into(), grant_id.into(), approved));
            Ok(())
        }
        async fn check_grant_decision_paid_access(&self, _approved: bool) -> Result<(), String> {
            self.paid_checks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn try_send_grant_decision_sync(
            &self,
            device_id: &str,
            grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            approved: bool,
            extra_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        ) -> Option<Result<(), String>> {
            if let Some(ref g) = extra_guard {
                if !g() {
                    return Some(Err("pre_send_guard_rejected".into()));
                }
                self.captured_guards.lock().push(g.clone());
            }
            self.sync_calls
                .lock()
                .push((device_id.into(), grant_id.into(), approved));
            Some(Ok(()))
        }
        fn lookup_grant_origin(
            &self,
            device_id: &str,
            grant_id: &str,
        ) -> Option<kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot> {
            self.origins
                .lock()
                .get(&(device_id.to_owned(), grant_id.to_owned()))
                .cloned()
        }
    }

    #[derive(Default)]
    struct CapturingPeerSender {
        frames: StdMutex<Vec<(String, kaya_core::remote::peer_protocol::PeerFrameV2)>>,
        guards: StdMutex<Vec<Arc<dyn Fn() -> bool + Send + Sync>>>,
    }

    impl kaya_core::remote::peer_sender::PeerSender for CapturingPeerSender {
        fn send_to(
            &self,
            target_device_id: &str,
            frame: kaya_core::remote::peer_protocol::PeerFrameV2,
        ) {
            self.frames
                .lock()
                .push((target_device_id.to_owned(), frame));
        }

        fn send_to_checked(
            &self,
            target_device_id: &str,
            frame: kaya_core::remote::peer_protocol::PeerFrameV2,
            guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        ) -> Result<(), String> {
            if let Some(ref g) = guard {
                if !g() {
                    return Err("pre_send_guard_rejected".into());
                }
                self.guards.lock().push(g.clone());
            }
            self.frames
                .lock()
                .push((target_device_id.to_owned(), frame));
            Ok(())
        }
    }

    /// 在 `handle_inbound` 步骤 3（sessions.lock 校验）之后、步骤 4（`append_message_with_guard`）
    /// 之前经 `situation_text_for -> list_agents` 确定性触发回调的桥接桩。
    struct ListAgentsHookBridge {
        on_list: Arc<dyn Fn() + Send + Sync>,
    }

    #[async_trait]
    impl RemoteAgentBridge for ListAgentsHookBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }
        fn list_agents(
            &self,
            _device_id: Option<&str>,
        ) -> Vec<kaya_core::remote::peer_agent_access::RemoteAgentEntry> {
            (self.on_list)();
            vec![]
        }
        fn resolve_remote(
            &self,
            _pane_id: &str,
            _device_id: Option<&str>,
        ) -> kaya_core::remote::peer_agent_access::TargetResolution {
            kaya_core::remote::peer_agent_access::TargetResolution::NotFound
        }
        async fn read_screen(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn read_report(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn write_input(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _input: kaya_core::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteWriteOutcome, PeerErrorCode>
        {
            Err(PeerErrorCode::Internal)
        }
        async fn answer_menu(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn send_grant_decision(
            &self,
            _device_id: &str,
            _grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            _approved: bool,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    /// 回归锁（#18 Window a1）：卡片审批在 `check_grant_decision_paid_access` 异步间隙内发生
    /// 会话迁移（`conv-old -> conv-new`）时，最终原子临界区必须拒绝向 B 端发帧，并向用户推送会话切换提示。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn window_a1_session_migrated_during_paid_gate_blocks_decision_and_notifies_user() {
        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, _abort_flags, _convs) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let (grants, edit_grants, writers) = card_test_stores();
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
        let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let remote_card_epochs: RemoteCardEpochMap = Arc::new(StdMutex::new(HashMap::new()));
        let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let account_epoch = Arc::new(AtomicU64::new(0));
        let binding_epoch = Arc::new(AtomicU64::new(0));
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let chat_id = "oc_win_a1";
        let chat_key = session_key(ChannelKind::Feishu, chat_id);
        sessions.lock().await.put(&chat_key, "conv-old".into());

        let hook = FeishuRemoteGrantCardHook {
            remote_pending: remote_pending.clone(),
            remote_card_epochs: remote_card_epochs.clone(),
            early_resolved_cards: early_resolved,
            transport: transport.clone(),
            account_epoch: account_epoch.clone(),
            session_binding_epoch: binding_epoch.clone(),
        };
        let meta = RemoteGrantCardMeta {
            grant_id: "g-win-a1".into(),
            device_id: dev_id.into(),
            pane_id: "tab-a1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            conversation_id: Some("conv-old".into()),
        };
        hook.on_sending(chat_id, &meta);
        hook.on_sent(chat_id, &meta, "om_win_a1".into());

        let bridge = Arc::new(SyncDecisionSpyBridge::new());
        bridge.insert_origin(
            kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot {
                grant_id: "g-win-a1".into(),
                device_id: dev_id.into(),
                pane_id: "tab-a1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin: RemoteGrantOrigin::Feishu {
                    conversation_id: "conv-old".into(),
                    chat_id: chat_id.into(),
                },
            },
        );

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let entered_c = entered.clone();
        let release_c = release.clone();
        let live_guard = RemoteCardLiveGuard {
            kind: ChannelKind::Feishu,
            sessions: sessions.clone(),
            shutdown: shutdown_rx,
            account_epoch,
            session_binding_epoch: binding_epoch,
            remote_card_epochs: Some(remote_card_epochs),
            after_paid_access_hook: Some(Arc::new(move || {
                let entered = entered_c.clone();
                let release = release_c.clone();
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                })
            })),
        };

        let iat = chrono::Utc::now().timestamp();
        let fp = serde_json::json!({
            "t": "tw",
            "grant_id": "g-win-a1",
            "device_id": dev_id,
            "pane_id": "tab-a1",
            "agent_id": "claude-code",
            "generation": "10:1",
            "d": "allow",
            "iat": iat
        })
        .to_string();

        let bridge_task = bridge.clone();
        let transport_task = transport.clone();
        let remote_pending_task = remote_pending.clone();
        let handle = tokio::spawn(async move {
            dispatch_card_action_internal_guarded(
                CardAction {
                    token: Some("tok-win-a1".into()),
                    open_message_id: Some("om_win_a1".into()),
                    open_chat_id: Some(chat_id.into()),
                    operator_open_id: "ou_owner".into(),
                    fingerprint: fp,
                },
                &["ou_owner".into()],
                "en",
                None,
                &grants,
                &edit_grants,
                &writers,
                &transport_task,
                &card_dedup,
                Some(bridge_task.as_ref()),
                Some(&remote_pending_task),
                None,
                true,
                Some(&live_guard),
            )
            .await
        });

        // 确定性等待：卡片审批恰好停在 paid_gate 与最终原子临界区之间。
        entered.notified().await;
        assert_eq!(bridge.paid_checks.load(Ordering::SeqCst), 1);
        assert_eq!(bridge.total_decisions(), 0);
        // 在异步间隙把会话从 conv-old 迁移至 conv-new。
        sessions.lock().await.put(&chat_key, "conv-new".into());
        release.notify_one();

        let res = handle.await.unwrap();
        assert!(res.is_none());
        assert_eq!(
            bridge.total_decisions(),
            0,
            "Window (a1)：会话迁移后绝不得向 B 端发送任何授权裁决帧"
        );
        let pushes = transport_concrete.pushes.lock().clone();
        assert!(
            pushes
                .iter()
                .any(|(c, t)| c == chat_id && t == conversation_reset_resume_dropped_text("en")),
            "Window (a1) 必须向用户推送会话切换提示，实际: {pushes:?}"
        );
    }

    /// 回归锁（#18 Window a2）：异步间隙内发生账号切换/登出（`account_epoch` 递增）、渠道停机
    /// （`shutdown = true`）或 `remote_pending` 已被清理时，必须零帧出站且静默中止。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn window_a2_account_switch_shutdown_and_pending_removed_during_await_abort_zero_frames()
    {
        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, _abort_flags, _convs) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let chat_id = "oc_win_a2";
        let chat_key = session_key(ChannelKind::Feishu, chat_id);
        sessions.lock().await.put(&chat_key, "conv-old".into());

        enum Mutation {
            AccountEpoch,
            Shutdown,
            RemovePending,
        }

        for (idx, (grant_id, mutation)) in [
            ("g-win-a2-acc", Mutation::AccountEpoch),
            ("g-win-a2-stop", Mutation::Shutdown),
            ("g-win-a2-rem", Mutation::RemovePending),
        ]
        .into_iter()
        .enumerate()
        {
            let (grants, edit_grants, writers) = card_test_stores();
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
            let remote_card_epochs: RemoteCardEpochMap = Arc::new(StdMutex::new(HashMap::new()));
            let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let account_epoch = Arc::new(AtomicU64::new(0));
            let binding_epoch = Arc::new(AtomicU64::new(0));

            let hook = FeishuRemoteGrantCardHook {
                remote_pending: remote_pending.clone(),
                remote_card_epochs: remote_card_epochs.clone(),
                early_resolved_cards: early_resolved,
                transport: transport.clone(),
                account_epoch: account_epoch.clone(),
                session_binding_epoch: binding_epoch.clone(),
            };
            let meta = RemoteGrantCardMeta {
                grant_id: grant_id.into(),
                device_id: dev_id.into(),
                pane_id: "tab-a2".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                conversation_id: Some("conv-old".into()),
            };
            hook.on_sending(chat_id, &meta);
            hook.on_sent(chat_id, &meta, format!("om_{idx}"));

            let bridge = Arc::new(SyncDecisionSpyBridge::new());
            bridge.insert_origin(
                kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot {
                    grant_id: grant_id.into(),
                    device_id: dev_id.into(),
                    pane_id: "tab-a2".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    origin: RemoteGrantOrigin::Feishu {
                        conversation_id: "conv-old".into(),
                        chat_id: chat_id.into(),
                    },
                },
            );

            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let entered_c = entered.clone();
            let release_c = release.clone();
            let live_guard = RemoteCardLiveGuard {
                kind: ChannelKind::Feishu,
                sessions: sessions.clone(),
                shutdown: shutdown_rx,
                account_epoch: account_epoch.clone(),
                session_binding_epoch: binding_epoch,
                remote_card_epochs: Some(remote_card_epochs),
                after_paid_access_hook: Some(Arc::new(move || {
                    let entered = entered_c.clone();
                    let release = release_c.clone();
                    Box::pin(async move {
                        entered.notify_one();
                        release.notified().await;
                    })
                })),
            };

            let iat = chrono::Utc::now().timestamp();
            let fp = serde_json::json!({
                "t": "tw",
                "grant_id": grant_id,
                "device_id": dev_id,
                "pane_id": "tab-a2",
                "agent_id": "claude-code",
                "generation": "10:1",
                "d": "allow",
                "iat": iat
            })
            .to_string();

            let bridge_task = bridge.clone();
            let transport_task = transport.clone();
            let remote_pending_task = remote_pending.clone();
            let handle = tokio::spawn(async move {
                dispatch_card_action_internal_guarded(
                    CardAction {
                        token: Some(format!("tok-win-a2-{idx}")),
                        open_message_id: Some(format!("om_{idx}")),
                        open_chat_id: Some(chat_id.into()),
                        operator_open_id: "ou_owner".into(),
                        fingerprint: fp,
                    },
                    &["ou_owner".into()],
                    "en",
                    None,
                    &grants,
                    &edit_grants,
                    &writers,
                    &transport_task,
                    &card_dedup,
                    Some(bridge_task.as_ref()),
                    Some(&remote_pending_task),
                    None,
                    true,
                    Some(&live_guard),
                )
                .await
            });

            entered.notified().await;
            match mutation {
                Mutation::AccountEpoch => {
                    account_epoch.fetch_add(1, Ordering::SeqCst);
                }
                Mutation::Shutdown => {
                    let _ = shutdown_tx.send(true);
                }
                Mutation::RemovePending => {
                    remote_pending
                        .lock()
                        .remove(&remote_pending_key(dev_id, grant_id));
                }
            }
            release.notify_one();

            assert!(handle.await.unwrap().is_none());
            assert_eq!(
                bridge.total_decisions(),
                0,
                "Window (a2) 变更后绝不得向 B 端发送授权帧 (case={grant_id})"
            );
            assert!(
                transport_concrete.pushes.lock().is_empty(),
                "Window (a2) 停机/切号/移除 pending 必须静默中止 (case={grant_id}): {:?}",
                *transport_concrete.pushes.lock()
            );
        }
    }

    /// 回归锁（#18 Window a3 正向基线 + 真实 PeerBridge + extra_guard 队列发前取消）：
    /// 无并发变更时，`try_send_grant_decision_sync` 与真实 `PeerBridge` 均精确投递一次裁决帧，
    /// 且透传给运输层的 `extra_guard` 在停机 / 切号 / 绑定代际变更时立即翻 false。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn window_a3_positive_baseline_delivers_once_via_sync_spy_and_real_peer_bridge() {
        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, _abort_flags, _convs) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let chat_id = "oc_win_a3";
        let chat_key = session_key(ChannelKind::Feishu, chat_id);
        sessions.lock().await.put(&chat_key, "conv-old".into());

        // Part 1: 经 SyncDecisionSpyBridge 验证 `try_send_grant_decision_sync` 恰好投递 1 次。
        {
            let (grants, edit_grants, writers) = card_test_stores();
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
            let remote_card_epochs: RemoteCardEpochMap = Arc::new(StdMutex::new(HashMap::new()));
            let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let account_epoch = Arc::new(AtomicU64::new(0));
            let binding_epoch = Arc::new(AtomicU64::new(0));

            let hook = FeishuRemoteGrantCardHook {
                remote_pending: remote_pending.clone(),
                remote_card_epochs: remote_card_epochs.clone(),
                early_resolved_cards: early_resolved,
                transport: transport.clone(),
                account_epoch: account_epoch.clone(),
                session_binding_epoch: binding_epoch.clone(),
            };
            let meta = RemoteGrantCardMeta {
                grant_id: "g-win-a3-spy".into(),
                device_id: dev_b.into(),
                pane_id: "tab-a3".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                conversation_id: Some("conv-old".into()),
            };
            hook.on_sending(chat_id, &meta);
            hook.on_sent(chat_id, &meta, "om_a3_spy".into());

            let bridge = Arc::new(SyncDecisionSpyBridge::new());
            bridge.insert_origin(
                kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot {
                    grant_id: "g-win-a3-spy".into(),
                    device_id: dev_b.into(),
                    pane_id: "tab-a3".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    origin: RemoteGrantOrigin::Feishu {
                        conversation_id: "conv-old".into(),
                        chat_id: chat_id.into(),
                    },
                },
            );

            let live_guard = RemoteCardLiveGuard {
                kind: ChannelKind::Feishu,
                sessions: sessions.clone(),
                shutdown: shutdown_rx,
                account_epoch: account_epoch.clone(),
                session_binding_epoch: binding_epoch.clone(),
                remote_card_epochs: Some(remote_card_epochs),
                after_paid_access_hook: None,
            };
            let fp = serde_json::json!({
                "t": "tw",
                "grant_id": "g-win-a3-spy",
                "device_id": dev_b,
                "pane_id": "tab-a3",
                "agent_id": "claude-code",
                "generation": "10:1",
                "d": "allow",
                "iat": chrono::Utc::now().timestamp()
            })
            .to_string();

            assert!(dispatch_card_action_internal_guarded(
                CardAction {
                    token: Some("tok-a3-spy".into()),
                    open_message_id: Some("om_a3_spy".into()),
                    open_chat_id: Some(chat_id.into()),
                    operator_open_id: "ou_owner".into(),
                    fingerprint: fp,
                },
                &["ou_owner".into()],
                "en",
                None,
                &grants,
                &edit_grants,
                &writers,
                &transport,
                &card_dedup,
                Some(bridge.as_ref()),
                Some(&remote_pending),
                None,
                true,
                Some(&live_guard),
            )
            .await
            .is_none());
            assert_eq!(bridge.sync_calls.lock().len(), 1);
            assert!(bridge.async_calls.lock().is_empty());
            assert!(transport_concrete.pushes.lock().is_empty());
            // 校验透传给同步发送的 extra_guard：活态为 true，任一失效条件均立即翻 false。
            let guard = bridge.captured_guards.lock()[0].clone();
            assert!(guard());
            let _ = shutdown_tx.send(true);
            assert!(!guard());
        }

        // Part 2: 经真实 `PeerBridge`（含异步 `paid_gate` 屏障、`PeerShared` 与 `CapturingPeerSender`）
        // 验证正向 1 帧投递以及队列中帧的 `PreSendGuard` 撤销语义。
        {
            use kaya_core::remote::peer_protocol::{
                PeerFrameV2, PeerGrantAction, PeerHelloV2, PEER_PROTOCOL_VERSION,
            };
            let (grants, edit_grants, writers) = card_test_stores();
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let card_dedup = Arc::new(StdMutex::new(CardActionDedup::default()));
            let remote_pending: RemoteCardPendingMap = Arc::new(StdMutex::new(HashMap::new()));
            let remote_card_epochs: RemoteCardEpochMap = Arc::new(StdMutex::new(HashMap::new()));
            let early_resolved: EarlyResolvedCardsMap = Arc::new(StdMutex::new(HashMap::new()));
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let gate = Arc::new(StdMutex::new(shutdown_tx));
            let account_epoch = Arc::new(AtomicU64::new(0));
            let binding_epoch = Arc::new(AtomicU64::new(0));

            let shared = crate::peer_tauri::PeerShared::default();
            shared.registry.upsert_hello(
                dev_b,
                &PeerHelloV2 {
                    device_name: "Peer B".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                },
                1,
            );
            shared.grant_origins.lock().insert(
                (dev_b.into(), "g-win-a3-real".into()),
                crate::peer_tauri::bridge::TrackedRemoteGrantOrigin {
                    grant_id: "g-win-a3-real".into(),
                    device_id: dev_b.into(),
                    pane_id: "tab-a3-real".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    origin: RemoteGrantOrigin::Feishu {
                        conversation_id: "conv-old".into(),
                        chat_id: chat_id.into(),
                    },
                    queue_on_grant: false,
                    created_at: std::time::Instant::now(),
                    expires_at: std::time::Instant::now() + Duration::from_secs(600),
                },
            );
            let sender = Arc::new(CapturingPeerSender::default());
            let paid_entered = Arc::new(tokio::sync::Notify::new());
            let paid_release = Arc::new(tokio::sync::Notify::new());
            let pe = paid_entered.clone();
            let pr = paid_release.clone();
            let paid_gate: crate::peer_tauri::bridge::PaidAccessGate = Arc::new(move || {
                let pe = pe.clone();
                let pr = pr.clone();
                Box::pin(async move {
                    pe.notify_one();
                    pr.notified().await;
                    Ok(())
                })
            });
            let peer_bridge = Arc::new(
                crate::peer_tauri::bridge::PeerBridge::with_paid_gate(
                    "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
                    shared,
                    sender.clone(),
                    paid_gate,
                )
                .with_session_ticket(Arc::new(
                    crate::peer_tauri::SessionRevocationTicket::always_live(),
                )),
            );

            let hook = FeishuRemoteGrantCardHook {
                remote_pending: remote_pending.clone(),
                remote_card_epochs: remote_card_epochs.clone(),
                early_resolved_cards: early_resolved,
                transport: transport.clone(),
                account_epoch: account_epoch.clone(),
                session_binding_epoch: binding_epoch.clone(),
            };
            let meta = RemoteGrantCardMeta {
                grant_id: "g-win-a3-real".into(),
                device_id: dev_b.into(),
                pane_id: "tab-a3-real".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                conversation_id: Some("conv-old".into()),
            };
            hook.on_sending(chat_id, &meta);
            hook.on_sent(chat_id, &meta, "om_a3_real".into());

            let live_guard = RemoteCardLiveGuard {
                kind: ChannelKind::Feishu,
                sessions: sessions.clone(),
                shutdown: shutdown_rx,
                account_epoch: account_epoch.clone(),
                session_binding_epoch: binding_epoch.clone(),
                remote_card_epochs: Some(remote_card_epochs),
                after_paid_access_hook: None,
            };
            let fp = serde_json::json!({
                "t": "tw",
                "grant_id": "g-win-a3-real",
                "device_id": dev_b,
                "pane_id": "tab-a3-real",
                "agent_id": "claude-code",
                "generation": "10:1",
                "d": "allow",
                "iat": chrono::Utc::now().timestamp()
            })
            .to_string();

            let pb_task = peer_bridge.clone();
            let transport_task = transport.clone();
            let pending_task = remote_pending.clone();
            let task = tokio::spawn(async move {
                dispatch_card_action_internal_guarded(
                    CardAction {
                        token: Some("tok-a3-real".into()),
                        open_message_id: Some("om_a3_real".into()),
                        open_chat_id: Some(chat_id.into()),
                        operator_open_id: "ou_owner".into(),
                        fingerprint: fp,
                    },
                    &["ou_owner".into()],
                    "en",
                    None,
                    &grants,
                    &edit_grants,
                    &writers,
                    &transport_task,
                    &card_dedup,
                    Some(pb_task.as_ref()),
                    Some(&pending_task),
                    None,
                    true,
                    Some(&live_guard),
                )
                .await
            });

            // 确认确实走过真实异步 paid_gate，无并发变更时放行并精确送达 1 帧。
            paid_entered.notified().await;
            paid_release.notify_one();
            assert!(task.await.unwrap().is_none());

            let frames = sender.frames.lock().clone();
            assert_eq!(frames.len(), 1, "真实 PeerBridge 必须精确送达 1 帧授权裁决");
            assert_eq!(frames[0].0, dev_b);
            assert!(matches!(
                &frames[0].1,
                PeerFrameV2::GrantSync(sync)
                    if sync.grant_id == "g-win-a3-real"
                        && matches!(sync.action, PeerGrantAction::Decision { approved: true })
            ));
            // 校验传递给真实传输层的组合 PreSendGuard：推进 binding_epoch 即刻取消排队帧。
            let combined_guard = sender.guards.lock()[0].clone();
            assert!(combined_guard());
            bump_session_binding_epoch(&binding_epoch, &gate);
            assert!(
                !combined_guard(),
                "会话绑定代际递增后，排队中授权帧的 PreSendGuard 必须立即返回 false"
            );
        }
    }

    /// 回归锁（#18 Window b1）：`dispatch_grant_resume` 预检通过后、进入 `handle_inbound` 的
    /// `sessions.lock()` 之前若会话被迁移（`conv-old -> conv-new`）或被清空移除，
    /// 必须由 `TurnConfig::expected_conversation_id` 在 `handle_inbound` 锁内原子拦截：
    /// 零新会话创建、零消息追加、零 LLM 回合启动，且向用户推送会话切换提示。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn window_b1_session_migrated_or_cleared_between_precheck_and_handle_inbound_drops_cleanly(
    ) {
        let _lock = crate::HOME_LOCK.lock();
        enum Case {
            Migrated,
            Cleared,
        }
        for case in [Case::Migrated, Case::Cleared] {
            let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
            let _home = WatchdogHomeGuard::new(dir.path());
            let app = tauri::test::mock_app();
            let state = ChannelState::new();
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let calls = Arc::new(AtomicUsize::new(0));
            let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
            let mut cfg =
                dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
            cfg.locale = Locale::En;

            let conv_old = conversations.create().await;
            let conv_new = conversations.create().await;
            let initial_conv_count = conversations.list_meta().await.len();
            let chat_id = "oc_win_b1";
            let chat_key = session_key(ChannelKind::Feishu, chat_id);
            sessions.lock().await.put(&chat_key, conv_old.clone());

            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let entered_c = entered.clone();
            let release_c = release.clone();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let revocation = ResumeRevocationCtx {
                shutdown_rx,
                session_revocation_gate: Arc::new(StdMutex::new(shutdown_tx)),
                account_epoch: Arc::new(AtomicU64::new(0)),
                session_binding_epoch: Arc::new(AtomicU64::new(0)),
                after_precheck_hook: Some(Arc::new(move || {
                    let entered = entered_c.clone();
                    let release = release_c.clone();
                    Box::pin(async move {
                        entered.notify_one();
                        release.notified().await;
                    })
                })),
            };
            let resume = CardGrantResume {
                chat_id: chat_id.into(),
                sender: "ou_owner".into(),
                text: "[host] retry remote write".into(),
                write_watch: None,
                remote_grant_id: Some("dev:g-b1".into()),
                expected_conversation_id: Some(conv_old.clone()),
                remote_target_pin: None,
                captured_account_epoch: Some(0),
                captured_binding_epoch: Some(0),
            };

            let app_handle = app.handle().clone();
            let state_task = ChannelState {
                inner: state.inner.clone(),
            };
            let sessions_task = sessions.clone();
            let convs_task = conversations.clone();
            let abort_task = abort_flags.clone();
            let transport_task = transport.clone();
            let calls_task = calls.clone();
            let handle = tokio::spawn(async move {
                dispatch_grant_resume(
                    ChannelKind::Feishu,
                    "en",
                    resume,
                    &["ou_owner".into()],
                    &app_handle,
                    &state_task,
                    sessions_task,
                    convs_task,
                    dedup,
                    abort_task,
                    cfg,
                    counting_factory(calls_task),
                    transport_task,
                    revocation,
                )
                .await;
            });

            // 在预检完成后、handle_inbound 取 sessions 锁前确定性暂停并持锁改写映射。
            entered.notified().await;
            {
                let mut sg = sessions.lock().await;
                match case {
                    Case::Migrated => {
                        sg.put(&chat_key, conv_new.clone());
                    }
                    Case::Cleared => {
                        sg.remove(&chat_key);
                    }
                }
            }
            release.notify_one();
            handle.await.unwrap();

            assert!(
                conversations.messages(&conv_old).await.is_empty(),
                "Window (b1)：原会话不应追加消息"
            );
            assert!(
                conversations.messages(&conv_new).await.is_empty(),
                "Window (b1)：新会话绝不能被注入旧授权续跑消息"
            );
            assert_eq!(
                conversations.list_meta().await.len(),
                initial_conv_count,
                "Window (b1)：映射清空或切换后绝不能新建会话"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "Window (b1)：绝不能启动任何 LLM 回合"
            );
            assert!(abort_flags.lock().await.is_empty());
            let pushes = transport_concrete.pushes.lock().clone();
            assert!(
                pushes
                    .iter()
                    .any(|(c, t)| c == chat_id && t == conversation_reset_resume_dropped_text("en")),
                "Window (b1) 应推送会话重置跳过提示，实际: {pushes:?}"
            );
        }
    }

    /// 回归锁（#18 Window b2）：在 `handle_inbound` 通过步骤 3（`sessions.lock()` 校验）之后、
    /// 步骤 4（`append_message_with_guard`）之前发生 `session_binding_epoch` 推进、`account_epoch`
    /// 递增或渠道停机时，`InboundRevocationGate::lock_if_live()` 必须原子拦下，实现零消息追加与零回合启动。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn window_b2_epoch_or_shutdown_invalidation_before_append_aborts_zero_messages_and_turns()
    {
        let _lock = crate::HOME_LOCK.lock();

        enum Invalidation {
            BindingEpoch,
            AccountEpoch,
            Shutdown,
        }

        for inv in [
            Invalidation::BindingEpoch,
            Invalidation::AccountEpoch,
            Invalidation::Shutdown,
        ] {
            let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
            let _home = WatchdogHomeGuard::new(dir.path());
            let app = tauri::test::mock_app();
            let state = ChannelState::new();
            let transport_concrete = Arc::new(SpyCardTransport::default());
            let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
            let calls = Arc::new(AtomicUsize::new(0));
            let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));

            let conv_old = conversations.create().await;
            let chat_id = "oc_win_b2";
            let chat_key = session_key(ChannelKind::Feishu, chat_id);
            sessions.lock().await.put(&chat_key, conv_old.clone());

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let gate = Arc::new(StdMutex::new(shutdown_tx));
            let account_epoch = Arc::new(AtomicU64::new(0));
            let binding_epoch = Arc::new(AtomicU64::new(0));
            let hook_fired = Arc::new(AtomicBool::new(false));

            let gate_c = gate.clone();
            let account_c = account_epoch.clone();
            let binding_c = binding_epoch.clone();
            let fired_c = hook_fired.clone();
            let on_list: Arc<dyn Fn() + Send + Sync> = match inv {
                Invalidation::BindingEpoch => Arc::new(move || {
                    fired_c.store(true, Ordering::SeqCst);
                    bump_session_binding_epoch(&binding_c, &gate_c);
                }),
                Invalidation::AccountEpoch => Arc::new(move || {
                    fired_c.store(true, Ordering::SeqCst);
                    account_c.fetch_add(1, Ordering::SeqCst);
                }),
                Invalidation::Shutdown => Arc::new(move || {
                    fired_c.store(true, Ordering::SeqCst);
                    let _ = gate_c.lock().send(true);
                }),
            };

            // 开启 coding_mode + registry + fingerprints + remote_bridge，
            // 使 handle_inbound 在步骤 3 与步骤 4 之间调用 situation_text_for -> list_agents。
            let mut cfg =
                dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
            cfg.locale = Locale::En;
            cfg.coding_mode.store(true, Ordering::SeqCst);
            cfg.agent_registry =
                Some(kaya_core::agents::state_registry::new_agent_state_registry());
            cfg.situation_fingerprints =
                Some(kaya_core::llm::agent_situation::new_situation_fingerprint_store());
            cfg.remote_bridge = Some(Arc::new(ListAgentsHookBridge { on_list }));

            let revocation = ResumeRevocationCtx {
                shutdown_rx,
                session_revocation_gate: gate,
                account_epoch,
                session_binding_epoch: binding_epoch,
                after_precheck_hook: None,
            };
            let resume = CardGrantResume {
                chat_id: chat_id.into(),
                sender: "ou_owner".into(),
                text: "[host] retry remote write".into(),
                write_watch: None,
                remote_grant_id: Some("dev:g-b2".into()),
                expected_conversation_id: Some(conv_old.clone()),
                remote_target_pin: None,
                captured_account_epoch: Some(0),
                captured_binding_epoch: Some(0),
            };

            dispatch_grant_resume(
                ChannelKind::Feishu,
                "en",
                resume,
                &["ou_owner".into()],
                app.handle(),
                &state,
                sessions,
                conversations.clone(),
                dedup,
                abort_flags.clone(),
                cfg,
                // 模型历史可在 append 前查询 client 身份，实际回合以 stream_chat 计数。
                quick_finish_factory(calls.clone()),
                transport,
                revocation,
            )
            .await;

            assert!(
                hook_fired.load(Ordering::SeqCst),
                "必须已通过 handle_inbound 步骤 3 并在步骤 4 之前命中 list_agents 注入点"
            );
            assert!(
                conversations.messages(&conv_old).await.is_empty(),
                "Window (b2)：append_message_with_guard 拦下后绝不能追加任何消息"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "Window (b2)：绝不能启动任何 LLM 回合"
            );
            assert!(abort_flags.lock().await.is_empty());
            let pushes = transport_concrete.pushes.lock().clone();
            match inv {
                Invalidation::BindingEpoch => {
                    assert!(
                        pushes.iter().any(|(c, t)| {
                            c == chat_id && t == conversation_reset_resume_dropped_text("en")
                        }),
                        "仅 binding_epoch 变更应推送会话切换提示（而非通用错误），实际: {pushes:?}"
                    );
                }
                Invalidation::AccountEpoch | Invalidation::Shutdown => {
                    assert!(
                        pushes.is_empty(),
                        "账号切换或停机必须静默中止，不得推送任何提示: {pushes:?}"
                    );
                }
            }
        }

        // 同步验证：mirror_on_turn_start 仅在 Migrate/Bind 改变 sessions 时递增 session_binding_epoch，Keep 不递增。
        let dir = tempfile::tempdir().unwrap();
        let transport: Arc<dyn ChannelTransport> = Arc::new(NullTransport);
        let state = state_with_runtime(
            &dir,
            Some(("feishu:oc_mig", "conv-1")),
            Some("feishu:oc_mig"),
            transport,
        )
        .await;
        let epoch_arc = state
            .inner
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .session_binding_epoch
            .clone();
        assert_eq!(epoch_arc.load(Ordering::SeqCst), 0);
        assert!(state.mirror_on_turn_start("conv-1").await.is_some());
        assert_eq!(
            epoch_arc.load(Ordering::SeqCst),
            0,
            "Migration::Keep 不得误递增 session_binding_epoch"
        );
        assert!(state.mirror_on_turn_start("conv-2").await.is_some());
        assert_eq!(
            epoch_arc.load(Ordering::SeqCst),
            1,
            "Migration::Migrate 必须在 sessions 锁内经叶锁递增 session_binding_epoch"
        );
    }

    /// 回归锁（#18 Window b3 正向基线）：同套夹具无并发变更时，续跑消息精确落盘至 `conv-old`
    /// 且 LLM 回合精确启动一次（经 `Notify` 确定性同步，零固定 sleep）。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn window_b3_positive_baseline_appends_to_expected_conv_and_runs_once() {
        let _lock = crate::HOME_LOCK.lock();
        let (dir, sessions, abort_flags, conversations) = setup_dispatch_env().await;
        let _home = WatchdogHomeGuard::new(dir.path());
        let app = tauri::test::mock_app();
        let state = ChannelState::new();
        let transport_concrete = Arc::new(SpyCardTransport::default());
        let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
        let dedup = Arc::new(Mutex::new(MsgIdDedup::new(64)));
        let mut cfg = dispatch_test_cfg(dir.path().join(".kaya").to_string_lossy().into_owned());
        cfg.locale = Locale::En;

        let conv_old = conversations.create().await;
        let initial_conv_count = conversations.list_meta().await.len();
        let chat_id = "oc_win_b3";
        let chat_key = session_key(ChannelKind::Feishu, chat_id);
        sessions.lock().await.put(&chat_key, conv_old.clone());

        struct NotifyingQuickFinishClient {
            calls: Arc<AtomicUsize>,
            started: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl LLMClient for NotifyingQuickFinishClient {
            async fn stream_chat(
                &self,
                _request: ChatRequest,
                _abort: watch::Receiver<bool>,
            ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
            {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_one();
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(StreamEvent::TextDelta {
                        message_id: "m1".into(),
                        delta: "done".into(),
                    }),
                    Ok(StreamEvent::Finish {
                        message_id: "m1".into(),
                        finish_reason: kaya_core::llm::types::FinishReason::Stop,
                        usage: None,
                    }),
                ])))
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let client: Arc<dyn LLMClient> = Arc::new(NotifyingQuickFinishClient {
            calls: calls.clone(),
            started: started.clone(),
        });
        let factory: ClientFactory = Arc::new(move |_cfg: &TurnConfig| client.clone());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let revocation = ResumeRevocationCtx {
            shutdown_rx,
            session_revocation_gate: Arc::new(StdMutex::new(shutdown_tx)),
            account_epoch: Arc::new(AtomicU64::new(0)),
            session_binding_epoch: Arc::new(AtomicU64::new(0)),
            after_precheck_hook: None,
        };
        let resume = CardGrantResume {
            chat_id: chat_id.into(),
            sender: "ou_owner".into(),
            text: "[host] baseline retry remote write".into(),
            write_watch: None,
            remote_grant_id: Some("dev:g-b3".into()),
            expected_conversation_id: Some(conv_old.clone()),
            remote_target_pin: None,
            captured_account_epoch: Some(0),
            captured_binding_epoch: Some(0),
        };

        dispatch_grant_resume(
            ChannelKind::Feishu,
            "en",
            resume,
            &["ou_owner".into()],
            app.handle(),
            &state,
            sessions,
            conversations.clone(),
            dedup,
            abort_flags,
            cfg,
            factory,
            transport,
            revocation,
        )
        .await;

        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("正向基线必须启动续跑回合");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(conversations.list_meta().await.len(), initial_conv_count);
        let msgs = conversations.messages(&conv_old).await;
        assert!(
            msgs.iter()
                .any(|m| m.role == kaya_core::llm::types::Role::User
                    && m.content.contains("baseline retry remote write")),
            "正向基线必须把续跑消息精确追加到 conv-old: {msgs:?}"
        );
        assert!(
            transport_concrete.pushes.lock().is_empty(),
            "正向基线不得推送任何错误或跳过提示: {:?}",
            *transport_concrete.pushes.lock()
        );
    }
}

#[cfg(test)]
#[path = "channel_proxy_wait_tests.rs"]
mod proxy_wait_tests;
