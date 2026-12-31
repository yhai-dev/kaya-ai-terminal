//! 远程控制(云中继)协议帧类型(Phase 0,任务 0-B)。
//!
//! 两层协议,全部 JSON 文本帧、字段 snake_case(tripwire 锁死):
//!
//! - **信封层**(`Envelope`,tag = "type"):relay 唯一解析的层,字段与
//!   `docs/superpowers/specs/2026-09-15-yunhou-relay-server-spec.md` §6 逐一对齐。
//!   relay 只认信封做路由与生命周期管理,`payload` 对 relay 不透明
//!   (kaya 侧 typed,见应用层)。
//! - **应用层**(tag = "kind"):传输无关的命令/事件协议,relay 不解析;
//!   方案 A(LAN transport)落地时原样复用,见设计文档 §3.3 / §8。
//!
//! 限额常量与规格 §8 一一对应。**执行分工**(2026-09-15 review I2 澄清):
//!
//! - [`MAX_FRAME_BYTES`](单帧 256 KiB):**客户端侧执行** ——
//!   relay_client 的 `send` 入队前序列化校验,超限帧拒绝入队(否则
//!   relay 关连 → 重连 → 冲刷同一帧,形成 livelock);入站方向由
//!   tungstenite `max_message_size` 对齐同一上限。
//! - [`MAX_FRAME_RATE_PER_SEC`](100 帧/s)与 [`MAX_OUTBOUND_BUFFER`]
//!   (relay 每连接缓冲 256 帧):服务端按 100 帧/s 滑动窗口与 256 帧出站缓冲
//!   执行硬门限(超限时 relay 以 `closed reason=protocol / slow_consumer` 关连,
//!   客户端按可重连断开处理);客户端侧另由 `relay_client::OutboundRateLimiter`
//!   (75 帧/s、突发 15、预留控制帧余量 + 1s 滑动窗口 + 有符号令牌欠账)对
//!   `Hello` / `Renew` / `Pong` / `App` 统一整形,防止重连冲刷或续票撞穿服务端
//!   100 帧/s 滑动窗口(出站侧另有本地有界缓冲 + 分级丢弃,见 relay_client 模块头)。

use serde::{Deserialize, Serialize};

use crate::llm::events::LlmEvent;
use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};

/// 协议版本(信封 `v` 字段)。规格 §6:当前恒 1;收到不认识的 `v` 的一端
/// 必须以 `closed reason=protocol` 关闭 —— 判定在连接层做(serde 层
/// 保留原值透传,见 unknown_protocol_version_roundtrips 测试)。
pub const PROTOCOL_VERSION: u32 = 1;

/// 单帧大小上限(规格 §8):256 KiB;超限 → closed reason=protocol。
pub const MAX_FRAME_BYTES: usize = 256 * 1024;
/// 每连接出站缓冲上限(规格 §8):256 帧;溢出 → closed reason=slow_consumer。
pub const MAX_OUTBOUND_BUFFER: usize = 256;
/// 每连接帧速率上限(规格 §8):100 帧/s(滑动窗口);超限 → closed reason=protocol。
pub const MAX_FRAME_RATE_PER_SEC: u32 = 100;

// ─── 信封层(relay 解析)────────────────────────────────────────────────────

/// 连接角色(hello 帧 `role` 字段):device = kaya 桌面端;client = 浏览器/PWA。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Device,
    Client,
}

/// 信封帧(双向)。规格 §6.1(连接方 → relay:hello / renew / app)与
/// §6.2(relay → 连接方:hello_ok / presence / ticket_expiring / app /
/// undeliverable / closed)的并集。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Envelope {
    Hello(HelloFrame),
    Renew(RenewFrame),
    App(AppFrame),
    HelloOk(HelloOkFrame),
    Presence(PresenceFrame),
    TicketExpiring(TicketExpiringFrame),
    Undeliverable(UndeliverableFrame),
    Closed(ClosedFrame),
}

/// 认证帧(规格 §6.1):必须为首帧(10s 内,超时关闭)。device 角色填
/// device_id / device_name / app_version;client 角色填 client_id
/// (client_name 可选)。serde 层不做角色必填校验(规格 §5.2 的必填语义
/// 由连接层判定),这里只做形状。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HelloFrame {
    pub v: u32,
    pub ticket: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
}

/// ticket 续期帧(规格 §6.1):收到 ticket_expiring 后发送新 relay ticket。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RenewFrame {
    pub v: u32,
    pub ticket: String,
}

/// 业务帧(规格 §6.1/§6.2):
/// - client → relay:`target_device_id` 定向;
/// - device → relay:无路由字段(广播 room 内全部 client);
/// - relay → 连接方:补 `from_device_id` / `from_client_id` 来源信息。
///
/// `payload` 在信封层是不透明的 `Value`;kaya 侧按应用层类型解读。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AppFrame {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_client_id: Option<String>,
    pub payload: serde_json::Value,
}

/// hello 接受(规格 §6.2):room_devices 是当前全量在线 device 表
/// (client 中途加入据此渲染设备列表);server_time 为 unix 秒。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HelloOkFrame {
    pub v: u32,
    pub room_devices: Vec<RoomDevice>,
    pub server_time: i64,
}

/// room_devices 条目(规格 §6.2 hello_ok)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RoomDevice {
    pub device_id: String,
    pub device_name: String,
    pub app_version: String,
    /// unix 秒(规格示例 1726000000)。
    pub connected_at: i64,
}

/// device 上下线广播(规格 §6.2,LWT 语义):device 断开(任何原因)→
/// online: false;上线 → online: true + meta。client 角色不触发。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PresenceFrame {
    pub v: u32,
    pub device_id: String,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<PresenceMeta>,
}

/// presence 的上线元信息(规格 §6.2)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PresenceMeta {
    pub device_name: String,
    pub app_version: String,
}

/// ticket 即将过期(规格 §6.2):exp 前 60s 发送一次,连接方应在
/// retry_after_ms 后换新 ticket 回 renew。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TicketExpiringFrame {
    pub v: u32,
    pub retry_after_ms: u64,
}

/// client 指定的 device 不在线(规格 §6.2):仅回给发送方 client;
/// 跨房间不可达同帧(不泄露其他房间存在性)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UndeliverableFrame {
    pub v: u32,
    pub target_device_id: String,
}

/// 连接即将被服务端关闭(规格 §6.2,关闭前发送,能发尽发)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClosedFrame {
    pub v: u32,
    pub reason: ClosedReason,
}

/// closed 帧的断开原因(规格 §6.2)。`Unknown` 是前向兼容兜底:未来服务端
/// 新增 reason 时旧端可解析为 Unknown 而不是整帧失配;kaya 侧只接收
/// closed(从不序列化 Unknown)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClosedReason {
    Auth,
    Entitlement,
    Replaced,
    Shutdown,
    SlowConsumer,
    Protocol,
    IdleTimeout,
    #[serde(other)]
    Unknown,
}

// ─── 应用层 payload(relay 不解析)──────────────────────────────────────────

/// 下行帧(kaya → SPA),tag = "kind"。设计 §3.3;kaya 侧只序列化
/// (SPA 侧 TS 类型镜像消费),故只 derive Serialize —— Event 内嵌的
/// `LlmEvent` 本身就是 Serialize-only 的 wire 类型。
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DownPayload {
    Event(EventPayload),
    AgentStatus(AgentStatusPayload),
    AgentEvent(AgentEventPayload),
    Snapshot(SnapshotPayload),
    Ack(AckPayload),
    Error(ErrorPayload),
    // ─── 带数据的响应帧(1-C 分发层定形,2026-09-15 吸收为正式变体)───
    // cmd 回执类(sessions_list / session_read / chat_new)的约定:
    // **kind 与原 cmd 同名 + cmd_id 对账,不再另发 ack**;notice 是
    // 回合内提示(非命令响应,无 cmd_id)。
    SessionsList(SessionsListPayload),
    SessionRead(SessionReadPayload),
    ChatNew(ChatNewPayload),
    Notice(NoticePayload),
}

/// event 帧(设计 §3.3):Chat 事件流,LlmEvent 原样内嵌(与桌面
/// llmEventListener 同款的原始事件,不过 IM 的有损渲染层)。
/// `generation` 是代次防护:每 turn 一个代次,SPA 重连/换端后旧代次
/// 残余帧静默忽略(照 IM outbound 先例)。
///
/// **SPA 终结帧契约**(2026-09-15 review I3,signal-prev 乱序自愈):
/// 同 conv 新旧 turn 重叠时,新 turn 若比旧 turn 先结束,其
/// `chat_finished` 可能携带**旧代次**(kaya 侧多路复用 sink 按
/// 「最老在途」归属终结帧)。因此 SPA 必须:(1) 收到**任何**
/// `chat_finished` 即关闭该 conv 当前活跃流(终结语义对活跃 turn
/// 成立 —— 若实际终结的是旧 turn,活跃流的残余 delta 也随之失去
/// 归属,SPA 将其渲染进已关闭的流无害);(2) 代次小于当前活跃代次
/// 的 `chat_finished` 视为残余帧静默忽略。按这两条,纯乱序交错下
/// 活跃流是**延后**关闭(旧代次终结被规则 (2) 忽略,活跃流等到
/// 携带活跃代次的终结帧才关闭 —— 该帧的 `finish_reason` 可能实际
/// 来自旧 turn);下一条用户消息开新流,整体自愈。
#[derive(Serialize, Clone, Debug)]
pub struct EventPayload {
    pub conversation_id: String,
    /// turn 代次;**0 是保留值**(「尚无 turn」初始态),kaya 侧绝不
    /// 发出 generation=0 的 event 帧(2026-09-15 review I3)。
    pub generation: u64,
    pub event: LlmEvent,
}

