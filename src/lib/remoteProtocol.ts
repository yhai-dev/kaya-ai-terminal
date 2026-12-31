// 远程控制(云中继)协议 TS 镜像(2026-09-15,Phase 1 任务 1-C 后续)。
//
// **唯一权威来源:`crates/kaya-core/src/remote/protocol.rs`** —— 本文件是
// 它的逐字段镜像,供后续远程 SPA 与 e2e 消费(浏览器端没有 Rust 类型)。
// 双侧同步纪律(项目 wire 惯例):任何帧形状 / 字符串常量 / 限额常量的
// 改动必须 Rust 与 TS 同 PR;golden 镜像测试
// `src/lib/__tests__/remoteProtocol.test.ts` 锁两侧常量同值与判别一致。
//
// 分层与 Rust 侧一致:
// - 信封层(Envelope,tag = "type"):relay 解析,字段与服务端规格
//   docs/superpowers/specs/2026-09-15-yunhou-relay-server-spec.md §6 对齐;
// - 应用层(tag = "kind"):relay 不解析 —— DownPayload(kaya → SPA)与
//   UpPayload(SPA → kaya 的 cmd 帧)。
//
// wire 一律 snake_case;类型即 wire 形状(字段名不得 camelCase 化)。

import type { LlmEvent } from "./llmTypes";
import type { AgentUiStatus, InteractionMenuOption } from "./tauri";

// ─── 限额常量(与 Rust protocol.rs / 服务端规格 §8 同值)────────────────────

export const PROTOCOL_VERSION = 1;
/** 单帧大小上限:256 KiB;超限 → closed reason=protocol。 */
export const MAX_FRAME_BYTES = 256 * 1024;
/** 每连接出站缓冲上限:256 帧;溢出 → closed reason=slow_consumer。 */
export const MAX_OUTBOUND_BUFFER = 256;
/** 每连接帧速率上限:100 帧/s(滑动窗口);超限 → closed reason=protocol。 */
export const MAX_FRAME_RATE_PER_SEC = 100;

// ─── 信封层(relay 解析,tag = "type")───────────────────────────────────────

/** 连接角色:device = kaya 桌面端;client = 浏览器/PWA。 */
export type Role = "device" | "client";

export interface HelloFrame {
  v: number;
  type: "hello";
  ticket: string;
  role: Role;
  /** device 角色必填。 */
  device_id?: string;
  device_name?: string;
  app_version?: string;
  /** client 角色必填 client_id;client_name 可选。 */
  client_id?: string;
  client_name?: string;
}

export interface RenewFrame {
  v: number;
  type: "renew";
  ticket: string;
}

export interface AppFrame {
  v: number;
  type: "app";
  /** client → relay 定向;device → relay 广播时缺省。 */
  target_device_id?: string;
  /** relay → 连接方补的来源信息(方向互斥)。 */
  from_device_id?: string;
  from_client_id?: string;
  /** 应用层 payload(信封层不透明;按 DownPayload / UpPayload 解读)。 */
  payload: unknown;
}

export interface RoomDevice {
  device_id: string;
  device_name: string;
  app_version: string;
  /** unix 秒。 */
  connected_at: number;
}

export interface HelloOkFrame {
  v: number;
  type: "hello_ok";
  room_devices: RoomDevice[];
  /** unix 秒。 */
  server_time: number;
}

export interface PresenceMeta {
  device_name: string;
  app_version: string;
}

export interface PresenceFrame {
  v: number;
  type: "presence";
  device_id: string;
  online: boolean;
  /** 上线时携带;下线帧缺省。 */
  meta?: PresenceMeta;
}

export interface TicketExpiringFrame {
  v: number;
  type: "ticket_expiring";
  retry_after_ms: number;
}

export interface UndeliverableFrame {
  v: number;
  type: "undeliverable";
  target_device_id: string;
}

/** closed 帧 reason 的已知全集(规格 §6.2)。Rust 侧有
 *  `#[serde(other)] Unknown` 前向兼容兜底:未来服务端新增 reason 时
 *  wire 上会出现本 union 之外的字符串,消费方应按未知值容错
 *  (与 Rust ClosedReason::Unknown 同语义),不要把解析写死。 */
export type ClosedReason =
  | "auth"
  | "entitlement"
  | "replaced"
  | "shutdown"
  | "slow_consumer"
  | "protocol"
  | "idle_timeout";

export interface ClosedFrame {
  v: number;
  type: "closed";
  reason: ClosedReason | (string & {});
}

export type Envelope =
  | HelloFrame
  | RenewFrame
  | AppFrame
  | HelloOkFrame
  | PresenceFrame
  | TicketExpiringFrame
  | UndeliverableFrame
  | ClosedFrame;

// ─── 应用层:下行(kaya → SPA,tag = "kind")─────────────────────────────────

/** agent 状态枚举(设计 §3.3 agent_event.state 全集;2026-09-20 起含
 *  status_update:状态栏字段变化增量,等价桌面 tui:interaction 同名 kind)。 */
export type AgentEventState =
  | "waiting"
  | "idle"
  | "running"
  | "resolved"
  | "appeared"
  | "exited"
  | "status_update";

/** error 帧的机器可读码(设计 §3.3 全集)。 */
export type RemoteErrorCode = "entitlement" | "busy" | "invalid" | "internal";

export interface EventPayload {
  kind: "event";
  conversation_id: string;
  /** 代次防护:每 turn 一个代次,重连/换端后旧代次残余帧静默忽略。
   * 契约:kaya 永不发 generation=0 的帧;乱序终结时(旧回合后于新回合
   * 结束)chat_finished 可能携带旧代次 —— SPA 对任何 chat_finished
   * 关闭当前活跃流,旧代次终结帧视为 no-op(自愈)。 */
  generation: number;
  event: LlmEvent;
}

export interface RemoteAgentStatusEntry {
  tab_id: string;
  agent_id: string;
  display_name: string;
  /** 快照只会出现 waiting / idle / running 三态。 */
  state: AgentEventState;
  excerpt: string;
  options: InteractionMenuOption[];
  /** 状态栏解析(2026-09-20,可选增量):模型 / thinking / 权限 / context;
   *  缺省 = 无解析结果,SPA 卡片状态行按缺省跳过。 */
  status?: AgentUiStatus;
  /** OSC 7 跟踪的 tab cwd(可选增量);缺省 = 未知。 */
  cwd?: string;
}

/** agent_status 帧:全量快照(等价桌面 agent_status_snapshot)。 */
export interface AgentStatusPayload {
  kind: "agent_status";
  agents: RemoteAgentStatusEntry[];
}

/** agent_event 帧:增量事件(等价桌面 tui:interaction 的远程形态)。 */
export interface AgentEventPayload {
  kind: "agent_event";
  tab_id: string;
  agent_id: string;
  state: AgentEventState;
  excerpt: string;
  options: InteractionMenuOption[];
  /** 状态栏解析(2026-09-20,可选增量),主要来自 status_update。 */
  status?: AgentUiStatus;
  /** OSC 7 跟踪的 tab cwd(可选增量);缺省 = 未知。 */
  cwd?: string;
}

export interface ConversationMeta {
  id: string;
  title: string;
  updated_at: number;
}

export interface DeviceInfo {
  device_id: string;
  device_name: string;
  app_version: string;
}

/** snapshot 帧:视图重建数据源;超帧上限按 page 分页。 */
export interface SnapshotPayload {
  kind: "snapshot";
  conversations: ConversationMeta[];
  /** 任务清单只读投影(形状随前端 store 投影)。 */
  tasks: unknown[];
  coding_mode: boolean;
  device: DeviceInfo;
  page: number;
  has_more: boolean;
  /** tasks 段被截断标记(缺省 = 完整;纯增量可选,旧 SPA 按「完整」处理)。 */
  tasks_truncated?: boolean;
}

export interface AckPayload {
  kind: "ack";
  cmd_id: string;
}

export interface ErrorPayload {
  kind: "error";
  cmd_id: string;
  code: RemoteErrorCode;
  message: string;
}

// ─── 带数据的响应帧(1-C 定形 → DownPayload 正式变体)───────────────────────
// cmd 回执类约定:**kind 与原 cmd 同名 + cmd_id 对账,不再另发 ack**;
// notice 非命令响应,无 cmd_id。

/** sessions_list 响应。sessions 是 audit SessionMeta 投影(不解析);
 * 超帧上限截断(与 session_read 同口径)。 */
export interface SessionsListPayload {
  kind: "sessions_list";
  cmd_id: string;
  sessions: unknown[];
  /** sessions 被帧上限截断标记(缺省 = 完整;纯增量可选)。 */
  truncated?: boolean;
  /** 截断时的原始会话总数(SPA 提示「仅列出前 N 个」用)。 */
  total_sessions?: number;
}