/// agent_status 帧(设计 §3.3 / §7.1):全量快照,等价桌面的
/// `agent_status_snapshot` 命令结果(运行中 agent 状态栏首屏)。
#[derive(Serialize, Clone, Debug)]
pub struct AgentStatusPayload {
    pub agents: Vec<RemoteAgentStatusEntry>,
}

/// agent_status 快照条目:与 src-tauri 的 AgentStatusEntry 同字段,
/// state 收敛为枚举(快照只会出现 Waiting / Idle / Running 三态,
/// 与桌面状态栏一致)。
#[derive(Serialize, Clone, Debug)]
pub struct RemoteAgentStatusEntry {
    pub tab_id: String,
    pub agent_id: String,
    pub display_name: String,
    pub state: AgentEventState,
    pub excerpt: String,
    pub options: Vec<MenuOption>,
    /// 状态栏解析(2026-09-20 桌面 watcher 同源);None 整键不序列化。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentUiStatus>,
    /// OSC7 跟踪的 tab cwd;未知时不序列化。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// agent_event 帧(设计 §3.3 / §7.1):增量事件,等价桌面
/// `tui:interaction` 事件的远程形态(state 命名映射:agent_appeared →
/// appeared、agent_exited → exited,另增 running 表示 busy/在跑)。
#[derive(Serialize, Clone, Debug)]
pub struct AgentEventPayload {
    pub tab_id: String,
    pub agent_id: String,
    pub state: AgentEventState,
    pub excerpt: String,
    pub options: Vec<MenuOption>,
    /// 状态栏解析(2026-09-20 桌面 watcher 同源);None 整键不序列化。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentUiStatus>,
    /// OSC7 跟踪的 tab cwd;未知时不序列化。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// agent 状态枚举(设计 §3.3 agent_event.state 全集)。快照条目只用
/// 前三态;事件帧用全集(2026-09-20 起含 status_update:状态栏字段
/// 变化增量,等价桌面 tui:interaction 的 status_update)。
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventState {
    Waiting,
    Idle,
    Running,
    Resolved,
    Appeared,
    Exited,
    StatusUpdate,
}

/// snapshot 帧(设计 §3.3):SPA 重连/首连后的视图重建数据源
/// (「快照 + 增量」模式,与 runningAgents.ts 一致)。单帧超
/// MAX_FRAME_BYTES 时 conversations 按 `page` 分页,`has_more` 标记未完;
/// `tasks` 不分页,超预算时截断并以 `tasks_truncated` 标记(2026-09-15
/// review I4:无界 tasks 会把整帧顶破 256 KiB 上限)。
///
/// 并发语义注意:分页期间快照可能被并发写入,SPA 拼回的相邻两页可能
/// 来自**不同**时刻的快照(条目跨页漂移 / 重复);SPA 的 reconcile
/// (以会话 id 为键重建视图)覆盖这种不一致,无需服务端快照隔离。
#[derive(Serialize, Clone, Debug)]
pub struct SnapshotPayload {
    /// 只含元信息(id / title / updated_at),不含消息体(设计 §3.3
    /// 分页口径)。
    pub conversations: Vec<ConversationMeta>,
    /// 任务清单只读投影(形状随前端 store 投影,Phase 1 入站任务定型)。
    /// 超 `SNAPSHOT_TASKS_BUDGET` 截断(inbound.rs;截断时
    /// `tasks_truncated` 为 true)。
    pub tasks: Vec<serde_json::Value>,
    pub coding_mode: bool,
    pub device: DeviceInfo,
    pub page: u32,
    pub has_more: bool,
    /// tasks 段被截断标记(缺省 = 完整;纯增量可选字段,旧 SPA 读到
    /// 缺失值按「完整」处理,语义安全 —— 截断只发生在任务清单异常巨大时)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks_truncated: Option<bool>,
}

/// snapshot 的会话元信息(设计 §3.3:不含消息体)。
#[derive(Serialize, Clone, Debug)]
pub struct ConversationMeta {
    pub id: String,
    pub title: String,
    pub updated_at: i64,
}

/// snapshot 的设备自描述(设计 §3.3 "device": { … })。
#[derive(Serialize, Clone, Debug)]
pub struct DeviceInfo {
    pub device_id: String,
    pub device_name: String,
    pub app_version: String,
}

/// ack 帧(设计 §3.3):命令已受理。
#[derive(Serialize, Clone, Debug)]
pub struct AckPayload {
    pub cmd_id: String,
}

/// error 帧(设计 §3.3):命令被拒绝/失败。
#[derive(Serialize, Clone, Debug)]
pub struct ErrorPayload {
    pub cmd_id: String,
    pub code: RemoteErrorCode,
    pub message: String,
}

/// error 帧的机器可读码(设计 §3.3 全集)。
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteErrorCode {
    Entitlement,
    Busy,
    Invalid,
    Internal,
}

// ─── 带数据的响应帧(2026-09-15,自 1-C 分发层临时定形吸收)─────────────────
// 四帧不含 LlmEvent,Serialize / Deserialize 全 derive(roundtrip 与
// camelCase 拒绝可直接测;DownPayload 枚举本体因 Event 变体保持
// Serialize-only)。语义与字段注释即契约,inbound.rs 分发层与 SPA
// TS 镜像(src/lib/remoteProtocol.ts)共用。

/// sessions_list 响应帧:kind 与原 cmd 同名 + cmd_id 对账(此约定下
/// 该命令不再另发 ack)。sessions 是 audit SessionMeta 的已序列化
/// 投影(1-D sessions 数据源组装,协议层不解析其内部形状)。
///
/// **帧上限截断**(2026-09-15 review R2,与 session_read 同口径):
/// 重度用户的会话清单会无限增长(约 150 B/条,~1700 条即顶破
/// 256 KiB 帧上限),分发层按预算贪心打包,超预算截断并置
/// `truncated` + `total_sessions`。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SessionsListPayload {
    pub cmd_id: String,
    pub sessions: Vec<serde_json::Value>,
    /// sessions 被帧上限截断标记(缺省 = 完整;纯增量可选字段,
    /// 2026-09-15 review R2:与 session_read 同口径,重度用户的会话
    /// 清单同样会顶破 256 KiB 帧上限)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// 截断时的原始会话总数(SPA 提示「仅列出前 N 个」用)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_sessions: Option<usize>,
}

/// session_read 响应帧(同 cmd_id 对账约定)。session_id 回显请求值
/// (SPA 多并发请求时按 (cmd_id, session_id) 双重对账);events 是
/// audit 事件 JSON 投影(协议层不解析)。
///
/// **帧上限截断**(2026-09-15 review I1):events 无大小预算会把整帧顶破
/// MAX_FRAME_BYTES(relay closed protocol → 重试同一命令再顶破,livelock)。
/// 分发层按 [`MAX_FRAME_BYTES`] 减余量贪心打包,放不下的部分截断并置
/// `truncated` + `total_events`(单条事件自身超预算时同样截断该条及之后
/// 的全部 —— 不拆单条事件;截断是「读历史」场景可接受的降级,SPA 据
/// 标记提示用户)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SessionReadPayload {
    pub cmd_id: String,
    pub session_id: String,
    pub events: Vec<serde_json::Value>,
    /// events 被帧上限截断标记(缺省 = 完整;纯增量可选字段)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// 截断时的原始事件总数(SPA 提示「仅加载前 N 条」用)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_events: Option<usize>,
}

/// chat_new 响应帧(同 cmd_id 对账约定):返回新会话 id;恒等映射已
/// 在分发层预置,SPA 后续 chat_send 携带该 id 直接续上。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChatNewPayload {
    pub cmd_id: String,
    pub conversation_id: String,
}

/// notice 帧:回合内提示(截断提示 / 空文本引导等,由入站 turn 的
/// ChannelTransport::push_text 转发)。非命令响应,**无 cmd_id**;
/// conversation_id 标识所属会话(chat_id = conversation_id 语义)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NoticePayload {
    pub conversation_id: String,
    pub text: String,
}

impl DownPayload {
    /// 出站缓冲溢出时的分级丢弃判定(设计 §4.2,Phase 1 任务 1-A):
    /// 只有 event 帧里的高频增量(text_delta / reasoning_delta)可丢最旧;
    /// grant / 授权类事件(同样走 event 帧,但绝不能丢)与 ack / error /
    /// snapshot / agent_* / 响应帧(sessions_list / session_read /
    /// chat_new / notice)一律不丢。relay_client 的分级缓冲据此实现;
    /// 信封层形态(Value payload)的同口径判定见 [`app_frame_is_droppable`],
    /// 两者的一致性有测试锁死。
    pub fn is_droppable(&self) -> bool {
        matches!(
            self,
            DownPayload::Event(EventPayload {
                event: LlmEvent::TextDelta { .. }
                    | LlmEvent::ReasoningDelta { .. }
                    | LlmEvent::ToolCallOutputDelta { .. },
                ..
            })
        )
    }
}

/// 出站队列三级优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OutboundPriority {
    /// P0: 控制/Bye/GrantSync/Read/Write/Hello、SPA 非事件控制/状态/错误帧
    P0Control = 0,
    /// P1: 关键边沿 AgentEvent（appeared/waiting/resolved/exited）与 SPA 非增量 LlmEvent
    P1Edge = 1,
    /// P2: 可合并遥测（busy/idle/status_update）与 SPA 高频流增量（text_delta/reasoning_delta）
    P2Telemetry = 2,
}

/// P2 遥测合并通道：状态变迁（busy/idle）与元数据补推（status_update）分离，防止后者吞掉前者。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoalesceChannel {
    RunState,
    StatusUpdate,
}

/// P2 远端 Agent 状态遥测的合并键。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoalesceKey {
    pub target_device_id: String,
    pub pane_id: String,
    pub channel: CoalesceChannel,
}

/// peer v2 流帧类型（用于在出队时分配单调 `stream_seq` 及执行 `Bye`/P1 因果驱逐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerStreamKind {
    Hello,
    Bye,
    AgentEvent,
}

/// SPA 流归属键：按 `(conversation_id, generation)` 对齐同一会话与回合的因果顺序。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpaStreamKey {
    pub conversation_id: String,
    pub generation: Option<u64>,
}

/// AppFrame 的出站队列调度元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameRouteMeta {
    pub priority: OutboundPriority,
    /// 为 true 时插入 P0 队列头部（仅 Bye）。
    pub front: bool,
    /// 仅 peer v2 P2 遥测携带；SPA 增量保持 None 走 FIFO 丢旧。
    pub coalesce: Option<CoalesceKey>,
    /// 缓冲满时允许丢弃/覆盖（仅 P2）。
    pub droppable: bool,
    /// 是否为 peer v2 信封（出队时统一重分配单调 `stream_seq`）。
    pub is_peer_v2: bool,
    pub peer_stream: Option<PeerStreamKind>,
    pub peer_target_device: Option<String>,
    pub peer_pane_id: Option<String>,
    /// 是否携带敏感对端内容（`AgentEvent != Exited` 或成功 `ReadReply`），撤权/退出时立即清理。
    pub sensitive_peer_content: bool,
    /// 受保护的控制/终止帧（`Bye` / `Hello` / `GrantSync` / `AgentEvent::Exited`），绝不因撤权清理被误删。
    pub protected_peer_control: bool,
    /// SPA `kind == "event"` 帧所属流，用于保证终结帧不反超同流更早入队的 delta。
    pub spa_stream: Option<SpaStreamKey>,
    /// 是否为 SPA 终结类事件（`assistant_finished` / `chat_finished` 等）。
    pub spa_terminal: bool,
}

impl FrameRouteMeta {
    fn control_default() -> Self {
        Self {
            priority: OutboundPriority::P0Control,
            front: false,
            coalesce: None,
            droppable: false,
            is_peer_v2: false,
            peer_stream: None,
            peer_target_device: None,
            peer_pane_id: None,
            sensitive_peer_content: false,
            protected_peer_control: false,
            spa_stream: None,
            spa_terminal: false,
        }
    }
}

/// 统一分类出站 AppFrame（覆盖 peer v2 8 帧与 SPA DownPayload），
/// 保证 `app_frame_is_droppable` 与 `DownPayload::is_droppable` 完全一致。
pub fn classify_app_frame(frame: &AppFrame) -> FrameRouteMeta {
    if frame.payload.get("kind").and_then(|k| k.as_str()) == Some("peer") {
        let is_peer_v2 = frame.payload.get("v").and_then(|v| v.as_u64()) == Some(2);
        let inner = frame.payload.get("frame");
        let frame_type = inner.and_then(|f| f.get("type")).and_then(|t| t.as_str());
        let peer_target_device = frame.target_device_id.clone();
        let peer_pane_id = inner
            .and_then(|f| f.get("pane_id"))
            .and_then(|p| p.as_str())
            .map(str::to_owned);
        return match frame_type {
            Some("bye") => FrameRouteMeta {
                priority: OutboundPriority::P0Control,
                front: true,
                coalesce: None,
                droppable: false,
                is_peer_v2,
                peer_stream: Some(PeerStreamKind::Bye),
                peer_target_device,
                peer_pane_id: None,
                sensitive_peer_content: false,
                protected_peer_control: true,
                spa_stream: None,
                spa_terminal: false,
            },
            Some("hello") => FrameRouteMeta {
                priority: OutboundPriority::P0Control,
                front: false,
                coalesce: None,
                droppable: false,
                is_peer_v2,
                peer_stream: Some(PeerStreamKind::Hello),
                peer_target_device,
                peer_pane_id: None,
                sensitive_peer_content: false,
                protected_peer_control: true,
                spa_stream: None,
                spa_terminal: false,
            },
            Some("grant_sync") => FrameRouteMeta {
                priority: OutboundPriority::P0Control,
                front: false,
                coalesce: None,
                droppable: false,
                is_peer_v2,
                peer_stream: None,
                peer_target_device,
                peer_pane_id,
                sensitive_peer_content: false,
                protected_peer_control: true,
                spa_stream: None,
                spa_terminal: false,
            },
            Some("read_reply") => {
                let is_ok = inner
                    .and_then(|f| f.get("result"))
                    .and_then(|r| r.get("status"))
                    .and_then(|s| s.as_str())
                    == Some("ok");
                FrameRouteMeta {
                    priority: OutboundPriority::P0Control,
                    front: false,
                    coalesce: None,
                    droppable: false,
                    is_peer_v2,
                    peer_stream: None,
                    peer_target_device,
                    peer_pane_id,
                    sensitive_peer_content: is_ok,
                    protected_peer_control: false,
                    spa_stream: None,
                    spa_terminal: false,
                }
            }
            Some("read_request" | "write_request" | "write_reply") => FrameRouteMeta {
                priority: OutboundPriority::P0Control,
                front: false,
                coalesce: None,
                droppable: false,
                is_peer_v2,
                peer_stream: None,
                peer_target_device,
                peer_pane_id,
                sensitive_peer_content: false,
                protected_peer_control: false,
                spa_stream: None,
                spa_terminal: false,
            },
            Some("agent_event") => {
                let event_kind = inner
                    .and_then(|f| f.get("event_kind"))
                    .and_then(|k| k.as_str());
                match event_kind {
                    Some("exited") => FrameRouteMeta {
                        priority: OutboundPriority::P1Edge,
                        front: false,
                        coalesce: None,
                        droppable: false,
                        is_peer_v2,
                        peer_stream: Some(PeerStreamKind::AgentEvent),
                        peer_target_device,
                        peer_pane_id,
                        sensitive_peer_content: false,
                        protected_peer_control: true,
                        spa_stream: None,
                        spa_terminal: false,
                    },
                    Some("appeared" | "waiting" | "resolved") => FrameRouteMeta {
                        priority: OutboundPriority::P1Edge,
                        front: false,
                        coalesce: None,
                        droppable: false,
                        is_peer_v2,
                        peer_stream: Some(PeerStreamKind::AgentEvent),
                        peer_target_device,
                        peer_pane_id,
                        sensitive_peer_content: true,
                        protected_peer_control: false,
                        spa_stream: None,
                        spa_terminal: false,
                    },
                    Some("busy" | "idle") => {
                        let coalesce = peer_target_device
                            .as_deref()
                            .zip(peer_pane_id.as_deref())
                            .map(|(target_device_id, pane_id)| CoalesceKey {
                                target_device_id: target_device_id.to_owned(),
                                pane_id: pane_id.to_owned(),
                                channel: CoalesceChannel::RunState,
                            });
                        FrameRouteMeta {
                            priority: OutboundPriority::P2Telemetry,
                            front: false,
                            coalesce,
                            droppable: true,
                            is_peer_v2,
                            peer_stream: Some(PeerStreamKind::AgentEvent),
                            peer_target_device,
                            peer_pane_id,
                            sensitive_peer_content: true,
                            protected_peer_control: false,
                            spa_stream: None,
                            spa_terminal: false,
                        }
                    }
                    Some("status_update") => {
                        let coalesce = peer_target_device
                            .as_deref()
                            .zip(peer_pane_id.as_deref())
                            .map(|(target_device_id, pane_id)| CoalesceKey {
                                target_device_id: target_device_id.to_owned(),
                                pane_id: pane_id.to_owned(),
                                channel: CoalesceChannel::StatusUpdate,
                            });
                        FrameRouteMeta {
                            priority: OutboundPriority::P2Telemetry,
                            front: false,
                            coalesce,
                            droppable: true,
                            is_peer_v2,
                            peer_stream: Some(PeerStreamKind::AgentEvent),
                            peer_target_device,
                            peer_pane_id,
                            sensitive_peer_content: true,
                            protected_peer_control: false,
                            spa_stream: None,
                            spa_terminal: false,
                        }
                    }
                    _ => FrameRouteMeta {
                        priority: OutboundPriority::P1Edge,
                        front: false,
                        coalesce: None,
                        droppable: false,
                        is_peer_v2,
                        peer_stream: Some(PeerStreamKind::AgentEvent),
                        peer_target_device,
                        peer_pane_id,
                        sensitive_peer_content: true,
                        protected_peer_control: false,
                        spa_stream: None,
                        spa_terminal: false,
                    },
                }
            }
            _ => FrameRouteMeta {
                is_peer_v2,
                peer_target_device,
                peer_pane_id,
                ..FrameRouteMeta::control_default()
            },
        };
    }

    if frame.payload.get("kind").and_then(|k| k.as_str()) == Some("event") {
        let event_kind = frame
            .payload
            .get("event")
            .and_then(|e| e.get("kind"))
            .and_then(|k| k.as_str());
        let conversation_id = frame
            .payload
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .or_else(|| {
                frame
                    .payload
                    .get("event")
                    .and_then(|e| e.get("conversation_id"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("")
            .to_owned();
        let generation = frame.payload.get("generation").and_then(|v| v.as_u64());
        let spa_stream = Some(SpaStreamKey {
            conversation_id,
            generation,
        });
        return match event_kind {
            Some("text_delta" | "reasoning_delta" | "tool_call_output_delta") => FrameRouteMeta {
                priority: OutboundPriority::P2Telemetry,
                front: false,
                coalesce: None,
                droppable: true,
                is_peer_v2: false,
                peer_stream: None,
                peer_target_device: None,
                peer_pane_id: None,
                sensitive_peer_content: false,
                protected_peer_control: false,
                spa_stream,
                spa_terminal: false,
            },
            // SPA 非增量 LlmEvent（授权请求、assistant_finished、chat_finished、tool_call_* 等）
            // 统一归入同一 P1Edge FIFO，防止终局事件反超授权请求破坏单会话事件序；
            // 终结类事件另标 spa_terminal，出队前在队列层等待同流更早 delta 排空。
            Some(kind) => FrameRouteMeta {
                priority: OutboundPriority::P1Edge,
                front: false,
                coalesce: None,
                droppable: false,
                is_peer_v2: false,
                peer_stream: None,
                peer_target_device: None,
                peer_pane_id: None,
                sensitive_peer_content: false,
                protected_peer_control: false,
                spa_stream,
                spa_terminal: matches!(
                    kind,
                    "assistant_finished" | "chat_finished" | "chat_done" | "chat_error"
                ),
            },
            None => FrameRouteMeta {
                spa_stream,
                ..FrameRouteMeta::control_default()
            },
        };
    }

    FrameRouteMeta::control_default()
}

/// 信封层(已序列化 payload)的可丢判定:与 [`DownPayload::is_droppable`]
/// 同口径。DownPayload 是 Serialize-only(LlmEvent 不实现 Deserialize,
/// 见类型注释),relay_client 的出站缓冲只持有 Value 形态,这里按两层
/// tag 探测,不做整帧反序列化。未知 / 缺 kind 一律按不丢处理
/// (fail-safe:宁可占缓冲,不可丢授权帧)。
pub fn app_frame_is_droppable(frame: &AppFrame) -> bool {
    classify_app_frame(frame).droppable
}

/// 上行帧(SPA → kaya),tag = "kind"。v1 只有 cmd(设计 §3.3)。
/// kaya 侧只反序列化;Serialize 一并 derive 供测试 roundtrip 与未来
/// Rust 端模拟 client。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpPayload {
    Cmd(CmdFrame),
}

/// cmd 帧外壳(设计 §3.3):cmd_id 供 ack/error 对账;cmd + args
/// 经 flatten 平铺(wire 上 cmd / args 与 cmd_id 同级)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CmdFrame {
    pub cmd_id: String,
    #[serde(flatten)]
    pub cmd: RemoteCmd,
}

/// 上行命令全集(设计 §3.3 v1):tag = "cmd"、content = "args"
/// (wire 形如 {"cmd": "chat_send", "args": { … }};无参命令不带 args)。
/// v2 追加 task_create / task_update(设计 §3.3,本阶段不实现)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]
pub enum RemoteCmd {
    ChatSend(ChatSendArgs),
    ChatAbort(ChatAbortArgs),
    ChatNew,
    AgentsSnapshot,
    GrantRespond(GrantRespondArgs),
    AgentCommand(AgentCommandArgs),
    InteractionAnswer(InteractionAnswerArgs),
    SessionsList,
    SessionRead(SessionReadArgs),
    SnapshotReq(SnapshotReqArgs),
    Ping,
}

/// chat_send 参数(设计 §3.3):conversation_id 为空 = 新会话;
/// agent_target 是结构化绑定(等价桌面 /agents 绑定快照)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChatSendArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub user_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_target: Option<AgentTargetRef>,
}

/// chat_send 的结构化 agent 绑定(设计 §3.3 chat_send.args.agent_target)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentTargetRef {
    pub tab_id: String,
    pub agent_id: String,
    pub display_name: String,
    /// 桌面绑定快照里的实例标签(如 "Kimi Code #2");可选增量字段,
    /// 旧 SPA 不带时绑定前缀回退 display_name(2026-09-20)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// chat_abort 参数:中止指定会话的在途回合(等价桌面 llm_abort)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChatAbortArgs {
    pub conversation_id: String,
}