/** session_read 响应。session_id 回显请求值(双重对账)。 */
export interface SessionReadPayload {
  kind: "session_read";
  cmd_id: string;
  session_id: string;
  events: unknown[];
  /** events 被帧上限截断标记(缺省 = 完整;纯增量可选)。 */
  truncated?: boolean;
  /** 截断时的原始事件总数(SPA 提示「仅加载前 N 条」用)。 */
  total_events?: number;
}

/** chat_new 响应:返回新会话 id,后续 chat_send 携带它续上。 */
export interface ChatNewPayload {
  kind: "chat_new";
  cmd_id: string;
  conversation_id: string;
}

/** notice 帧:回合内提示(截断提示 / 空文本引导等);非命令响应。 */
export interface NoticePayload {
  kind: "notice";
  conversation_id: string;
  text: string;
}

export type DownPayload =
  | EventPayload
  | AgentStatusPayload
  | AgentEventPayload
  | SnapshotPayload
  | AckPayload
  | ErrorPayload
  | SessionsListPayload
  | SessionReadPayload
  | ChatNewPayload
  | NoticePayload;

// ─── 应用层:上行(SPA → kaya,tag = "kind")─────────────────────────────────

export interface AgentTargetRef {
  tab_id: string;
  agent_id: string;
  display_name: string;
  /** 桌面实例标签(如 "Kimi Code #2";可选增量,2026-09-20):
   *  缺省时 kaya 侧绑定前缀回退 display_name。 */
  label?: string;
}

export interface ChatSendArgs {
  /** 缺省 = 新会话。 */
  conversation_id?: string;
  user_text: string;
  agent_target?: AgentTargetRef;
}

export interface ChatAbortArgs {
  conversation_id: string;
}

export type GrantKind = "tui_control" | "agent_config_edit";

export interface GrantRespondArgs {
  grant: GrantKind;
  allow: boolean;
  /** tui_control 类必填。 */
  tab_id?: string;
  pid?: number;
  /** 两类共用(agent_config_edit 必填)。 */
  agent_id?: string;
  /** agent_config_edit 类必填。 */
  conversation_id?: string;
  keys?: string[];
}

export interface AgentCommandArgs {
  tab_id: string;
  text: string;
  agent_id: string;
}

export interface InteractionAnswerArgs {
  tab_id: string;
  key: string;
}

export interface SessionReadArgs {
  session_id: string;
}

export interface SnapshotReqArgs {
  /** 缺省 1(从 1 开始)。 */
  page?: number;
}

/** 上行命令全集(设计 §3.3 v1);无参命令不带 args。 */
export type RemoteCmd =
  | { cmd: "chat_send"; args: ChatSendArgs }
  | { cmd: "chat_abort"; args: ChatAbortArgs }
  | { cmd: "chat_new" }
  | { cmd: "agents_snapshot" }
  | { cmd: "grant_respond"; args: GrantRespondArgs }
  | { cmd: "agent_command"; args: AgentCommandArgs }
  | { cmd: "interaction_answer"; args: InteractionAnswerArgs }
  | { cmd: "sessions_list" }
  | { cmd: "session_read"; args: SessionReadArgs }
  | { cmd: "snapshot_req"; args: SnapshotReqArgs }
  | { cmd: "ping" };

/** cmd 帧:cmd_id 供 ack / error / 响应帧对账。 */
export type UpPayload = {
  kind: "cmd";
  cmd_id: string;
} & RemoteCmd;

// ─── 分级丢弃判定(与 Rust is_droppable / app_frame_is_droppable 同口径)─────
//
// 出站缓冲溢出时:只有 event 帧里的高频增量(text_delta / reasoning_delta)
// 可丢最旧;grant / 授权类事件(同走 event 帧但绝不丢)与 ack / error /
// snapshot / agent_* / 响应帧(sessions_list / session_read / chat_new /
// notice)一律不丢。未知 / 缺 kind 按不丢处理(fail-safe)。

/** typed 判定(镜像 Rust DownPayload::is_droppable)。 */
export function downPayloadIsDroppable(payload: DownPayload): boolean {
  return (
    payload.kind === "event" &&
    (payload.event.kind === "text_delta" || payload.event.kind === "reasoning_delta")
  );
}

/** 信封层(Value payload)判定(镜像 Rust app_frame_is_droppable):
 *  未知 / 缺字段一律不丢(fail-safe)。 */
export function appFrameIsDroppable(frame: AppFrame): boolean {
  const payload = frame.payload as { kind?: unknown; event?: { kind?: unknown } } | null;
  if (!payload || payload.kind !== "event") return false;
  const eventKind = payload.event?.kind;
  return eventKind === "text_delta" || eventKind === "reasoning_delta";
}