/// grant_respond 参数:授权卡批准/拒绝。覆盖两类授权卡
/// (terminal_write 的 tui_control 与 agent_config edit 的
/// agent_config_edit,分别对应桌面 control_grant_respond /
/// agent_config_edit_respond);`grant` 判别,类别专属字段按类取用
/// (可选,缺失即参数不全 —— 入站分发 fail-closed 报错)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GrantRespondArgs {
    pub grant: GrantKind,
    pub allow: bool,
    /// tui_control 类必填(对应 control_grant_respond 的 tab_id / pid)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// 两类共用(agent_config_edit 必填;tui_control 携带做身份比对)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// agent_config_edit 类必填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
}

/// grant_respond 的授权卡类别。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    TuiControl,
    AgentConfigEdit,
}

/// agent_command 参数:把 `/xxx` 原文写入目标 agent 输入行并回车
/// (等价桌面 agent_command;agent_id 供前台身份比对,fail-closed)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentCommandArgs {
    pub tab_id: String,
    pub text: String,
    pub agent_id: String,
}

/// interaction_answer 参数:把菜单数字键写回 TUI
/// (等价桌面 interaction_answer;key 校验在入站分发)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InteractionAnswerArgs {
    pub tab_id: String,
    pub key: String,
}

/// session_read 参数:读历史会话(等价桌面 audit_read_session)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SessionReadArgs {
    pub session_id: String,
}

/// snapshot_req 参数:请求快照分页(设计 §3.3 snapshot 分页口径;
/// page 缺省 1)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotReqArgs {
    #[serde(default = "default_snapshot_page")]
    pub page: u32,
}

fn default_snapshot_page() -> u32 {
    1
}

// ─── wire tripwire 测试 ─────────────────────────────────────────────────────
//
// 锁死方向(与 llm_commands.rs 的 chat_args_rejects_camel_case_payload 同款
// 纪律):serde 全 snake_case、camelCase 键必须拒绝、各帧 roundtrip、
// tag 字符串逐字锁定。改任何帧形状必须同 PR 更新 SPA 侧 TS 镜像类型。

#[cfg(test)]
mod tests {
    use super::*;

    fn hello_device() -> Envelope {
        Envelope::Hello(HelloFrame {
            v: PROTOCOL_VERSION,
            ticket: "tok".into(),
            role: Role::Device,
            device_id: Some("dev-1".into()),
            device_name: Some("MacBook Pro".into()),
            app_version: Some("2.4.0".into()),
            client_id: None,
            client_name: None,
        })
    }

    #[test]
    fn envelope_hello_device_roundtrip_and_snake_case_keys() {
        let frame = hello_device();
        let s = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "hello");
        assert_eq!(v["v"], 1);
        assert_eq!(v["role"], "device");
        assert_eq!(v["device_id"], "dev-1");
        assert_eq!(v["device_name"], "MacBook Pro");
        assert_eq!(v["app_version"], "2.4.0");
        // device 角色不带 client_* 键(skip_serializing_if)
        assert!(v.get("client_id").is_none(), "got: {v}");
        assert!(v.get("client_name").is_none(), "got: {v}");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn envelope_hello_client_roundtrip() {
        let frame = Envelope::Hello(HelloFrame {
            v: 1,
            ticket: "tok".into(),
            role: Role::Client,
            device_id: None,
            device_name: None,
            app_version: None,
            client_id: Some("cli-1".into()),
            client_name: Some("iPhone Safari".into()),
        });
        let s = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "hello");
        assert_eq!(v["role"], "client");
        assert_eq!(v["client_id"], "cli-1");
        assert_eq!(v["client_name"], "iPhone Safari");
        assert!(v.get("device_id").is_none(), "got: {v}");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn envelope_renew_roundtrip() {
        let frame = Envelope::Renew(RenewFrame {
            v: 1,
            ticket: "new-tok".into(),
        });
        let s = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "renew");
        assert_eq!(v["ticket"], "new-tok");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn envelope_app_frame_routing_fields_roundtrip() {
        // client → relay:定向 target_device_id
        let to_device = Envelope::App(AppFrame {
            v: 1,
            target_device_id: Some("dev-1".into()),
            from_device_id: None,
            from_client_id: None,
            payload: serde_json::json!({"kind": "ping"}),
        });
        let s = serde_json::to_string(&to_device).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "app");
        assert_eq!(v["target_device_id"], "dev-1");
        assert!(v.get("from_device_id").is_none(), "got: {v}");
        assert!(v.get("from_client_id").is_none(), "got: {v}");
        assert_eq!(v["payload"]["kind"], "ping");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, to_device);
        // relay → client:补 from_device_id;relay → device:补 from_client_id
        for (from_dev, from_cli) in [(Some("dev-1"), None), (None, Some("cli-1"))] {
            let frame = Envelope::App(AppFrame {
                v: 1,
                target_device_id: None,
                from_device_id: from_dev.map(Into::into),
                from_client_id: from_cli.map(Into::into),
                payload: serde_json::json!({"kind": "ack", "cmd_id": "c1"}),
            });
            let s = serde_json::to_string(&frame).unwrap();
            let back: Envelope = serde_json::from_str(&s).unwrap();
            assert_eq!(back, frame);
        }
    }

    #[test]
    fn envelope_hello_ok_roundtrip_and_wire_keys() {
        let frame = Envelope::HelloOk(HelloOkFrame {
            v: 1,
            room_devices: vec![RoomDevice {
                device_id: "dev-1".into(),
                device_name: "MacBook Pro".into(),
                app_version: "2.4.0".into(),
                connected_at: 1726000000,
            }],
            server_time: 1726000001,
        });
        let s = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "hello_ok");
        assert_eq!(v["server_time"], 1726000001);
        assert_eq!(v["room_devices"][0]["device_id"], "dev-1");
        assert_eq!(v["room_devices"][0]["connected_at"], 1726000000);
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn envelope_presence_online_offline_roundtrip() {
        let online = Envelope::Presence(PresenceFrame {
            v: 1,
            device_id: "dev-1".into(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: "MacBook Pro".into(),
                app_version: "2.4.0".into(),
            }),
        });
        let s = serde_json::to_string(&online).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "presence");
        assert_eq!(v["online"], true);
        assert_eq!(v["meta"]["device_name"], "MacBook Pro");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, online);
        // 下线帧不带 meta(规格 §6.2 示例)
        let offline = Envelope::Presence(PresenceFrame {
            v: 1,
            device_id: "dev-1".into(),
            online: false,
            meta: None,
        });
        let s = serde_json::to_string(&offline).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["online"], false);
        assert!(v.get("meta").is_none(), "got: {v}");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, offline);
    }

    #[test]
    fn envelope_ticket_expiring_and_undeliverable_roundtrip() {
        let expiring = Envelope::TicketExpiring(TicketExpiringFrame {
            v: 1,
            retry_after_ms: 30000,
        });
        let s = serde_json::to_string(&expiring).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "ticket_expiring");
        assert_eq!(v["retry_after_ms"], 30000);
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, expiring);

        let undeliverable = Envelope::Undeliverable(UndeliverableFrame {
            v: 1,
            target_device_id: "dev-gone".into(),
        });
        let s = serde_json::to_string(&undeliverable).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "undeliverable");
        assert_eq!(v["target_device_id"], "dev-gone");
        let back: Envelope = serde_json::from_str(&s).unwrap();
        assert_eq!(back, undeliverable);
    }

    #[test]
    fn closed_reason_serializes_exact_spec_strings() {
        // 规格 §6.2 reason 全集逐字锁定
        let cases = [
            (ClosedReason::Auth, "auth"),
            (ClosedReason::Entitlement, "entitlement"),
            (ClosedReason::Replaced, "replaced"),
            (ClosedReason::Shutdown, "shutdown"),
            (ClosedReason::SlowConsumer, "slow_consumer"),
            (ClosedReason::Protocol, "protocol"),
            (ClosedReason::IdleTimeout, "idle_timeout"),
        ];
        for (reason, wire) in cases {
            let frame = Envelope::Closed(ClosedFrame {
                v: 1,
                reason: reason.clone(),
            });
            let s = serde_json::to_string(&frame).unwrap();
            let v: serde_json::Value = serde_json::from_str(&s).unwrap();
            assert_eq!(v["type"], "closed");
            assert_eq!(v["reason"], wire);
            let back: Envelope = serde_json::from_str(&s).unwrap();
            assert_eq!(back, frame);
        }
    }

    #[test]
    fn closed_unknown_reason_deserializes_to_unknown() {
        // 前向兼容:未来服务端新增 reason,旧端解析为 Unknown 而不是
        // 整帧失配(连接随之断开的行为不变,只是可区分「已知原因」与
        // 「不认识的新原因」)。
        let frame: Envelope =
            serde_json::from_str(r#"{"v":1,"type":"closed","reason":"future_reason"}"#).unwrap();
        match frame {
            Envelope::Closed(c) => assert_eq!(c.reason, ClosedReason::Unknown),
            other => panic!("expected closed, got {other:?}"),
        }
    }

    #[test]
    fn unknown_protocol_version_roundtrips_for_connection_layer_check() {
        // 不认识的 v:serde 层保留原值透传(可解析),由连接层比对
        // PROTOCOL_VERSION 后以 closed reason=protocol 关闭(规格 §6)。
        let frame: Envelope =
            serde_json::from_str(r#"{"v":2,"type":"closed","reason":"auth"}"#).unwrap();
        match frame {
            Envelope::Closed(c) => {
                assert_eq!(c.v, 2);
                assert_ne!(c.v, PROTOCOL_VERSION);
            }
            other => panic!("expected closed, got {other:?}"),
        }
        assert_eq!(PROTOCOL_VERSION, 1);
    }

    #[test]
    fn envelope_rejects_camel_case_keys() {
        // Tripwire:wire 是 snake_case;camelCase 键必须拒绝
        // (deny_unknown_fields + 必填字段缺失双保险)。
        let hello_camel = r#"{"v":1,"type":"hello","ticket":"t","role":"device",
            "deviceId":"d1","deviceName":"n","appVersion":"2.4.0"}"#;
        let res: Result<Envelope, _> = serde_json::from_str(hello_camel);
        assert!(res.is_err(), "camelCase hello keys must NOT deserialize");
        let app_camel = r#"{"v":1,"type":"app","targetDeviceId":"d1","payload":{}}"#;
        let res: Result<Envelope, _> = serde_json::from_str(app_camel);
        assert!(res.is_err(), "camelCase app keys must NOT deserialize");
    }

    // ─── 应用层 payload ───

    #[test]
    fn down_event_payload_carries_generation_and_embeds_llm_event() {
        let payload = DownPayload::Event(EventPayload {
            conversation_id: "conv-1".into(),
            generation: 3,
            event: LlmEvent::TextDelta {
                conversation_id: "conv-1".into(),
                message_id: "m1".into(),
                delta: "hi".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 42,
            },
        });
        let v = serde_json::to_value(&payload).unwrap();
        assert_eq!(v["kind"], "event");
        assert_eq!(v["conversation_id"], "conv-1");
        // generation 字段必须存在(代次防护,SPA 据此丢弃旧代次残余帧)
        assert_eq!(v["generation"], 3);
        // LlmEvent 原样内嵌(其自带 kind tag 是内层的事件类型)
        assert_eq!(v["event"]["kind"], "text_delta");
        assert_eq!(v["event"]["message_id"], "m1");
    }

    #[test]
    fn down_agent_status_and_agent_event_wire_shape() {
        let status = DownPayload::AgentStatus(AgentStatusPayload {
            agents: vec![RemoteAgentStatusEntry {
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                display_name: "Kimi Code".into(),
                state: AgentEventState::Waiting,
                excerpt: "Run this command?".into(),
                options: vec![MenuOption {
                    key: "1".into(),
                    label: "Approve".into(),
                }],
                status: Some(AgentUiStatus {
                    model: Some("K3".into()),
                    ..AgentUiStatus::default()
                }),
                cwd: Some("/Users/me/work".into()),
            }],
        });
        let v = serde_json::to_value(&status).unwrap();
        assert_eq!(v["kind"], "agent_status");
        assert_eq!(v["agents"][0]["tab_id"], "t1");
        assert_eq!(v["agents"][0]["display_name"], "Kimi Code");
        assert_eq!(v["agents"][0]["state"], "waiting");
        assert_eq!(v["agents"][0]["options"][0]["key"], "1");
        // status / cwd 为 Some 时序列化(snake_case 内层键;缺段不序列化)
        assert_eq!(v["agents"][0]["status"]["model"], "K3");
        assert!(!v["agents"][0]["status"]
            .as_object()
            .unwrap()
            .contains_key("thinking"));
        assert_eq!(v["agents"][0]["cwd"], "/Users/me/work");

        let event = DownPayload::AgentEvent(AgentEventPayload {
            tab_id: "t1".into(),
            agent_id: "kimi-code".into(),
            state: AgentEventState::Idle,
            excerpt: "done".into(),
            options: vec![],
            status: None,
            cwd: None,
        });
        let v = serde_json::to_value(&event).unwrap();
        assert_eq!(v["kind"], "agent_event");
        assert_eq!(v["state"], "idle");
        // status / cwd 为 None 时整键缺席(旧 SPA 形状逐字节不变)
        let obj = v.as_object().unwrap();
        assert!(!obj.contains_key("status"));
        assert!(!obj.contains_key("cwd"));
        // state 全集逐字锁定(设计 §3.3;2026-09-20 起含 status_update)
        for (state, wire) in [
            (AgentEventState::Waiting, "waiting"),
            (AgentEventState::Idle, "idle"),
            (AgentEventState::Running, "running"),
            (AgentEventState::Resolved, "resolved"),
            (AgentEventState::Appeared, "appeared"),
            (AgentEventState::Exited, "exited"),
            (AgentEventState::StatusUpdate, "status_update"),
        ] {
            let v = serde_json::to_value(&state).unwrap();
            assert_eq!(v, wire);
        }
    }

    #[test]
    fn down_snapshot_wire_shape_with_pagination_fields() {
        let snapshot = DownPayload::Snapshot(SnapshotPayload {
            conversations: vec![ConversationMeta {
                id: "conv-1".into(),
                title: "修 bug".into(),
                updated_at: 1726000000,
            }],
            tasks: vec![serde_json::json!({"id": "task-1", "title": "t"})],
            coding_mode: false,
            device: DeviceInfo {
                device_id: "dev-1".into(),
                device_name: "MacBook Pro".into(),
                app_version: "2.4.0".into(),
            },
            page: 1,
            has_more: true,
            tasks_truncated: None,
        });
        let v = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(v["kind"], "snapshot");
        assert_eq!(v["conversations"][0]["id"], "conv-1");
        assert_eq!(v["conversations"][0]["updated_at"], 1726000000);
        assert_eq!(v["coding_mode"], false);
        assert_eq!(v["device"]["device_id"], "dev-1");
        assert_eq!(v["page"], 1);
        assert_eq!(v["has_more"], true);
    }

    #[test]
    fn down_ack_and_error_wire_shape() {
        let ack = DownPayload::Ack(AckPayload {
            cmd_id: "cmd-1".into(),
        });
        let v = serde_json::to_value(&ack).unwrap();
        assert_eq!(v["kind"], "ack");
        assert_eq!(v["cmd_id"], "cmd-1");

        let err = DownPayload::Error(ErrorPayload {
            cmd_id: "cmd-2".into(),
            code: RemoteErrorCode::Entitlement,
            message: "remote access requires paid plan".into(),
        });
        let v = serde_json::to_value(&err).unwrap();
        assert_eq!(v["kind"], "error");
        assert_eq!(v["cmd_id"], "cmd-2");
        assert_eq!(v["code"], "entitlement");
        // code 全集逐字锁定(设计 §3.3)
        for (code, wire) in [
            (RemoteErrorCode::Entitlement, "entitlement"),
            (RemoteErrorCode::Busy, "busy"),
            (RemoteErrorCode::Invalid, "invalid"),
            (RemoteErrorCode::Internal, "internal"),
        ] {
            let v = serde_json::to_value(&code).unwrap();
            assert_eq!(v, wire);
        }
    }

    #[test]
    fn up_cmd_chat_send_roundtrip_and_wire_shape() {
        let frame = UpPayload::Cmd(CmdFrame {
            cmd_id: "cmd-1".into(),
            cmd: RemoteCmd::ChatSend(ChatSendArgs {
                conversation_id: Some("conv-1".into()),
                user_text: "继续".into(),
                agent_target: Some(AgentTargetRef {
                    tab_id: "t1".into(),
                    agent_id: "kimi-code".into(),
                    display_name: "Kimi Code".into(),
                    label: Some("Kimi Code #2".into()),
                }),
            }),
        });
        let s = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["kind"], "cmd");
        assert_eq!(v["cmd_id"], "cmd-1");
        assert_eq!(v["cmd"], "chat_send");
        assert_eq!(v["args"]["conversation_id"], "conv-1");
        assert_eq!(v["args"]["user_text"], "继续");
        assert_eq!(v["args"]["agent_target"]["tab_id"], "t1");
        // label 是可选增量字段(2026-09-20):Some 时序列化、roundtrip 保真
        assert_eq!(v["args"]["agent_target"]["label"], "Kimi Code #2");
        let back: UpPayload = serde_json::from_str(&s).unwrap();
        assert_eq!(back, frame);
        // conversation_id / agent_target 缺省 = None(新会话、无绑定)
        let minimal: UpPayload = serde_json::from_str(
            r#"{"kind":"cmd","cmd_id":"c","cmd":"chat_send","args":{"user_text":"hi"}}"#,
        )
        .unwrap();
        let UpPayload::Cmd(CmdFrame {
            cmd: RemoteCmd::ChatSend(args),
            ..
        }) = minimal
        else {
            panic!("expected chat_send cmd frame");
        };
        assert!(args.conversation_id.is_none());
        assert!(args.agent_target.is_none());
    }

    #[test]
    fn up_cmd_all_variants_roundtrip() {
        let frames = vec![
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c1".into(),
                cmd: RemoteCmd::ChatAbort(ChatAbortArgs {
                    conversation_id: "conv-1".into(),
                }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c2".into(),
                cmd: RemoteCmd::ChatNew,
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c3".into(),
                cmd: RemoteCmd::AgentsSnapshot,
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c4".into(),
                cmd: RemoteCmd::GrantRespond(GrantRespondArgs {
                    grant: GrantKind::TuiControl,
                    allow: true,
                    tab_id: Some("t1".into()),
                    pid: Some(8152),
                    agent_id: Some("claude-code".into()),
                    conversation_id: None,
                    keys: None,
                }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c5".into(),
                cmd: RemoteCmd::GrantRespond(GrantRespondArgs {
                    grant: GrantKind::AgentConfigEdit,
                    allow: false,
                    tab_id: None,
                    pid: None,
                    agent_id: Some("claude-code".into()),
                    conversation_id: Some("conv-1".into()),
                    keys: Some(vec!["model".into()]),
                }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c6".into(),
                cmd: RemoteCmd::AgentCommand(AgentCommandArgs {
                    tab_id: "t1".into(),
                    text: "/model".into(),
                    agent_id: "kimi-code".into(),
                }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c7".into(),
                cmd: RemoteCmd::InteractionAnswer(InteractionAnswerArgs {
                    tab_id: "t1".into(),
                    key: "1".into(),
                }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c8".into(),
                cmd: RemoteCmd::SessionsList,
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c9".into(),
                cmd: RemoteCmd::SessionRead(SessionReadArgs {
                    session_id: "s1".into(),
                }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c10".into(),
                cmd: RemoteCmd::SnapshotReq(SnapshotReqArgs { page: 2 }),
            }),
            UpPayload::Cmd(CmdFrame {
                cmd_id: "c11".into(),
                cmd: RemoteCmd::Ping,
            }),
        ];
        for frame in &frames {
            let s = serde_json::to_string(frame).unwrap();
            let back: UpPayload = serde_json::from_str(&s).unwrap();
            assert_eq!(&back, frame, "roundtrip failed for {s}");
        }
        // 无参命令不带 args 键;snapshot_req 的 page 缺省 1
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&frames[1]).unwrap()).unwrap();
        assert_eq!(v["cmd"], "chat_new");
        assert!(v.get("args").is_none(), "got: {v}");
        let parsed: UpPayload =
            serde_json::from_str(r#"{"kind":"cmd","cmd_id":"x","cmd":"snapshot_req","args":{}}"#)
                .unwrap();
        let UpPayload::Cmd(CmdFrame {
            cmd: RemoteCmd::SnapshotReq(args),
            ..
        }) = parsed
        else {
            panic!("expected snapshot_req cmd frame");
        };
        assert_eq!(args.page, 1);
    }

    #[test]
    fn up_cmd_tag_strings_match_spec_v1_set() {
        // 设计 §3.3 cmd 全集(v1)逐字锁定
        let cases = [
            (RemoteCmd::ChatNew, "chat_new"),
            (RemoteCmd::AgentsSnapshot, "agents_snapshot"),
            (RemoteCmd::SessionsList, "sessions_list"),
            (RemoteCmd::Ping, "ping"),
        ];
        for (cmd, wire) in cases {
            let v = serde_json::to_value(&cmd).unwrap();
            assert_eq!(v["cmd"], wire);
        }
    }

    #[test]
    fn up_cmd_rejects_camel_case_args_keys() {
        // Tripwire:args 字段一律 snake_case,camelCase 必须拒绝。
        let camel = r#"{"kind":"cmd","cmd_id":"c","cmd":"chat_send",
            "args":{"conversationId":"conv-1","userText":"hi"}}"#;
        let res: Result<UpPayload, _> = serde_json::from_str(camel);
        assert!(res.is_err(), "camelCase args keys must NOT deserialize");
        let camel = r#"{"kind":"cmd","cmd_id":"c","cmd":"agent_command",
            "args":{"tabId":"t1","text":"/m","agent_id":"k"}}"#;
        let res: Result<UpPayload, _> = serde_json::from_str(camel);
        assert!(res.is_err(), "camelCase args keys must NOT deserialize");
    }

    #[test]
    fn up_cmd_unknown_cmd_fails_closed() {
        // 不认识的 cmd:反序列化失败 → 入站分发回 error invalid
        // (fail-closed,绝不猜)。
        let res: Result<UpPayload, _> = serde_json::from_str(
            r#"{"kind":"cmd","cmd_id":"c","cmd":"delete_everything","args":{}}"#,
        );
        assert!(res.is_err());
    }

    #[test]
    fn limit_constants_match_server_spec_section_8() {
        // 规格 §8 限额表逐字锁定
        assert_eq!(MAX_FRAME_BYTES, 256 * 1024);
        assert_eq!(MAX_OUTBOUND_BUFFER, 256);
        assert_eq!(MAX_FRAME_RATE_PER_SEC, 100);
    }

    /// 分级丢弃判定(设计 §4.2):typed 判定(DownPayload::is_droppable)
    /// 与信封层探测(app_frame_is_droppable)必须逐变体一致 —— relay_client
    /// 的出站缓冲用后者,1-B 的 sink 侧用前者,漂移即「授权帧被丢」或
    /// 「delta 撑爆缓冲」。
    #[test]
    fn down_payload_is_droppable_matches_serialized_probe() {
        let conv = || "conv-1".to_string();
        let delta = |kind: u8| {
            let event = if kind == 0 {
                LlmEvent::TextDelta {
                    conversation_id: conv(),
                    message_id: "m1".into(),
                    delta: "x".into(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 0,
                }
            } else {
                LlmEvent::ReasoningDelta {
                    conversation_id: conv(),
                    message_id: "m1".into(),
                    delta: "x".into(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 0,
                }
            };
            DownPayload::Event(EventPayload {
                conversation_id: conv(),
                generation: 1,
                event,
            })
        };
        let grant = DownPayload::Event(EventPayload {
            conversation_id: conv(),
            generation: 1,
            event: LlmEvent::TuiControlGrantRequested {
                conversation_id: conv(),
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
        });
        let chat_finished = DownPayload::Event(EventPayload {
            conversation_id: conv(),
            generation: 1,
            event: LlmEvent::ChatFinished {
                conversation_id: conv(),
                finish_reason: "done".into(),
                error: None,
                warnings: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 0,
            },
        });
        let cases: Vec<(DownPayload, bool)> = vec![
            (delta(0), true),
            (delta(1), true),
            (grant, false),         // 授权类事件:同为 event 帧,绝不丢
            (chat_finished, false), // 非增量事件:不丢
            (
                DownPayload::AgentStatus(AgentStatusPayload { agents: vec![] }),
                false,
            ),
            (
                DownPayload::AgentEvent(AgentEventPayload {
                    tab_id: "t1".into(),
                    agent_id: "a".into(),
                    state: AgentEventState::Idle,
                    excerpt: String::new(),
                    options: vec![],
                    status: None,
                    cwd: None,
                }),
                false,
            ),
            (
                DownPayload::Snapshot(SnapshotPayload {
                    conversations: vec![],
                    tasks: vec![],
                    coding_mode: false,
                    device: DeviceInfo {
                        device_id: "d".into(),
                        device_name: "n".into(),
                        app_version: "v".into(),
                    },
                    page: 1,
                    has_more: false,
                    tasks_truncated: None,
                }),
                false,
            ),
            (DownPayload::Ack(AckPayload { cmd_id: "c".into() }), false),
            (
                DownPayload::Error(ErrorPayload {
                    cmd_id: "c".into(),
                    code: RemoteErrorCode::Internal,
                    message: "m".into(),
                }),
                false,
            ),
            // 带数据的响应帧(2026-09-15 吸收的四种):响应类一律不丢
            (
                DownPayload::SessionsList(SessionsListPayload {
                    cmd_id: "c".into(),
                    sessions: vec![],
                    truncated: None,
                    total_sessions: None,
                }),
                false,
            ),
            (
                DownPayload::SessionRead(SessionReadPayload {
                    cmd_id: "c".into(),
                    session_id: "s".into(),
                    events: vec![],
                    truncated: None,
                    total_events: None,
                }),
                false,
            ),
            (
                DownPayload::ChatNew(ChatNewPayload {
                    cmd_id: "c".into(),
                    conversation_id: "conv".into(),
                }),
                false,
            ),
            (
                DownPayload::Notice(NoticePayload {
                    conversation_id: "conv".into(),
                    text: "t".into(),
                }),
                false,
            ),
        ];
        for (payload, expect) in cases {
            assert_eq!(payload.is_droppable(), expect, "{payload:?}");
            let frame = AppFrame {
                v: 1,
                target_device_id: None,
                from_device_id: None,
                from_client_id: None,
                payload: serde_json::to_value(&payload).unwrap(),
            };
            assert_eq!(
                app_frame_is_droppable(&frame),
                expect,
                "信封层判定与 typed 判定漂移: {payload:?}"
            );
        }
        // 未知 kind / 缺字段:fail-safe 按不丢处理
        for raw in [
            serde_json::json!({"kind": "future_kind"}),
            serde_json::json!({"kind": "event"}), // 缺 event.kind
            serde_json::json!({"kind": "event", "event": {"kind": "tool_call_started"}}),
            serde_json::json!({}),
        ] {
            let frame = AppFrame {
                v: 1,
                target_device_id: None,
                from_device_id: None,
                from_client_id: None,
                payload: raw,
            };
            assert!(!app_frame_is_droppable(&frame), "未知形态必须按不丢处理");
        }
    }

    // ─── 带数据的响应帧(1-C 定形 → DownPayload 正式变体)tripwire ───
    //
    // 纪律与既有帧一致:kind 与原 cmd 同名 + cmd_id 对账、serde 全
    // snake_case(camelCase 键必须拒绝)、roundtrip。wire 形状与 1-C
    // 分发层 json! 组帧逐字段一致(inbound.rs 既有测试不改断言直接过)。

    #[test]
    fn sessions_list_payload_wire_shape_and_roundtrip() {
        let payload = SessionsListPayload {
            cmd_id: "cmd-1".into(),
            sessions: vec![serde_json::json!({"session_id": "s1", "total_events": 3})],
            truncated: None,
            total_sessions: None,
        };
        // DownPayload 视角:kind 与 cmd 同名、cmd_id 对账字段存在
        let v = serde_json::to_value(DownPayload::SessionsList(payload.clone())).unwrap();
        assert_eq!(v["kind"], "sessions_list");
        assert_eq!(v["cmd_id"], "cmd-1");
        assert_eq!(v["sessions"][0]["session_id"], "s1");
        assert_eq!(v["sessions"][0]["total_events"], 3);
        // 截断字段缺省省略(纯增量可选,旧 SPA 按「完整」处理)
        assert!(v.get("truncated").is_none(), "got: {v}");
        assert!(v.get("total_sessions").is_none(), "got: {v}");
        // struct 视角 roundtrip(四帧均含双 derive)
        let s = serde_json::to_string(&payload).unwrap();
        let back: SessionsListPayload = serde_json::from_str(&s).unwrap();
        assert_eq!(back, payload);
    }

    #[test]
    fn session_read_payload_wire_shape_and_roundtrip() {
        let payload = SessionReadPayload {
            cmd_id: "cmd-2".into(),
            session_id: "s1".into(),
            events: vec![serde_json::json!({"kind": "user-input", "session": "s1"})],
            truncated: None,
            total_events: None,
        };
        let v = serde_json::to_value(DownPayload::SessionRead(payload.clone())).unwrap();
        assert_eq!(v["kind"], "session_read");
        assert_eq!(v["cmd_id"], "cmd-2");
        // session_id 回显(SPA 按 (cmd_id, session_id) 双重对账)
        assert_eq!(v["session_id"], "s1");
        assert_eq!(v["events"][0]["kind"], "user-input");
        // 截断字段缺省省略(skip_serializing_if;旧 SPA 按「完整」处理)
        assert!(v.get("truncated").is_none(), "got: {v}");
        assert!(v.get("total_events").is_none(), "got: {v}");
        let s = serde_json::to_string(&payload).unwrap();
        let back: SessionReadPayload = serde_json::from_str(&s).unwrap();
        assert_eq!(back, payload);
    }

    /// 截断标记(2026-09-15 review I1/I4,R2 补 sessions_list):
    /// session_read 的 truncated / total_events、snapshot 的
    /// tasks_truncated、sessions_list 的 truncated / total_sessions
    /// 是纯增量可选字段 —— 截断时出现、缺省省略、roundtrip 保真。
    #[test]
    fn truncation_marker_fields_are_additive_optional() {
        let read = SessionReadPayload {
            cmd_id: "c".into(),
            session_id: "s".into(),
            events: vec![serde_json::json!({"kind": "user-input"})],
            truncated: Some(true),
            total_events: Some(500),
        };
        let v = serde_json::to_value(&read).unwrap();
        assert_eq!(v["truncated"], true);
        assert_eq!(v["total_events"], 500);
        let back: SessionReadPayload =
            serde_json::from_str(&serde_json::to_string(&read).unwrap()).unwrap();
        assert_eq!(back, read);
        // 旧 wire(无截断字段)仍可解析(serde default)。
        let legacy: SessionReadPayload =
            serde_json::from_str(r#"{"cmd_id":"c","session_id":"s","events":[]}"#).unwrap();
        assert_eq!(legacy.truncated, None);
        assert_eq!(legacy.total_events, None);

        let snap = SnapshotPayload {
            conversations: vec![],
            tasks: vec![],
            coding_mode: false,
            device: DeviceInfo {
                device_id: "d".into(),
                device_name: "n".into(),
                app_version: "v".into(),
            },
            page: 1,
            has_more: false,
            tasks_truncated: Some(true),
        };
        let v = serde_json::to_value(&snap).unwrap();
        assert_eq!(v["tasks_truncated"], true);
        let v_none = serde_json::to_value(SnapshotPayload {
            tasks_truncated: None,
            ..snap
        })
        .unwrap();
        assert!(v_none.get("tasks_truncated").is_none(), "got: {v_none}");

        let list = SessionsListPayload {
            cmd_id: "c".into(),
            sessions: vec![serde_json::json!({"session_id": "s1"})],
            truncated: Some(true),
            total_sessions: Some(2000),
        };
        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(v["truncated"], true);
        assert_eq!(v["total_sessions"], 2000);
        let back: SessionsListPayload =
            serde_json::from_str(&serde_json::to_string(&list).unwrap()).unwrap();
        assert_eq!(back, list);
        // 旧 wire(无截断字段)仍可解析(serde default)。
        let legacy: SessionsListPayload =
            serde_json::from_str(r#"{"cmd_id":"c","sessions":[]}"#).unwrap();
        assert_eq!(legacy.truncated, None);
        assert_eq!(legacy.total_sessions, None);
    }

    #[test]
    fn chat_new_payload_wire_shape_and_roundtrip() {
        let payload = ChatNewPayload {
            cmd_id: "cmd-3".into(),
            conversation_id: "conv-new".into(),
        };
        let v = serde_json::to_value(DownPayload::ChatNew(payload.clone())).unwrap();
        assert_eq!(v["kind"], "chat_new");
        assert_eq!(v["cmd_id"], "cmd-3");
        assert_eq!(v["conversation_id"], "conv-new");
        let s = serde_json::to_string(&payload).unwrap();
        let back: ChatNewPayload = serde_json::from_str(&s).unwrap();
        assert_eq!(back, payload);
    }

    #[test]
    fn notice_payload_wire_shape_and_roundtrip() {
        let payload = NoticePayload {
            conversation_id: "conv-1".into(),
            text: "输出过长已截断".into(),
        };
        let v = serde_json::to_value(DownPayload::Notice(payload.clone())).unwrap();
        assert_eq!(v["kind"], "notice");
        // notice 非命令响应:有 conversation_id、**无 cmd_id**
        assert_eq!(v["conversation_id"], "conv-1");
        assert_eq!(v["text"], "输出过长已截断");
        assert!(v.get("cmd_id").is_none(), "notice 不得带 cmd_id: {v}");
        let s = serde_json::to_string(&payload).unwrap();
        let back: NoticePayload = serde_json::from_str(&s).unwrap();
        assert_eq!(back, payload);
    }

    #[test]
    fn data_response_payloads_reject_camel_case_keys() {
        // Tripwire:cmd_id / session_id / conversation_id 是 snake_case
        // 对账字段,camelCase 形态必须拒绝(deny_unknown_fields)。
        let sessions_camel = r#"{"cmdId":"c","sessions":[]}"#;
        assert!(serde_json::from_str::<SessionsListPayload>(sessions_camel).is_err());
        let read_camel = r#"{"cmd_id":"c","sessionId":"s","events":[]}"#;
        assert!(serde_json::from_str::<SessionReadPayload>(read_camel).is_err());
        let new_camel = r#"{"cmd_id":"c","conversationId":"conv"}"#;
        assert!(serde_json::from_str::<ChatNewPayload>(new_camel).is_err());
        let notice_camel = r#"{"conversationId":"conv","text":"t"}"#;
        assert!(serde_json::from_str::<NoticePayload>(notice_camel).is_err());
    }

    #[test]
    fn classify_app_frame_covers_peer_v2_and_spa_tiers() {
        let mk = |target: Option<&str>, payload: serde_json::Value| AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: target.map(str::to_owned),
            from_device_id: None,
            from_client_id: None,
            payload,
        };

        let bye = classify_app_frame(&mk(
            Some("dev-a"),
            serde_json::json!({
                "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "1",
                "frame": { "type": "bye", "reason": "shutdown" }
            }),
        ));
        assert_eq!(bye.priority, OutboundPriority::P0Control);
        assert!(bye.front);
        assert!(!bye.droppable);

        for ty in [
            "hello",
            "read_request",
            "read_reply",
            "write_request",
            "write_reply",
            "grant_sync",
        ] {
            let meta = classify_app_frame(&mk(
                Some("dev-a"),
                serde_json::json!({
                    "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "2",
                    "frame": { "type": ty }
                }),
            ));
            assert_eq!(meta.priority, OutboundPriority::P0Control, "{ty}");
            assert!(!meta.front);
            assert!(!meta.droppable);
        }

        for edge in ["appeared", "waiting", "resolved", "exited"] {
            let meta = classify_app_frame(&mk(
                Some("dev-a"),
                serde_json::json!({
                    "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "3",
                    "frame": { "type": "agent_event", "event_kind": edge, "pane_id": "p1" }
                }),
            ));
            assert_eq!(meta.priority, OutboundPriority::P1Edge, "{edge}");
            assert!(!meta.droppable);
            assert!(meta.coalesce.is_none());
        }

        for telem in ["busy", "idle"] {
            let meta = classify_app_frame(&mk(
                Some("dev-a"),
                serde_json::json!({
                    "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "4",
                    "frame": { "type": "agent_event", "event_kind": telem, "pane_id": "p1" }
                }),
            ));
            assert_eq!(meta.priority, OutboundPriority::P2Telemetry, "{telem}");
            assert!(meta.droppable);
            assert_eq!(
                meta.coalesce,
                Some(CoalesceKey {
                    target_device_id: "dev-a".into(),
                    pane_id: "p1".into(),
                    channel: CoalesceChannel::RunState,
                })
            );
        }

        let status_upd = classify_app_frame(&mk(
            Some("dev-a"),
            serde_json::json!({
                "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "4",
                "frame": { "type": "agent_event", "event_kind": "status_update", "pane_id": "p1" }
            }),
        ));
        assert_eq!(status_upd.priority, OutboundPriority::P2Telemetry);
        assert_eq!(
            status_upd.coalesce,
            Some(CoalesceKey {
                target_device_id: "dev-a".into(),
                pane_id: "p1".into(),
                channel: CoalesceChannel::StatusUpdate,
            })
        );

        for ev in [
            "tui_control_grant_requested",
            "assistant_finished",
            "chat_finished",
            "tool_call_started",
            "tool_call_completed",
        ] {
            let spa_ev = classify_app_frame(&mk(
                None,
                serde_json::json!({"kind": "event", "event": {"kind": ev}}),
            ));
            assert_eq!(
                spa_ev.priority,
                OutboundPriority::P1Edge,
                "SPA 非增量事件 {ev} 必须统一走 P1Edge 保序"
            );
            assert!(!spa_ev.droppable);
        }

        let spa_delta = classify_app_frame(&mk(
            None,
            serde_json::json!({"kind": "event", "event": {"kind": "text_delta"}}),
        ));
        assert_eq!(spa_delta.priority, OutboundPriority::P2Telemetry);
        assert!(spa_delta.droppable);
        assert!(spa_delta.coalesce.is_none(), "SPA delta 不可被同键覆盖");
        assert!(!spa_delta.spa_terminal);
    }

    #[test]
    fn classify_app_frame_marks_sensitive_peer_content_and_spa_terminals() {
        let mk = |target: Option<&str>, payload: serde_json::Value| AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: target.map(str::to_owned),
            from_device_id: None,
            from_client_id: None,
            payload,
        };

        let read_ok = classify_app_frame(&mk(
            Some("dev-a"),
            serde_json::json!({
                "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "1",
                "frame": { "type": "read_reply", "request_id": "r1", "result": { "status": "ok", "text": "x" } }
            }),
        ));
        assert!(read_ok.sensitive_peer_content);
        assert!(!read_ok.protected_peer_control);

        let read_err = classify_app_frame(&mk(
            Some("dev-a"),
            serde_json::json!({
                "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "1",
                "frame": { "type": "read_reply", "request_id": "r1", "result": { "status": "err", "code": "stale_instance" } }
            }),
        ));
        assert!(!read_err.sensitive_peer_content);

        let exited = classify_app_frame(&mk(
            Some("dev-a"),
            serde_json::json!({
                "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "1",
                "frame": { "type": "agent_event", "event_kind": "exited", "pane_id": "p1" }
            }),
        ));
        assert!(!exited.sensitive_peer_content);
        assert!(exited.protected_peer_control);

        let grant_sync = classify_app_frame(&mk(
            Some("dev-a"),
            serde_json::json!({
                "kind": "peer", "v": 2, "stream_id": "s1", "stream_seq": "1",
                "frame": { "type": "grant_sync", "grant_id": "g1", "pane_id": "p1" }
            }),
        ));
        assert!(!grant_sync.sensitive_peer_content);
        assert!(grant_sync.protected_peer_control);

        let term = classify_app_frame(&mk(
            None,
            serde_json::json!({
                "kind": "event",
                "conversation_id": "conv-9",
                "generation": 42,
                "event": { "kind": "chat_finished" }
            }),
        ));
        assert!(term.spa_terminal);
        assert_eq!(
            term.spa_stream,
            Some(SpaStreamKey {
                conversation_id: "conv-9".into(),
                generation: Some(42),
            })
        );
    }
}
