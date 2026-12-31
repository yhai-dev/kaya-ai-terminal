// 全局状态:消息流、shell session、LLM 配置
//
// 持久化(v14):LLM + shell 配置 + scrubLevel + debugCapture + chatSessionId +
// chatSessionStartedAt + messages (sanitized) + currentConversationId。
// version bump 触发 migrate → 重置成默认值,避免旧 shape 缺字段。

import { create } from "zustand";
import { persist, createJSONStorage } from "zustand/middleware";
import i18n from "i18next";
import { scrubText, type ScrubLevel, type ScrubRedaction } from "./scrubber";
import { recordEvent } from "./audit";
import { selectThreadWorkContext, selectedThreadWorkContext } from "./coordinationThreadContext";
import { setLastSentImages } from "./lastSentImages";
// 仅类型引用:llm.ts 运行时 import 本模块,反向只取类型不会成环。
import type { OutboundImage } from "./llm";
import type { CodexRuntimeStatus } from "./codexRuntime";
import type {
  CodexCollaborationModeWire,
  CodexPermissionModeWire,
  CodexReasoningEffortWire,
} from "./llmClient";
import { sanitizeForPersist, sanitizeForPersistCached, expirePendingGrantRequests, resolvePendingInteractionNotices } from "./messagesPersist";
import type { Locale } from "./locale";
import { type AppInfo } from "./appInfo";
import { UPDATE_CHANNELS, type UpdateChannel } from "./updateChannel";
import { type UpdateCheckResult } from "./updateCheck";
// v43 统一模型库:库 provider 的原始切片(运行时快照,见
// AppState.modelLibraryProviders;2026-10-16 供应商分层 Task 11 起 v2)。
// type-only import —— 运行时不产生依赖,不会与 modelLibrary.ts → store.ts 成环。
import { profileProviderId, type ModelProvider } from "./modelLibrary";
// round-114 (P0-A): wrap zustand's StateStorage with trailing-edge debounce
// so LLM streaming (~20Hz set() during reasoning) coalesces into a single
// localStorage write per debounce window. Without this, every reasoning_delta
// fires a synchronous ~360KB JSON.stringify + localStorage.setItem that
// blocks the main thread. See src/lib/__tests__/debouncedStorage.test.ts.
import {
  createDebouncedStorage,
  createPreSerializedStorageBoundary,
  type DebouncedPersistStorage,
} from "./debouncedStorage";
import { parseDailyTime } from "./dailyTime";
// R5-K2(2026-09-02):addSchedule 的 prompt 截断复用 user input guard
// 同一把尺(按 UTF-8 字节 + code-point 边界,不切孤代理)。
// 无环:userInputGuard 只依赖 scrubber(scrubber 零依赖),不回 import store;
// store 经 messagesPersist 本就间接依赖它。
import { truncateToUtf8Bytes } from "./userInputGuard";
// v31: tab 内多窗格分屏 —— 布局二叉树纯函数(paneLayout.ts)。
// PaneLayoutNode 从 store re-export,消费方一律从 store.ts 引类型。
import { setSplitRatio } from "./paneLayout";
export type { PaneLayoutNode } from "./paneLayout";
import { gatedLegacyTodoWrite, gatedRemoteTodoWrite } from "./legacySchedulingGate";
import type { PaneLayoutNode } from "./paneLayout";
import {
  invalidateChatRuntimeSwitch,
  type ChatBoundary,
} from "./codexRuntime";

function remotePaneDeviceId(paneId: string): string | null {
  if (!paneId.startsWith("remote:")) return null;
  const rest = paneId.slice(7);
  const idx = rest.indexOf(":");
  if (idx <= 0 || idx >= rest.length - 1) return null;
  return rest.slice(0, idx);
}

function isRemotePaneId(paneId: string): boolean {
  return remotePaneDeviceId(paneId) !== null;
}

function gateTodoWrite<T>(
  isRemote: boolean,
  fallback: T,
  write: () => T,
  expectedWriterEpoch?: number,
): Promise<T> {
  return isRemote
    ? gatedRemoteTodoWrite(fallback, write, expectedWriterEpoch)
    : gatedLegacyTodoWrite(fallback, write, expectedWriterEpoch);
}

/** Module-level reference to the wrapped storage so `flushPersistedState()` */
// below can drain the pending write on app-quit / between tests. The
// generic parameter stays loose (`unknown`) so the same reference can
// be reassigned to any PersistStorage<PersistedAppState, unknown> built
// at store init time.
let persistedStorage: DebouncedPersistStorage<PersistedAppState> | null = null;
let hasRealPersistStorage = false;

// v2.1.14:localStorage 配额写爆的用户告知从节流 toast 改为 chat 内的
// system warning banner(用户反馈:toast 每 60s 重刷易忽略;banner 留在
// 会话里显眼、可回溯,且能写清「怎么解决」)。episode 语义:一段连续
// 故障只推一条 banner,写盘成功恢复后重置标志,再次故障再推。
// pushMessage 自身会触发一次 persist 写(仍会失败),有 active 标志在
// 不会递归推第二条。
// 注意:episode 是「每次 app 运行」粒度——banner 本身随 messages 持久化,
// 但模块级标志重启即重置,配额故障持续到重启后会推一条新 banner(贴在
// rehydrate 的旧 banner 下面)。这是刻意的:重启后重新告知符合预期。
let persistQuotaNoticeActive = false;

/**
 * persist 写盘失败(典型:QuotaExceededError)时由 debouncedStorage 的
 * onPersistFailure 钩子调用:往 chat 推一条 warning banner。导出供测试。
 */
export function notifyPersistQuotaFailure(): void {
  if (persistQuotaNoticeActive) return;
  persistQuotaNoticeActive = true;
  useStore.getState().pushMessage({
    role: "system",
    content: i18n.t("common:persistQuotaExceeded"),
    kind: "warning",
  });
}

/**
 * persist 写盘成功时由 onPersistSuccess 钩子调用:重置故障 episode 标志,
 * 下一段故障会重新推 banner。导出供测试。
 */
export function notifyPersistQuotaRecovered(): void {
  persistQuotaNoticeActive = false;
}

/**
 * 审查修复 Task 5(性能):store.messages 内存上限(保留最近 N 条,超出
 * 丢弃最旧)。Chat 全量渲染无虚拟化,messages 无界增长会让每次流式
 * append 的 map+spread 与 persist sanitize 越来越贵。
 * 配对安全:reasoning / toolCalls 都是 message 对象自身的字段
 * (MessageItem.tsx 的 ReasoningBlock 按 messageId 找的就是这条 message
 * 本身),整条 message 同进同出,丢弃最旧不会孤儿化任何 reasoning。
 */
export const MAX_STORE_MESSAGES = 1000;

function capMessages(messages: Message[]): Message[] {
  return messages.length > MAX_STORE_MESSAGES
    ? messages.slice(-MAX_STORE_MESSAGES)
    : messages;
}

// 审查修复 Task 5(性能):partialize 的 messages sanitize 脏检查缓存。
// zustand persist 在每次 setState 同步跑 partialize → sanitize 全部
// messages;LLM 流式之外的大量无关 setState(tab title/cwd、fontSize、
// shellAlive …)messages 根本没变,纯属 O(n) churn。实现已挪到
// messagesPersist.ts 的 sanitizeForPersistCached(2026-09-19 升级为逐条
// WeakMap 缓存:数组引用未变走整体快速路径;引用变了(流式 delta)只对
// 引用变化的那条消息重新 sanitize,未变消息复用上次产出)。正确性依赖
// 「store 里 messages 恒为不可变更新」这一不变量,与旧实现相同。

export type Role = "user" | "assistant" | "tool" | "system";

/**
 * v21: 3 态布局模式 (round-74 collapsible panes)
 *   - "split"           — 默认,chat + terminal 分屏,拖 splitter 可调比例
 *   - "chat-focused"    — chat 满屏,terminal 隐藏
 *   - "terminal-focused" — terminal 满屏,chat 隐藏
 */
export type ViewMode = "split" | "chat-focused" | "terminal-focused";

/**
 * v21: 上次活跃的 pane (user-input 跟踪)
 */
export type ActivePane = "chat" | "terminal";

/** v53(2026-09-25 总指挥角色,spec §4):指令确认模式 —— kaya 全局开关
 *  (非 per-agent)。"ask"(默认):agent 空闲时先问「现在执行吗」;
 *  "auto":直接派发排队任务(全量闸序不变,终端写入授权卡不受影响)。 */
export type CommanderConfirmMode = "ask" | "auto";

export interface ChatWorkspace {
  project_id: string;
  revision: string;
  grant_revision: string;
  directory_id?: string;
  canonical_root: string;
}

function parseChatWorkspace(value: unknown): ChatWorkspace | null {
  const row = value as Partial<ChatWorkspace> | null;
  if (!row || typeof row.project_id !== "string" || !row.project_id ||
      typeof row.canonical_root !== "string" || !row.canonical_root ||
      typeof row.grant_revision !== "string" || !/^\d+$/.test(row.grant_revision) ||
      typeof row.revision !== "string" || !/^\d+$/.test(row.revision)) return null;
  return { project_id: row.project_id, canonical_root: row.canonical_root,
    revision: row.revision, grant_revision: row.grant_revision,
    ...(typeof row.directory_id === "string" ? { directory_id: row.directory_id } : {}) };
}

/** 新分配的空 conversation 没有指纹；/sessions 打开后必须带原指纹首发。
 * 失效后只能重新打开或新建，避免把依赖上文的消息投给空线程。 */
type PendingChatThread = "invalidated" | {
  chatSessionId: string;
  conversationId: string;
  resumeFingerprint: string | null;
  attempt?: { turnId: string; ownerViewId: string };
};

export function isResumeFingerprint(value: unknown): value is string {
  return typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
}

function parsePendingChatThread(
  value: PendingChatThread | null | undefined, session: string, conversation: string,
): PendingChatThread | null {
  if (value == null) return null;
  if (typeof value !== "object" || !session || !conversation ||
      value.chatSessionId !== session || value.conversationId !== conversation ||
      (value.resumeFingerprint !== null && !isResumeFingerprint(value.resumeFingerprint))) return "invalidated";
  const attempt = value.attempt;
  return {
    chatSessionId: session, conversationId: conversation, resumeFingerprint: value.resumeFingerprint,
    ...(typeof attempt?.turnId === "string" && attempt.turnId && typeof attempt.ownerViewId === "string" && attempt.ownerViewId
      ? { attempt: { turnId: attempt.turnId, ownerViewId: attempt.ownerViewId } } : {}),
  };
}

function invalidateResume(pending: PendingChatThread | null): "invalidated" | null {
  return pending === "invalidated" || pending?.resumeFingerprint ? "invalidated" : null;
}

function pendingAfterSwitch(state: AppState, conversationId: string): PendingChatThread | null {
  return invalidateResume(state.pendingChatThread) ?? (conversationId && state.chatSessionId
    ? { chatSessionId: state.chatSessionId, conversationId, resumeFingerprint: null }
    : null);
}

/** 卡片上的 isCurrent 是审计查询时的快照，不能证明当前工作区和模型已有线程。 */
export function boundChatSessionId(state: AppState): string | null {
  const pending = state.pendingChatThread;
  if (!state.currentConversationId || pending === "invalidated" || pending?.resumeFingerprint === null ||
      (pending?.attempt && !state.llmStreaming)) return null;
  return state.chatSessionId;
}

/** 同一条首发的 IPC 确认、实时提交事件和重载恢复可以任意先后到达。 */
export function confirmChatThread(identity: import("./turnRecovery").LocalTurnIdentity): void {
  const state = useStore.getState();
  const pending = state.pendingChatThread;
  if (!pending || pending === "invalidated" || !pending.attempt ||
      pending.chatSessionId !== state.chatSessionId || pending.conversationId !== state.currentConversationId ||
      pending.chatSessionId !== identity.chat_session_id || pending.conversationId !== identity.conversation_id ||
      pending.attempt.turnId !== identity.turn_id || pending.attempt.ownerViewId !== identity.owner_view_id ||
      identity.inline_optimize_attempt_id || (identity.turn_origin && identity.turn_origin !== "desktop")) return;
  useStore.setState({ pendingChatThread: null });
  flushPersistedState();
}

export type ToolCallStatus =
  | "pending"
  | "running"
  | "done"
  | "error";

export interface ToolCall {
  id: string;
  name: string;
  args: Record<string, unknown>;
  status: ToolCallStatus;
  output?: string;
  /** 当 output 超过软上限(OUTPUT_SOFT_LIMIT)时,完整文本放这里,UI "展开" 按钮读它 */
  outputFull?: string;
  /** output 已被截断的标志 —— MessageItem 据此决定是否渲染 "展开" 按钮 */
  outputTruncated?: boolean;
  /** scrubber 实际命中并 redact 的类目 + 命中次数;UI 用它画 badge */
  redactions?: ScrubRedaction[];
  /** run_shell 子进程退出码 */
  exitCode?: number;
  /** run_shell 8s 超时是否触发(进程被 kill) */
  timedOut?: boolean;
  /** scrubber 是否实际命中过 redaction(用于显示 [已脱敏] 提示) */
  hadRedactions?: boolean;
  error?: string;
  startedAt: number;
  finishedAt?: number;
}

/** 任务清单条目 —— 前端权威，随 store 持久化到 localStorage。
 *  (2026-09-21 重设计:「全局 Todo」合一实体拆回两实体,本类型与
 *  记录型 actions 还原自合并前基线 a262807a^,
 *  spec: docs/superpowers/specs/2026-09-21-cross-agent-todolist-design.md) */
export interface Task {
  id: string;
  title: string;
  completed: boolean;
  /** 进行中标记(v36);undefined = false,旧条目天然兼容(同 v35 folderId 先例)。
   *  与 completed 互斥:勾选完成时清掉它,标记进行中时清掉 completed。 */
  inProgress?: boolean;
  createdAt: number;
  updatedAt: number;
  /** 所属文件夹 id;undefined/null = 未分组。v35 新增,旧条目天然兼容。 */
  folderId?: string | null;
  /** v46(2026-09-19 任务归档):归档标记;undefined = false,旧条目天然
   *  兼容(同 v35 folderId / v36 inProgress 先例,migrate 无需迁移行)。
   *  归档不动 completed/inProgress,保留 folderId —— 恢复后回到原分组。
   *  归档任务不进主列表 / LLM 任务投影 / taskChat 序号。 */
  archived?: boolean;
}

/** 任务文件夹(v35):任务可按文件夹分组,折叠状态随 store 持久化。 */
export interface TaskFolder {
  id: string;
  name: string;
  createdAt: number;
  collapsed: boolean;
}

/** v68(2026-11-30 项目维度 Agent 列表):用户定义的工作区项目（Git 仓库型或目录型）。
 *  仅用于侧栏展示归组、折叠持久化与项目内快捷启动，不替代协同层单目录能力授权。 */
export type WorkspaceProjectKind = "git" | "directory";

export interface WorkspaceProject {
  id: string;
  name: string;
  kind: WorkspaceProjectKind;
  repoKey?: string;
  repoUrl?: string;
  directoryPath?: string;
  knownDirs?: string[];
  collapsed: boolean;
  createdAt: number;
}

export interface AddWorkspaceProjectInput {
  name: string;
  kind: WorkspaceProjectKind;
  repoKey?: string;
  repoUrl?: string;
  directoryPath?: string;
  knownDirs?: string[];
  collapsed?: boolean;
}

export interface UpdateWorkspaceProjectPatch {
  name?: string;
  kind?: WorkspaceProjectKind;
  repoKey?: string;
  repoUrl?: string;
  directoryPath?: string;
  collapsed?: boolean;
}

export type WorkspaceProjectMutationResult =
  | { ok: true; project: WorkspaceProject }
  | { ok: false; error: "empty_name" | "missing_target" | "duplicate" | "not_found" };

// ---- 跨 Agent ToDoList(2026-09-21 重设计,spec §3;2026-10-10 感知底座
// 重做为四态,spec 2026-10-09-todo-perception-foundation §3)----
// 与任务清单(Task)是两种实体:清单记长期待办,todoList 记「待派发给
// 某个 agent 执行并验收」的条目。done 是状态(2026-10-10 起,推翻
// 「done 不是状态、pass 即删」):验收/观察确认完成后持久留痕,容量
// DONE_MAX_ITEMS=50 FIFO;failed 带结构化 failCause。
export type AgentTodoState = "pending" | "running" | "done" | "failed";

/** failed 的结构化分类(2026-10-10,spec §3.1):agent_failed=验收确认执行
 *  失败;sensing_failed=感知不收敛(证据不足超阈值);target_gone=目标
 *  退出/关闭;env_blocked=环境阻断(无 key/无付费)超时。failReason 保留
 *  为人读文本。 */
export type AgentTodoFailCause =
  | "agent_failed"
  | "sensing_failed"
  | "target_gone"
  | "env_blocked";

export interface AgentTodoRemoteAttempt {
  /** 单次派发尝试的唯一不可复用身份（item-level 可选，兼容 v69 旧持久化条目）。 */
  attemptId?: string;
  status: "sending" | "pending_grant";
  deviceId: string;
  deviceName?: string;
  paneId: string;
  tabId: string;
  agentId: string;
  generation: string;
  grantId?: string;
  startedAt: number;
}

export interface RemoteTodoDispatchSnapshot {
  title: string;
  brief: string;
  context?: string;
  precondition?: string;
  reflection?: AgentTodo["reflection"];
  target: { agentId: string; deviceId?: string; paneId?: string };
}

export interface SetAgentTodoRemoteAttemptGuard {
  expectedAttempt?: AgentTodoRemoteAttempt | null;
  expectedTodo?: RemoteTodoDispatchSnapshot;
}

/** 精确比对两个 remoteAttempt 身份字段，用于跨 await CAS 校验。 */
export function remoteAttemptsEqual(
  a: AgentTodoRemoteAttempt | null | undefined,
  b: AgentTodoRemoteAttempt | null | undefined,
): boolean {
  if (!a && !b) return true;
  if (!a || !b) return false;
  return (
    a.attemptId === b.attemptId &&
    a.status === b.status &&
    a.deviceId === b.deviceId &&
    a.paneId === b.paneId &&
    a.tabId === b.tabId &&
    a.agentId === b.agentId &&
    a.generation === b.generation &&
    a.grantId === b.grantId &&
    a.startedAt === b.startedAt
  );
}

function reflectionsEqual(
  a: AgentTodo["reflection"] | undefined,
  b: AgentTodo["reflection"] | undefined,
): boolean {
  if (!a && !b) return true;
  if (!a || !b) return false;
  return a.cause === b.cause && a.suggestion === b.suggestion && a.ts === b.ts;
}

/** 校验 Todo 内容与目标绑定是否仍与派发前快照一致。 */
export function matchesRemoteDispatchSnapshot(
  todo: AgentTodo,
  snapshot: RemoteTodoDispatchSnapshot,
): boolean {
  return (
    todo.title === snapshot.title &&
    todo.brief === snapshot.brief &&
    todo.context === snapshot.context &&
    todo.precondition === snapshot.precondition &&
    reflectionsEqual(todo.reflection, snapshot.reflection) &&
    todo.target.agentId === snapshot.target.agentId &&
    todo.target.deviceId === snapshot.target.deviceId &&
    todo.target.paneId === snapshot.target.paneId
  );
}

export interface AgentTodoRemoteUpdate {
  taskId: string;
  // 对账失败须仍属该设备的 down 轮次；失败与本条目摘钉原子提交。
  reconcileDeviceId?: string;
  // 在 gated write 内同步运行；订阅者已替换条目时不清理新轮运行态。
  onApplied?: () => void;
}

export interface AgentTodo {
  id: string;
  title: string;
  /** 交接内容 + 验收标准(必填,跨 Agent 上下文本体)。 */
  brief: string;
  /** 源上下文摘要(wire 时过 scrub)。 */
  context?: string;
  /** 跨机协同(2026-10-15,Task 8):远程目标设备 id。有值 = 该条目派发到
   *  对端设备执行(peerDispatch),paneId 为 `remote:<deviceId>:<tabId>`
   *  合成值;缺省 = 本机目标,行为与此前完全一致。item-level 可选,旧条目
   *  天然缺省。 */
  target: { agentId: string; paneId?: string; deviceId?: string };
  sourcePaneId?: string;
  /** 执行前置(自然语言,时机判断依据)—— 只是元数据,不再有
   *  met/pending 状态翻转(v49 的 preconditionState 已删)。 */
  precondition?: string;
  /** 盯这个 pane 的 busy→idle 作为时机信号。 */
  watchPaneId?: string;
  state: AgentTodoState;
  /** failed 时给用户看的原因(来自验收 verdictSummary)。 */
  failReason?: string;
  /** failed 的结构化分类(2026-10-10);与 failReason 同生命周期。 */
  failCause?: AgentTodoFailCause;
  /** done(2026-10-10):完成时间戳(FIFO 按它排最旧)。 */
  completedAt?: number;
  /** done:验收/观察结论摘要或「用户人工确认」。 */
  verdictSummary?: string;
  /** done:证据来源引用(≤500 字符,写入方校验,超长整条忽略),如
   *  「git log 新增 2 个 commit」;不存证据本体。 */
  evidence?: string;
  /** v53(2026-09-25 总指挥角色,spec §6.3):验收 fail 后的归因结论
   *  (reflect 回合写入)。item-level 可选,旧条目天然缺省。
   *  retry 保留(重派 prompt 携带);进入 failed 清掉上一轮旧归因
   *  (等新 reflect 覆写),翻离 failed 一并清(与 failReason 同口径);
   *  Done 核销/删除连带消失。 */
  reflection?: { cause: string; suggestion: string; ts: number };
  /** v53(同上,spec §6.4):auto 模式反思后已自动重试过一次的标记
   *  (单发上限,防无限循环);用户手动重试清掉,重新允许自动重试。 */
  autoRetriedAfterReflect?: boolean;
  /** 派发尝试次数(上限见 spec §5;重试清零)。 */
  attempts: number;
  /** 新条目为 false；任何派发或接管都永久置 true。历史缺省 = 未知，
   *  迁移时按可能已投递处理，retry 清零 attempts 也不会擦掉执行史。 */
  everDispatched?: boolean;
  createdAt: number;
  dispatchedAt?: number;
  /** 2026-09-26 接管(spec 2026-09-26-todo-adopt-realtime-design.md §3):
   *  本条目当前 running 态来自 adopt(观测到目标在忙而认领)而非派发。
   *  标记用途:退出归位不烧 attempts(从没消耗过派发);真实派发
   *  (markAgentTodoRunning)时清掉,此后恢复普通派发条目语义。 */
  adopted?: boolean;
  /** 接管触发来源:"pane" = 显式 paneId 命中;"agent_fallback" =
   *  agentId 唯一忙实例兜底。供误判率统计与 v2 excerpt 相关性校验。 */
  adoptedFrom?: "pane" | "agent_fallback";
  adoptedAt?: number;
  /** 跨机链路观测(2026-10-16,Task 9 断线语义):仅远程条目
   *  (target.deviceId)使用。linkState "up" = 与执行设备链路正常
   *  (派发成功 / 对账确认在跑);"down" = 对端离线(bye / presence 离线)
   *  或本机重启后对账未落定,UI 显示「重连中」;downSince 是首次标 down
   *  的时间(重复标 down 不刷新)。item-level 可选,旧条目天然缺省。 */
  remoteLink?: { deviceId: string; linkState: "up" | "down"; downSince?: number };
  /** 本轮远程派发的 wire task_id(2026-10-18 发版 review C1):执行端 task_id
   *  去重是「受理即登记」的 256 FIFO,复用条目 id 当 task_id 会把重试/重派
   *  误判成重放拒绝 —— 每轮远程派发(含重试/重派)新铸一个;旧轮迟到帧经
   *  wireTaskIdOf/反向解析失配自然丢弃。仅远程条目使用;item-level 可选,
   *  旧条目/未派发条目天然缺省,缺省时 wire 口径回落条目 id(旧版形态)。 */
  remoteTaskId?: string;
  /** 远程派发在途/待授权尝试态（持久化，防止重发与重启/断线恢复后双执行）。 */
  remoteAttempt?: AgentTodoRemoteAttempt;
}

/** 合法迁移表(2026-10-10 四态,spec §3.1):pending → running(派发)/
 *  failed / done(观察核销);running → done(验收)/ failed / pending
 *  (归位);failed → pending(重试/重派)/ running(仅 sensing_failed
 *  的「重新观察」)/ done(标记完成);done 不可迁移,只能删除。 */
export const AGENT_TODO_TRANSITIONS: Record<AgentTodoState, AgentTodoState[]> = {
  pending: ["running", "failed", "done"],
  running: ["done", "failed", "pending"],
  failed: ["pending", "running", "done"],
  done: [],
};

/** done 区容量上限(2026-10-10,spec §3.1):超限 FIFO 移除最旧
 *  completedAt(静默;「清空已完成」是显式清口)。 */
export const DONE_MAX_ITEMS = 50;

export function canAgentTodoTransition(from: AgentTodoState, to: AgentTodoState): boolean {
  return AGENT_TODO_TRANSITIONS[from].includes(to);
}

/** addAgentTodo 入参:title/brief 必填(空即拒绝,返回 null)。 */
export interface EnqueueAgentTodoInput {
  title: string;
  brief: string;
  /** deviceId(2026-10-15,Task 8):远程目标设备;缺省 = 本机。 */
  target: { agentId: string; paneId?: string; deviceId?: string };
  sourcePaneId?: string;
  context?: string;
  precondition?: string;
  watchPaneId?: string;
}

/** 提炼出来但尚未确认的任务草稿（只有标题）。 */
export interface TaskDraft {
  title: string;
}

/** C 工作流(2026-08-16):terminal_write 授权请求卡片的状态机。
 *
 * 2026-10-16(跨机协同 Task 10):同一卡片组件承载跨机授权卡 ——
 * `origin` 缺省 / "local" = 本机 LLM 的 terminal_write 授权(行为与
 * 此前完全一致);对象形态 = peer 卡:direction "incoming" = 本机是
 * 发起端(卡标「目标设备」),"local_exec" = 本机是执行端(卡标
 * 「来自设备」)。item-level 可选,旧持久化卡片天然缺省(= local),
 * migrate 无需迁移行(同 v35 folderId 先例)。 */
export type GrantRequestOrigin =
  | "local"
  | { deviceId: string; deviceName?: string; direction: "incoming" | "local_exec" };

export interface GrantRequest {
  tab_id: string;
  /** 展示用 tab 标题(请求时快照,取不到时回落 tab_id,同 controlGrants.ts 的 tabLabel)。 */
  tab_label: string;
  agent_id: string;
  pid: number;
  status: "pending" | "granted" | "denied" | "superseded" | "expired";
  /** 该授权请求在 wire 上的会话归属(2026-10-23 #129):来自
   *  `tui_control_grant_requested` 事件的 conversation_id,建卡时定格。 */
  conversation_id?: string;
  /** 跨机授权卡来源标注(见上方 GrantRequestOrigin 注释)。 */
  origin?: GrantRequestOrigin;
  /** 跨机授权卡专用:peer v2 的 grant_id。 */
  grant_id?: string;
  /** 跨机授权卡专用:目标/来源设备 ID。 */
  device_id?: string;
  /** 跨机授权卡专用:设备展示名快照。 */
  device_name?: string;
  /** 跨机授权卡专用:绑定实例代际。 */
  generation?: string;
  /** 跨机授权卡专用:派发文本预览(对端出门已过脱敏与截断)。 */
  preview?: string;
  /** 跨机授权卡创建来源:仅 desktop_llm 允许自动续跑桌面 LLM 回合。 */
  grant_source?: "desktop_llm" | "direct_slash" | "todo_dock" | "local_exec";
}

/** P2-F1(2026-08-17):agent_config edit 授权请求卡片的状态机。
 *  授权绑定 (conversation_id, agent_id)——新聊天会话必须重新询问。 */
export interface ConfigEditRequest {
  /** 回写 agent_config_edit_respond 用;不展示。 */
  conversation_id: string;
  agent_id: string;
  /** 将被修改的配置文件绝对路径。 */
  path: string;
  /** 待合并的顶层键名(Rust 侧保证只发键名,不发值)。 */
  keys: string[];
  status: "pending" | "granted" | "denied" | "superseded" | "expired";
}

/**
 * 2026-10-21 通用 Agent 配置优化:建议卡的一条建议。
 *
 * 值已双层脱敏(键名敏感词表 + secret scrub),与 LLM 所见一致 ——
 * 用户看到的不比模型少,也不比模型多。
 *
 * 分组:
 * - `actionable` —— 可勾选(进入一次性 patch 级授权);
 * - `manual` —— 拒写键 / 白名单外,只展示手动指引,不可勾选;
 * - `rejected` —— 被安全闸拦下(折叠展示,透明不静默)。
 */
export interface ConfigOptimizeItem {
  keyPath: string;
  current: unknown;
  proposed: unknown;
  /** `fix` 事实修正 / `doc` 官方推荐 / `kaya` kaya 意见。 */
  grade: "fix" | "doc" | "kaya";
  reason: string;
  /** `doc` / `metadata` / `kaya_default`。 */
  sourceKind: "doc" | "metadata" | "kaya_default";
  sourceRef: string;
  group: "actionable" | "manual" | "rejected";
  /** 被拒原因(固定短码);可勾选项恒为 null。 */
  rejectReason?: string | null;
}

/** 单项读回结果(通用读回骨架)。 */
export interface ConfigOptimizeOutcome {
  keyPath: string;
  expected: unknown;
  actual: unknown;
  verdict: "verified" | "mismatch" | "read_failed";
}

/** 验证报告(写完读回的结果)。 */
export interface ConfigOptimizeReport {
  proposalId: string;
  agentId: string;
  path: string;
  outcomes: ConfigOptimizeOutcome[];
  /** 全部验证通过。 */
  verified: boolean;
  /** 验证失败已自动回滚(配置恢复原值)。 */
  rolledBack: boolean;
  /** 写前备份路径(.bak)。 */
  backupPath: string | null;
  /** 备份内容哈希(撤销前复核 .bak 是否被后续写覆盖)。 */
  backupHash: string | null;
  /** 撤销是否可用(落盘回执是进程内状态,重启即清 → 撤销置灰)。 */
  undoAvailable: boolean;
  /** 待生效确认的键(状态栏可见键,Phase 2)。 */
  awaitingConfirmation: string[];
}

/**
 * 2026-10-21 通用 Agent 配置优化:建议卡状态机。
 *
 * 授权是**一次性**的(proposal 哈希绑定、用后即焚、内存态、重启即清)——
 * 所以 pending 卡片在 rehydrate 后一律翻 `expired`(同 grantRequest /
 * configEditRequest,见 messagesPersist.ts)。
 */
export interface ConfigOptimizeProposal {
  proposalId: string;
  conversationId: string;
  agentId: string;
  /** 将被修改的配置文件绝对路径。 */
  path: string;
  items: ConfigOptimizeItem[];
  status:
    | "pending"
    | "applied"
    | "rolled_back"
    /** 验证未通过**且**自动回滚也失败 —— 配置留着未经验证的新值。 */
    | "apply_failed"
    /** apply **命令**本身失败(授权失效 / 提案陈旧 / 写盘报错)——
     *  配置未被改动。与 apply_failed 区分:那一条是「写进去了但没验过」,
     *  这一条是「压根没写」。 */
    | "apply_error"
    | "expired"
    | "undone"
    | "dismissed";
  /** 写完读回的验证报告(应用后才有)。 */
  report?: ConfigOptimizeReport;
  /** 待生效确认的截止时间戳(ms);超期翻「未确认」。 */
  confirmDeadline?: number;
  /** 撤销是否可用(落盘回执是**进程内**状态,重启即清 → 重启后的卡片
   *  撤销按钮置灰)。刚应用完为 true。 */
  undoAvailable?: boolean;
  /** 2026-10-21 Phase 2:状态栏已解析到目标值 → 语义后验确认「已生效」。 */
  confirmed?: boolean;
  /** 已确认的状态栏维度。 */
  confirmedDimensions?: string[];
  /** 2026-10-22(配置优化内联进设置页):提案来源入口。
   *  `"settings"` = 设置页「分析配置」按钮触发的 inline 回合 —— 建议卡
   *  在设置页「配置优化」卡内渲染,不在 Chat 消息流上屏(消息带
   *  `hiddenInChat`);缺省 = 聊天入口(用户在聊天里让 AI 分析 /
   *  装机引导 toast),建议卡照旧渲染在消息流。 */
  origin?: "settings";
}

/** v41(2026-09-02 schedule_manage):chat 内 LLM 定时任务变更
 *  (add / remove / set_enabled)的一次性授权卡片状态机。与
 *  ConfigEditRequest 的结构性差异:schedules 真相源在前端 store,
 *  批准时卡片 handler 直接调 store action,不需要 Rust 侧 grant
 *  store / respond Tauri 命令。 */
export interface ScheduleChangeRequest {
  /** 变更请求 id(事件 change_id;同指纹 pending 卡翻 superseded 用)。 */
  changeId: string;
  action: "add" | "remove" | "set_enabled";
  status: "pending" | "granted" | "denied" | "superseded" | "expired";
  /** remove / set_enabled 的目标任务 id。 */
  scheduleId?: string;
  /** set_enabled 的目标开关态。 */
  enabled?: boolean;
  /** add 的任务文本(展示截断预览)。 */
  prompt?: string;
  scheduleKind?: "interval" | "daily";
  intervalMinutes?: number;
  dailyTime?: string;
  /** add 可选:次数上限(≥1;undefined = 不限)。 */
  maxRuns?: number;
  /** 决策时摘要快照(2026-09-07 review round-3 F-1):创建时写入,
   *  respond 各终态翻牌(granted/denied/expired)时更新为决策时版本
   *  (含 runCount 重置增强)。终态行渲染优先用它 —— 否则批准 remove
   *  后任务已删,live 重算的摘要回落裸 UUID,用户看着卡片从 prompt
   *  标签翻成 UUID,持久记录也留不住可读文本。pending 卡不用快照,
   *  保持 live 计算(卡片挂起期间用户可能在 Settings 改过任务)。
   *  旧持久化卡片无此字段 → 终态行回落 live 重算(同修复前)。
   *  已知取舍(review round-4 H-3):快照是决策时 locale 渲染好的字符
   *  串 —— 用户切换语言后,live 重算的 pending 卡会重新本地化,终态
   *  行仍显示旧语言快照(修复前终态行随 locale 重渲染)。记录文本应
   *  忠于决策时刻,冻结是特性不是 bug。 */
  summarySnapshot?: string;
}

/** B 工作流(2026-08-16):tab 内 AI CLI 等待交互确认的通知卡片状态机。 */
export interface InteractionNotice {
  tab_id: string;
  /** 展示用 tab 标题(事件时快照,同 controlGrants.ts 的 tabLabel)。 */
  tab_label: string;
  agent_id: string;
  /** 命中的画面片段(已 scrub,≤200 字符,仅本地展示)。 */
  excerpt: string;
  /** waiting 时解析出的菜单选项(待决策条列出各序号含义,输入框敲
   *  数字经 interaction_answer 写回 TUI);无菜单为空/缺省。 */
  options?: { key: string; label: string }[];
  /** answered:用户已在卡片上做出选择并写回 TUI(answer_label 为所选)。 */
  status: "pending" | "focused" | "dismissed" | "resolved" | "answered";
  /** status === "answered" 时所选选项的 label(摘要行展示)。 */
  answer_label?: string;
  /** 远程交互卡来源设备名（本地卡缺省）。 */
  deviceName?: string;
  /** 远程交互卡不可应答原因（observe_only / stale / offline / incompatible_version）。 */
  unavailableReason?: string;
}

/** chat slash 命令(2026-08-18):`/agents` 绑定的目标 agent 快照。
 *  转发 host 卡片需要 agent 身份(agentId/displayName),切换便签与
 *  头部需要 tab 标签(label),只存 paneId 不够。 */
export interface AgentTargetBinding {
  tabId: string;
  agentId: string;
  displayName: string;
  /** 绑定快照的 tab 标签。 */
  label: string;
  /** 跨机目标设备 id：远程绑定时 tabId 保持 UI 合成 paneId (`remote:<deviceId>:<paneId>`),
   *  上行 llm_chat 时由 llm.ts 拆出原生 tab_id UUID。 */
  deviceId?: string;
  /** 设备名快照(对端可控文本,纯展示;缺省回落 deviceId)。 */
  deviceName?: string;
  /** 远程绑定实例代际；未知时禁止发送到 Agent。 */
  generation?: string;
}

/** `/agents` 卡片 facet:items 为查询快照,label 已过 aggressive input
 *  guard(Round3 M-2,防 pane 标题把 PII 带进上下文与持久化)。 */
export interface AgentsNotice {
  items: {
    tabId: string;
    agentId: string;
    displayName: string;
    waiting: boolean;
    /** pane 标题(查询时快照,guard 后文本,展示用)。 */
    label: string;
    deviceId?: string;
    deviceName?: string;
    generation?: string;
    accessMode?: "observe" | "control";
  }[];
}

/** `/sessions` 卡片 facet(2026-08-18):历史对话 session 列表,数据源是
 *  audit trail(audit_list_sessions 的 SessionMeta 投影,snake_case →
 *  camelCase 显式映射在 chatCommands.showSessionsCard)。点「查看」另推一条
 *  只读历史消息,不回写卡片,故卡片无 pending 语义,rehydrate 无需翻态
 *  (对照 agentsNotice;按钮动作 fail-closed,session 目录被清理时
 *  audit_read_session 报错走 toast)。字段刻意最小化(复审 Minor-3:曾经
 *  带 lastEventAt/totalEvents,卡片不渲染即死字段,已删 —— 渲染前若再
 *  需要某字段,先确认有读者再加)。 */
export interface SessionsNotice {
  items: {
    sessionId: string;
    startedAt: number;
    /** 该 session 的用户输入条数(audit user-input 事件计数)。 */
    userInputs: number;
    /** 是否当前活跃 session(查询时快照)。 */
    isCurrent: boolean;
  }[];
}

/** 2026-10-02 粘贴图片(spec 2026-10-02-chat-image-paste-design.md):
 *  用户消息携带的图片条目。**内存 only** —— base64 dataUrl 每张可达数
 *  MB,落 localStorage 会瞬间打爆 5MB 配额;persist 前由
 *  messagesPersist.sanitizeForPersist 剥离(只留 imageCount 占位,
 *  与 retryText 同一剥离先例)。 */
export interface MessageImage {
  id: string;
  mime: string;
  /** dataURL 强引用。**内存 only** 且可被淘汰:32 MiB live 预算
   *  (imageBudget.ts)淘汰最旧合格终态消息 payload 时置 undefined
   *  (保留 path / id / mime / bytes 供「发送给 agent」路径交接);
   *  persist 剥离语义不变(sanitizeMessageForPersist 整体摘 images,
   *  只留 imageCount)。 */
  dataUrl?: string;
  bytes: number;
  /** P2 落盘后的绝对路径(Task 9 填)。 */
  path?: string;
}

export interface Message {
  /** 可选非内容锚点；旧消息缺省不猜配，沿现有消息sanitize保留。 */
  turnIdentity?: import("./turnRecovery").LocalTurnIdentity;
  rustMessageId?: string;
  /** 非Rust消息的终态横幅身份，不伪造message_id。 */
  turnEventKey?: string;
  lastEventSeq?: number;
  id: string;
  role: Role;
  /** 文本内容(assistant 流式填充) */
  content: string;
  /**
   * 模型的 reasoning / chain-of-thought 内容(DeepSeek `reasoning_content`、
   * OpenAI o-series reasoning 等)。仅 thinking=true 时捕获,存内存给 UI 用,
   * **不进 partialize** —— 刷新页面就丢;audit JSONL 是它真正落盘的地方。
   */
  reasoning?: string;
  /** 工具调用(assistant message 可携带) */
  toolCalls?: ToolCall[];
  /**
   * Per-category redaction counts applied to user input before sending.
   * Only set on user-role messages when scrubbing matched something.
   * 见 spec §2.4。
   */
  redactions?: ScrubRedaction[];
  /**
   * Optional message-level kind (2026-06-18). Defaults to undefined
   * (regular content). When set, the UI renders a banner with a
   * distinct style instead of plain markdown content:
   *   - "warning" — non-fatal but the user should notice
   *     (e.g. "已达工具调用上限", "LLM 流式响应超时",
   *     "本地存储已满…" persist 配额 banner). Distinct
   *     yellow/amber background, ⚠ icon.
   *   - "error"   — turn ended in error. Red background, ⛔ icon.
   *   - "info"    — informational only (currently unused; reserved
   *     for future soft-notice variants).
   *   - "host" — coding 模式自动注入的 host 指令(⚙ 灰底 banner),仍以 user role 进 LLM 上下文。
   * Old v15 / v14 payloads have no `kind` field and rehydrate as
   * undefined — UI shows them as plain content (no banner).
   */
  kind?: "warning" | "error" | "info" | "host";
  /**
   * v44(2026-09-14 上游拒绝自愈):banner 的可点动作。
   * - "new_session" —— 上游拒绝(502 rejected)终态 banner 上渲染
   *   「开新会话」按钮(替代让用户自己敲 /new),点击走
   *   `newChatSession()`。
   * - "retry"(2026-09-18,E51)—— 其余错误/超时终态 banner 上渲染
   *   「重试」按钮,点击用 retryText / store.lastSentText 暂存的原文
   *   重新 runAgent(MessageItem.RetryAction;两者皆空时按钮不渲染)。
   * 仅 warning / error banner 分支消费;随 messages 持久化(reload 后
   * new_session 按钮仍在 —— 开新会话永远安全;retry 按钮因暂存是
   * 运行时字段而在 reload 后自动消失)。
   */
  action?: "new_session" | "retry";
  /**
   * E51 retry 的原文快照(v2.3.3 review R1):banner 生成时把当时的
   * 暂存文本钉进消息条目。RetryAction 优先读本字段 —— 否则点旧
   * banner 的「重试」会重发【最近一次】发送的文本(发 A 报错 → 发 B
   * 报错 → 点 A 的 banner 重发的是 B),按钮与所属 banner 解耦。
   * 条目级可选字段(与 action 同先例),旧 persisted 消息天然缺省,
   * 无需 persist 迁移。v2.3.3 review R2(隐私口径):持久化前由
   * messagesPersist.sanitizeForPersist 剥离 —— 它是未 scrub 的用户
   * 原文,reload 后按钮本就不渲染(lastSentText 是运行时字段),
   * 落 localStorage 纯属泄漏;内存态当前会话内不受影响。
   */
  retryText?: string;
  /**
   * E51 retry 的图片快照(与 retryText 同口径,但**只认本条 banner**):
   * banner 生成时把该回合的图片钉进消息条目。重试绝不借用全局
   * lastSentImages —— 发 A 报错 → 发 B 报错 → 点 A 的「重试」会把 B 的
   * 图片带给 A 的正文。内存 only(base64 大图落 localStorage 会爆配额),
   * 持久化前由 messagesPersist 剥离;reload 后快照已丢,由
   * `retryHadImages` 判定并拒绝重试,绝不借用别回合的图片。
   */
  retryImages?: OutboundImage[];
  /** 原回合是否带图(无内容,随 messages 持久化):快照已丢时据此拒绝重试。 */
  retryHadImages?: boolean;
  /**
   * UI-only 展示文本(2026-09-07,简单有效原则):host 指令回合的 banner
   * 只显示这一句事实(「kimi-code 在 tab「2」等待你的确认」),完整 LLM
   * 指令(terminal_read 用法 / 「不要擅自代为批准」等纪律约束)留在
   * content 里给模型,不上屏。仅 kind === "host" 的 banner 渲染分支消费,
   * 无 displayContent 时回落 content。随 messages 持久化(reload 后
   * banner 仍是友好文案)。
   */
  displayContent?: string;
  /** 历史跨机 Kaya 回复只读来源标注（v2 已下线生产者，保留兼容旧持久化消息）。 */
  remoteOrigin?: {
    deviceId: string;
    deviceName: string;
  };
  /**
   * 2026-10-02 粘贴图片:用户消息携带的图片(内存 only,见 MessageImage
   * 注释 —— persist 剥离,与 retryText 同一口径;R6 语义 = 会话结束 /
   * 界面关闭后图片不保留)。reload 后不可恢复,UI 按 imageCount 渲染
   * 占位。item-level 可选,旧 persisted 消息天然缺省,无需 persist
   * 迁移(同 v35 folderId 先例)。
   */
  images?: MessageImage[];
  /**
   * 2026-10-02 粘贴图片:persist 保留的图片张数 —— rehydrate 后 images
   * 已被剥离,UI 用它渲染「N 张图片」占位。item-level 可选,旧消息
   * 天然缺省,persist 版本不 bump。
   */
  imageCount?: number;
  createdAt: number;
  /**
   * 任务提炼确认卡片。当 assistant message 携带此字段时，MessageItem 渲染
   * 卡片（列出待确认任务 + 确认/取消按钮），替代普通 markdown 内容。
   * 运行时字段，随 messages 一起持久化（sanitizeForPersist 保留它）。
   */
  taskDraft?: {
    tasks: TaskDraft[];
    status: "pending" | "confirmed" | "cancelled";
  };
  /** C 工作流(2026-08-16):terminal_write 授权请求卡片。随 messages 一起
   *  持久化;rehydrate 时 pending 一律翻 expired(见 messagesPersist.ts)。 */
  grantRequest?: GrantRequest;
  /** P2-F1(2026-08-17):agent_config edit 授权请求卡片。随 messages 一起
   *  持久化;rehydrate 时 pending 一律翻 expired(同 grantRequest)。 */
  configEditRequest?: ConfigEditRequest;
  /** 2026-10-21 通用 Agent 配置优化:建议卡 + 验证报告卡。随 messages
   *  一起持久化;rehydrate 时 pending 一律翻 expired(授权是内存态的一次性
   *  授权,重启后不可能再兑现)。 */
  configOptimizeProposal?: ConfigOptimizeProposal;
  /** v41(2026-09-02 schedule_manage):LLM 定时任务变更授权卡片。随
   *  messages 一起持久化;rehydrate 时 pending 一律翻 expired(同
   *  grantRequest / configEditRequest,见 messagesPersist.ts)。 */
  scheduleRequest?: ScheduleChangeRequest;
  /** B 工作流(2026-08-16):交互等待通知卡片。随 messages 一起
   *  持久化;rehydrate 时非 resolved 一律翻 resolved(见 messagesPersist.ts)。 */
  interactionNotice?: InteractionNotice;
  /** chat slash 命令(2026-08-18):`/agents` 运行中 agent 列表卡片。
   *  随消息持久化;按钮动作 fail-closed —— 绑定死 pane 时转发侧
   *  复验拒绝并清绑定,故 rehydrate 无需翻态(对照 grantRequest 的
   *  expired 翻态,这里没有「点了会误导」的 pending 语义)。 */
  agentsNotice?: AgentsNotice;
  /** chat slash 命令(2026-08-18):`/sessions` 历史会话列表卡片。
   *  随消息持久化;无 pending 语义,rehydrate 无需翻态(同 agentsNotice)。 */
  sessionsNotice?: SessionsNotice;
  /** 2026-10-22(配置优化内联进设置页):设置页「分析配置」发起的
   *  inline 回合的消息(user 指令 / LLM 分析文本 / 工具块 / 建议卡)
   *  全部打此标记 —— 照常进 messages 持久化与审计,但 Chat 渲染层
   *  过滤不上屏(流程在设置页「配置优化」卡内呈现)。旧消息缺省 =
   *  false,无需迁移。 */
  hiddenInChat?: boolean;
}

export interface LLMConfig {
  /**
   * "yunhou" = 内置模型(yunhou `/chat` 代理,登录即用,不消耗
   * 个人 key;2026-09-28 起支持 picker 选择目录内模型,store
   * 顶层 `builtinChatModel`,空串 = 跟随服务端默认);"openai-compatible" = 自备 key 的自定义端点。
   * v28 新增,默认 "yunhou"(新用户开箱即用);老用户按已配置痕迹
   * (apiKey / 非默认 baseUrl / 非默认 model)migrate 回 "openai-compatible"。
   */
  provider: "yunhou" | "openai-compatible";
  baseUrl: string;
  apiKey: string;
  /** 主模型(普通对话用) */
  model: string;
  /** 推理模型(thinking 模式开关打开时用) */
  reasoningModel: string;
  /** thinking 模式开关 —— on 时切到 reasoningModel,streamText 透传 providerOptions */
  thinking: boolean;
  /** 上下文最大消息数(防止 token 爆) */
  maxContextMessages: number;
  /**
   * v52(2026-09-22 快速决策层,Phase 1-d):快速决策层总开关,默认 true。
   * 开 = llm_chat 入口先做轻量路由判断,高置信「不需要工具」走瘦身回合;
   * 关 = 永远完整回合(旧版行为)。**全局开关,不是条目级字段** ——
   * setActiveModel / removeModelProfile 全量重建 llm 时必须保留(有测试
   * 锁死)。Wire 上是 ChatOptions 内层 `decision_enabled`(snake_case)。
   */
  decisionEnabled: boolean;
}

/**
 * v39(2026-08-29 模型一级公民,spec 2026-08-28-model-profiles-design):
 * 模型配置成为一级公民 —— 用户可持有多个 BYOK profile,顶栏切换器在
 * 内置/自备之间切换。`llm` 保留为「当前生效配置」快照,所有既有消费方
 * (runAgent / ChatAuthGate / audit / channel)零改动;唯一投影点是
 * setActiveModel。apiKey 不进 profile(只在 OS keychain,
 * `llm_api_key_<profileId>`,见 src/lib/secrets.ts)。
 */
export interface ModelProfile {
  /** "builtin" = 内置(yunhou /chat 代理);BYOK = genModelProfileId() */
  id: string;
  kind: "builtin" | "byok";
  /** 显示名;builtin 恒 ""(渲染走 i18n),byok 空串时 UI 回落 model */
  name: string;
  /** builtin 为占位值(同 defaultLLM.baseUrl,服务端解析,客户端忽略) */
  baseUrl: string;
  /** builtin 为占位值(同 defaultLLM.model),实际模型服务端定 */
  model: string;
  reasoningModel: string;
  thinking: boolean;
  maxContextMessages: number;
  /**
   * R2 评审修复(2026-08-29):legacy `llm_api_key` 单 key 回落的资格标记。
   * 仅 v39 迁移从旧单例 llm 配置派生的 byok profile 置 true;「+ 添加模型」
   * 新建的 profile 不带 —— 旧 key 不得被回落绑到无关 endpoint。用户在
   * Settings 显式改/清 key 后摘除(save 同时删除 legacy 单 key,显式删除
   * 不再被复活)。item-level 可选字段:旧条目天然缺省(= falsy),migrate
   * body 无需改动(参照 v35 folderId / v36 inProgress 模式)。
   */
  legacyKeyFallback?: boolean;
  /**
   * 条目级「图片输入(多模态)」三态声明(2026-10-03 设计修订,镜像
   * modelLibrary.VisionKind;两处字面量保持一致):"auto"(缺省)= 按
   * LiteLLM 蒸馏快照查表(imageCapability);"on"/"off" = 用户显式声明,
   * 压过查表。item-level 可选字段:旧条目天然缺省(= "auto"),migrate
   * 无需改动(参照 legacyKeyFallback / v46 archived 先例);modelProfiles
   * 自 v43 起不落盘(库 provider 运行时镜像),由 providerModelToProfile
   * 投影填充(2026-10-16 起 id 编码 `<provider_id>:<model_id>`)。
   */
  vision?: "auto" | "on" | "off";
}

export interface SearchProvider {
  provider: "tavily";
  apiKey: string;
  searchEnabled: boolean;
  extractEnabled: boolean;
}

export interface ShellConfig {
  /**
   * v22: REMOVED from application code. sessionId is now per-tab in
   * `terminal.tabs[i].sessionId`. Kept as `string | null` so existing
   * persisted state (v21 and earlier) rehydrates without TS errors.
   * The field is dropped from the persisted shape in v22 partialize.
   */
  sessionId: string | null;
  /** 启动默认 shell */
  shell: string;
  /** 工作目录根 —— LLM 和 xterm 输入都被锁在这里。Spec A safety guardrails。 */
  cwd: string;
}

/** probe_env 工具的内存缓存 —— 不进 zustand persist(环境会变,App 重启过期) */
export interface EnvCache {
  fetchedAt: number;
  text: string;
}

/**
 * v22: Multi-tab terminal (round-75)
 * Each tab is its own PTY session. sessionId is runtime-only; id persists.
 *
 * round-99 (D1 follow-up): added "pending" — a new tab starts in this
 * state (sessionId="" until the Terminal mount effect measures the
 * pane + calls createShellSession). `pending` is transient: the
 * mount effect flips to "alive" on success or "dead" on failure.
 *
 * v31: status 从 tab 下沉到 pane —— 一个 tab 内多个 pane 各有独立
 * PTY 与生命周期。
 */
export type TabStatus = "alive" | "dead" | "pending";

/**
 * v31: pane —— tab 内的单个终端窗格,持有自己的 PTY session。
 * 字段语义沿用 v22-30 的 TerminalTab(sessionId/hasForeground
 * runtime-only,cwd/status/createdAt 持久化)。
 */
export interface TerminalPane {
  /** Stable pane identity — persists across reloads. UUIDv4。 */
  id: string;
  /** Current PTY session id from Rust. NOT persisted — re-assigned at every boot. */
  sessionId: string;
  /** User-facing label. Defaults to "shell"; updated by OSC 0/2 hooks. */
  title: string;
  /**
   * This pane's actual cwd. Persisted across app restarts (round-89) so
   * a pane opened in ~/projects/myapp reopens in ~/projects/myapp after
   * the user quits and relaunches. Initialised from `shell.cwd` at
   * creation, then drifts as the user runs `cd`.
   */
  cwd: string;
  /** Whether this pane's PTY has a foreground process running. Runtime-only. */
  hasForeground: boolean;
  /**
   * v51(2026-09-21 项目标签下沉 pane 级):用户给这个 pane 打的「项目」名,
   *  AgentsSidebar 卡片展示/编辑,@ mention 过滤可命中。item-level 可选
   *  —— 旧条目天然缺省,migrate 无需迁移行(同 v40 customTitle 先例,
   *  但 v46-50 的 tab 级 project 会在 v51 重建时摊到各 pane,见 migrate)。
   *  挂在 pane 上而非 tab:同 tab 双窗格跑两个项目时标签必须能各自命名
   *  (v46 挂 tab 的缺陷 —— 同 tab 所有 pane 共享一份,改一个等于改全部);
   *  pane id 本身跨 reload 稳定(UUIDv4),可以作持久化键。
   */
  project?: string;
  /**
   * Pane lifecycle status. Runtime-only. Defaults to "alive". Flips to
   * "dead" when the PTY emits EOF OR when createShellSession fails
   * during boot restoration.
   */
  status: TabStatus;
  /** Timestamp of pane creation. Persisted. */
  createdAt: number;
  /** v65:最近观察到的本机 Agent 类型;空串/缺省 = 未知,不代表仍在运行。 */
  lastAgentId?: string;
}

/**
 * v31: TerminalTab 新 shape —— tab 只是 pane 的容器:布局二叉树
 * (layout)+ pane map(panes)+ 当前聚焦 pane(activePaneId)。
 * title/cwd/sessionId/hasForeground/status 全部下沉到 TerminalPane。
 */
export interface TerminalTab {
  /** Stable tab identity — persists across reloads. UUIDv4. */
  id: string;
  /** iTerm2 风格分屏布局二叉树;单 pane tab 是 { kind:"leaf", paneId }。 */
  layout: PaneLayoutNode;
  /** paneId → pane。layout 的每个 leaf 都必须在这里有条目。 */
  panes: Record<string, TerminalPane>;
  /** 当前聚焦的 paneId(键盘输入路由目标)。 */
  activePaneId: string;
  /** Timestamp of tab creation. Persisted. */
  createdAt: number;
  /** v40(2026-09-02 tab 重命名):用户自定义名;undefined = 用 active
   *  pane 标题。item-level 可选 —— 旧条目天然缺省,migrate 无需迁移行
   *  (同 v35 folderId 先例);version 仍随本版 bump(与 schedules 共用
   *  v40 一次 bump)。 */
  customTitle?: string;
  /**
   * Agent Hub (M1): 新 tab PTY 创建后要自动执行一次的命令
   *（agent 安装/启动）。Runtime-only —— PersistedTerminalTab 的 Pick
   * 字段集不含它，天然不持久化。Terminal.tsx D1 路径消费后清除。
   */
  initialCommand?: string;
  initialAgentLaunch?: import("./agentLaunch").InitialAgentLaunch;
}

export interface TerminalState {
  tabs: TerminalTab[];
  activeTabId: string;
}

/** v40(2026-09-02 定时任务):定时触发的 host 回合定义。调度器在
 *  src/lib/schedules.ts,管理 UI 在 SettingsSchedules。 */
export interface ScheduledTask {
  id: string;
  /** 触发时发给 agent 的文本(runAgent userText,过 input guard) */
  prompt: string;
  kind: "interval" | "daily";
  /** kind=interval:间隔分钟,>=1 */
  intervalMinutes?: number;
  /** kind=daily:"HH:mm" 本地时区 */
  dailyTime?: string;
  enabled: boolean;
  /** 上次触发时间(epoch ms);due 判定 + 防重。undefined = 从未触发 */
  lastRunAt?: number;
  /** v41(2026-09-02 次数上限):最多触发次数,>=1;undefined = 不限。
   *  recordScheduleRun 达到上限自动置 enabled=false(记录保留不删除);
   *  手动重新启用 = 「再来 N 次」(setScheduleEnabled 重置 runCount)。 */
  maxRuns?: number;
  /** v41:已触发次数;undefined = 0。调度器内部计数,addSchedule 不
   *  接受外部传入(防伪造)。 */
  runCount?: number;
  createdAt: number;
}

/** v31 选择器纯函数 —— 按 pane 寻址,内部遍历 tabs。 */

/** tab 的当前聚焦 pane(activePaneId 失效时回落 undefined)。 */
export function getActivePane(tab: TerminalTab): TerminalPane | undefined {
  return tab.panes[tab.activePaneId];
}

/** v40:tab 展示名 = 自定义名(trim 后非空)> active pane 标题 > "shell"。
 *  TabStrip 展示与重名预检共用同一实现,防两处漂移。 */
export function tabEffectiveTitle(tab: TerminalTab): string {
  return tab.customTitle?.trim() || getActivePane(tab)?.title || "shell";
}

/** v40:customTitle 写入归一化(R2-G2/G3,2026-09-02)—— trim → 按
 *  Unicode code point 截断 64(`String.slice(0, 64)` 按 UTF-16 单元切,
 *  第 64 单元是高位代理时会持久化孤代理)→ 空则 undefined(= 删字段,
 *  回落 pane 标题)。renameTab 与 migrate 的 v31+ tab 重建分支共用,
 *  防三条写入路径上限漂移。
 *  R3-H9(2026-09-02):只保证 code point 安全(不切孤代理),不保证
 *  grapheme 簇(ZWJ 序列,如家庭 emoji)完整 —— 簇界截断要引入
 *  grapheme-splitter 级依赖,64 上限的展示场景下收益不抵成本。 */
function normalizeCustomTitle(raw: string): string | undefined {
  const trimmed = [...raw.trim()].slice(0, 64).join("");
  return trimmed || undefined;
}

/** v46:project 写入归一化 —— 语义与 normalizeCustomTitle 完全一致
 *  (trim → 按 code point 截 64 不切孤代理 → 空则 undefined),
 *  setPaneProject 与 migrate 的 v31+ tab 重建分支共用。独立成函数而
 *  不复用 customTitle 那个,是让两条业务链路的注释/检索各自闭环。 */
function normalizeProject(raw: string): string | undefined {
  const trimmed = [...raw.trim()].slice(0, 64).join("");
  return trimmed || undefined;
}

import { normalizeDirPath } from "./dirPath";
const WORKSPACE_PROJECT_KNOWN_DIRS_CAP = 16;
const AUTO_PROJECT_COLLAPSED_CAP = 128;

const normalizeWorkspaceProjectDirKey = normalizeDirPath;

function computeStableKnownDirs(
  prev: readonly string[],
  activeDirs: readonly string[],
): string[] | null {
  const activeByKey = new Map<string, string>();
  for (const raw of activeDirs) {
    const trimmed = raw.trim();
    const key = normalizeWorkspaceProjectDirKey(trimmed);
    if (key && !activeByKey.has(key)) {
      activeByKey.set(key, trimmed);
    }
  }
  if (activeByKey.size === 0) return null;

  const prevEntries = prev
    .map((d) => ({ raw: d, key: normalizeWorkspaceProjectDirKey(d) }))
    .filter((e) => e.key.length > 0);
  const prevKeySet = new Set(prevEntries.map((e) => e.key));

  const retainedActiveKeys = new Set<string>();
  for (const e of prevEntries) {
    if (activeByKey.has(e.key)) retainedActiveKeys.add(e.key);
  }
  // 16 条容量已全部被当前活跃目录占满时达到稳定不动点，不再继续驱逐/重排。
  if (retainedActiveKeys.size >= WORKSPACE_PROJECT_KNOWN_DIRS_CAP) {
    return null;
  }

  const missingActive: string[] = [];
  for (const [key, raw] of activeByKey) {
    if (!prevKeySet.has(key)) {
      missingActive.push(raw);
    }
  }
  const slotsForMissing = WORKSPACE_PROJECT_KNOWN_DIRS_CAP - retainedActiveKeys.size;
  const toAdd = missingActive.slice(0, slotsForMissing);
  if (toAdd.length === 0) return null;

  let inactiveQuota = Math.max(
    0,
    WORKSPACE_PROJECT_KNOWN_DIRS_CAP - retainedActiveKeys.size - toAdd.length,
  );
  const keptPrev: string[] = [];
  for (const e of prevEntries) {
    if (retainedActiveKeys.has(e.key)) {
      keptPrev.push(e.raw);
    } else if (inactiveQuota > 0) {
      keptPrev.push(e.raw);
      inactiveQuota--;
    }
  }
  return [...keptPrev, ...toAdd].slice(0, WORKSPACE_PROJECT_KNOWN_DIRS_CAP);
}

function sanitizeKnownDirs(raw: unknown): string[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const seen = new Set<string>();
  const out: string[] = [];
  for (const item of raw) {
    if (typeof item !== "string") continue;
    const trimmed = item.trim();
    const key = normalizeWorkspaceProjectDirKey(trimmed);
    if (!key || seen.has(key)) continue;
    seen.add(key);
    out.push(trimmed);
    if (out.length >= WORKSPACE_PROJECT_KNOWN_DIRS_CAP) break;
  }
  return out.length > 0 ? out : undefined;
}

function sanitizeWorkspaceProjects(raw: unknown): WorkspaceProject[] {
  if (!Array.isArray(raw)) return [];
  const out: WorkspaceProject[] = [];
  const seenIds = new Set<string>();
  const seenGitKeys = new Set<string>();
  const seenDirKeys = new Set<string>();
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const rec = item as Record<string, unknown>;
    const id = typeof rec.id === "string" ? rec.id.trim() : "";
    const name = typeof rec.name === "string" ? normalizeProject(rec.name) : undefined;
    const kind = rec.kind === "git" || rec.kind === "directory" ? rec.kind : null;
    if (!id || !name || !kind || seenIds.has(id)) continue;
    const collapsed = typeof rec.collapsed === "boolean" ? rec.collapsed : false;
    const createdAt =
      typeof rec.createdAt === "number" && Number.isFinite(rec.createdAt) ? rec.createdAt : 0;
    if (kind === "git") {
      const repoKey = typeof rec.repoKey === "string" ? rec.repoKey.trim() : "";
      if (!repoKey || seenGitKeys.has(repoKey)) continue;
      seenGitKeys.add(repoKey);
      const repoUrl =
        typeof rec.repoUrl === "string" && rec.repoUrl.trim()
          ? rec.repoUrl.trim()
          : `https://${repoKey}`;
      const knownDirs = sanitizeKnownDirs(rec.knownDirs);
      seenIds.add(id);
      out.push({
        id,
        name,
        kind,
        repoKey,
        repoUrl,
        ...(knownDirs ? { knownDirs } : {}),
        collapsed,
        createdAt,
      });
    } else {
      const directoryPath =
        typeof rec.directoryPath === "string" ? rec.directoryPath.trim() : "";
      const dirKey = normalizeWorkspaceProjectDirKey(directoryPath);
      if (!dirKey || seenDirKeys.has(dirKey)) continue;
      seenDirKeys.add(dirKey);
      seenIds.add(id);
      out.push({
        id,
        name,
        kind,
        directoryPath,
        collapsed,
        createdAt,
      });
    }
  }
  return out;
}

function sanitizeAutoProjectCollapsed(raw: unknown): Record<string, boolean> {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
  const entries = Object.entries(raw as Record<string, unknown>).filter(
    ([k, v]) => k.trim().length > 0 && typeof v === "boolean",
  ) as Array<[string, boolean]>;
  const bounded =
    entries.length > AUTO_PROJECT_COLLAPSED_CAP
      ? entries.slice(entries.length - AUTO_PROJECT_COLLAPSED_CAP)
      : entries;
  return Object.fromEntries(bounded);
}

const LAST_AGENT_ID_PATTERN = /^[a-z0-9][a-z0-9-]{0,63}$/;

function normalizeLastAgentId(value: unknown): string {
  return typeof value === "string" && LAST_AGENT_ID_PATTERN.test(value) ? value : "";
}

function normalizeUpdateChannel(value: unknown): UpdateChannel {
  return typeof value === "string" &&
    (UPDATE_CHANNELS as readonly string[]).includes(value)
    ? (value as UpdateChannel)
    : "stable";
}

/** 按 PTY sessionId 找 pane(事件路由:Rust 事件只带 sessionId)。 */
export function findPaneBySessionId(
  tabs: TerminalTab[],
  sessionId: string,
): { tab: TerminalTab; pane: TerminalPane } | undefined {
  for (const tab of tabs) {
    for (const pane of Object.values(tab.panes)) {
      if (pane.sessionId === sessionId) return { tab, pane };
    }
  }
  return undefined;
}

/** 按 paneId 找 pane。 */
export function findPaneById(
  tabs: TerminalTab[],
  paneId: string,
): { tab: TerminalTab; pane: TerminalPane } | undefined {
  for (const tab of tabs) {
    const pane = tab.panes[paneId];
    if (pane) return { tab, pane };
  }
  return undefined;
}

/** paneId → 展示标题(OSC 0 标题),未命中回落原 id。2026-08-20 tab/pane
 *  失配修复后成为 pane 级寻址的单一实现:chatCommands.paneLabel(对外
 *  重导出)与 controlGrants/interactionNotices 的卡片 {{tab}} 标签共用,
 *  消除三份重复实现(此前后者按 tab.id 查,split pane 下落空成裸 id)。 */
export function paneLabel(paneId: string): string {
  for (const tab of useStore.getState().terminal.tabs) {
    const title = tab.panes[paneId]?.title;
    if (title && title.trim()) return title.trim();
  }
  return paneId;
}

/** 全部 paneId(先 tab 序、后 tab 内 map 序)。 */
export function allPaneIds(tabs: TerminalTab[]): string[] {
  return tabs.flatMap((t) => Object.keys(t.panes));
}

/** `channel_status` 出参形状 —— 与 channelClient.ts `ChannelStatus`
 *  逐字段一致;channelClient import store,反向 import 会成环,故在
 *  此重复定义(store.ts 无 import 依赖、是 Leaf 模块)。 */
export interface ChannelRuntimeStatus {
  running: boolean;
  kind: string | null;
  last_error: string | null;
  mirror_target: boolean;
  /** 2026-09-06(任务 8):飞书 WS 接收侧活性快照(unix 秒;null = 尚无 /
   *  wecom 无此观测)与非准入丢弃计数 —— 与 Rust ChannelStatusPayload
   *  逐字段一致(Rust 恒序列化,前端侧必填)。 */
  last_frame_at: number | null;
  last_inbound_at: number | null;
  dropped_not_allowlisted: number;
}

interface AppState {
  messages: Message[];
  shell: ShellConfig;
  llm: LLMConfig;
  // v43 (2026-09-10 统一模型库): 模型 profile 列表是 **运行时镜像** ——
  // 单一事实源是 Rust 侧 ~/.kaya/model-library.json(src/lib/modelLibrary.ts),
  // boot 时 loadModelLibraryIntoStore() 填充,**不再进 partialize**;llm 仍是
  // active profile 的投影快照(唯一双写点 setActiveModel)。activeModelId
  // 继续持久化(重启后由 llm 快照 + keychain 恢复)。
  modelProfiles: ModelProfile[];
  activeModelId: string;
  removedChatModelId: string | null;
  /**
   * v43 (2026-09-10 统一模型库): 「旧 chat profile 已上推到统一库」的
   * 一次性迁移旗标。false = 下次 boot 重试(migrateChatProfilesToLibrary)。
   * 旧 payload 缺字段 → migrate 补 false。
   */
  modelLibrarySynced: boolean;
  /**
   * v43 (2026-09-10 统一模型库,R11 评审修复):**上推重试的专用来源**。
   *
   * 为什么不能拿 modelProfiles 当重试来源:镜像会被 boot 的
   * loadModelLibraryIntoStore() 整批换成库派生结果,一旦上推失败,下一次
   * persist 就把库派生(此时是空的)那份写回 localStorage —— 原始 v42
   * payload 里的 baseUrl / model / reasoningModel 等被永久抹掉,之后再也
   * 没有用户数据可重试。所以迁移时把旧 payload 的 byok 子集单独抄进本
   * 字段,只在 `modelLibrarySynced === false` 时落盘,上推成功即清空。
   * 未上推成功的条目同时并回运行时镜像(见 loadModelLibraryIntoStore),
   * 用户在这段时间里仍能在 Chat 里看到并切到自己的模型。
   */
  legacyChatProfiles: ModelProfile[];
  /**
   * v43 (2026-09-10 统一模型库): 内置条目(builtin)不进统一库,它在
   * Settings 里唯一可编辑的两项随 store 持久化 —— 否则重启后用户的
   * thinking / 上下文窗口设置会随 modelProfiles 一起消失。进 partialize。
   */
  builtinModelSettings: { thinking: boolean; maxContextMessages: number };
  /**
   * v43 (2026-09-10 统一模型库): 库 provider 的**原始切片**运行时快照
   * (不落盘;2026-10-16 供应商分层 Task 11 起从 ModelEntry[] 换
   * ModelProvider[] —— 纯运行时镜像,不进 partialize,persist 版本不动)。
   *
   * 为什么需要它:modelProfiles 只是 chat 视角的投影(每 provider × 模型
   * 一条,id 编码 `<provider_id>:<model_id>`),丢了 anthropic / openai
   * 端点与模型级字段。两处编辑器各管一个切片(Settings 管 chat,Agents
   * 面板管双协议端点),保存时 upsert 是全量覆盖 —— 没有原始切片就会被
   * 另一个编辑器写回 null 而丢数据。
   */
  modelLibraryProviders: ModelProvider[];
  /** 全局 loading:LLM 流式中 */
  llmStreaming: boolean;
  codexTurnPhase: { conversationId: string; phase: "compacting" | "retrying" } | null;
  /** 最近一次 Codex 运行时能力探测快照（仅运行时态，不落盘）。 */
  codexRuntimeStatus: CodexRuntimeStatus | null;
  setCodexRuntimeStatus: (status: CodexRuntimeStatus | null) => void;
  /** 原生 Codex 权限/协作/推理/外部生态偏好（仅运行时态，不落盘，受后端能力标志门控）。 */
  codexPermissionMode: CodexPermissionModeWire;
  setCodexPermissionMode: (mode: CodexPermissionModeWire) => void;
  codexCollaborationMode: CodexCollaborationModeWire;
  setCodexCollaborationMode: (mode: CodexCollaborationModeWire) => void;
  codexReasoningEffort: CodexReasoningEffortWire;
  setCodexReasoningEffort: (effort: CodexReasoningEffortWire) => void;
  codexAllowExternalEcosystem: boolean;
  setCodexAllowExternalEcosystem: (allow: boolean) => void;
  /**
   * 当前 Codex 线程正在压缩时，Composer 暂停发送，避免同时在该线程开启新回合。
   * 此标记和 llmStreaming 一样只在运行中有效。
   */
  compactInProgress: boolean;
  setCompactInProgress: (v: boolean) => void;
  /**
   * E51(2026-09-18):最近一次**用户手动**发送的原文(runAgent 入口暂存,
   * 未 scrub —— 重试时重新过 runAgent 的 guard 管线)。出错 banner 上
   * 「重试」按钮的数据源(Message.action === "retry",MessageItem 渲染)。
   * 运行时字段,**不进 partialize**(与 channelStatus 同先例,reload 后
   * 按钮自动消失)。生命周期:host 自动回合入 runAgent 时清 null(自动
   * 指令不是用户文本,重试语义不通);桌面回合成功收尾(chat_finished
   * 非 error)时由 llmEventListener 清掉。
   */
  lastSentText: string | null;
  setLastSentText: (t: string | null) => void;
  /** coding 模式全局开关(coding 模式 Task 3)—— 进 partialize(v33) */
  codingMode: boolean;
  /**
   * v53(2026-09-25 总指挥角色,spec §4):指令确认模式(kaya 全局开关,
   * 非 per-agent)—— "ask"(默认)/ "auto"。进 partialize。
   * 放顶层而非 llm 子对象:llm 有多处全量重建点(setActiveModel /
   * removeModelProfile),顶层字段不受波及。
   */
  commanderConfirmMode: CommanderConfirmMode;
  /** v53:commanderConfirmMode 专用 setter(Settings 开关直连,立即生效)。 */
  setCommanderConfirmMode: (mode: CommanderConfirmMode) => void;
  /**
   * v54(2026-09-28 内置模型选择器,需求文档 §3.1):用户显式选择的内置
   * 模型 id(持久化存 id,不是 display_name);**空串 = 「跟随默认」**
   * (第一等选项,请求体不带 model 字段)。进 partialize。
   * 放顶层而非 llm 子对象:llm 有多处全量重建点(setActiveModel /
   * removeModelProfile),顶层字段不受波及(同 v53 commanderConfirmMode
   * 的理由)。
   */
  builtinChatModel: string;
  /** v54:builtinChatModel 专用 setter(picker 选择直连,立即生效)。 */
  setBuiltinChatModel: (id: string) => void;
  /** 供应商切换期间的交接数据，只在内存保留。 */
  pendingHandoffSummary: string | null;
  pendingHandoffId: string | null;
  setPendingHandoffSummary: (summary: string | null) => void;
  /**
   * IM channel(2026-08-21 Task 8,spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)
   * —— 渠道配置五件套,全部进 partialize(v37)。
   * ⚠️ App Secret / 企微 Secret **不进 store**:直接经 secret_set 写 OS
   * keychain(src/lib/secrets.ts 的 SECRET_KEY_CHANNEL_* 常量,Rust 白名单
   * src-tauri/src/secret_tauri.rs 一一对应),与 llm.apiKey 同保护等级。
   */
  channelEnabled: boolean;
  channelKind: "feishu" | "wecom" | "slack";
  /** 飞书 App ID(kind === "feishu" 时用) */
  channelAppId: string;
  /** 企微 BotID(kind === "wecom" 时用;Rust wire 字段同名 app_id 复用)。
   *  slack(2026-09-20)无身份 ID 概念:凭据全走 keychain,app_id 传空串。 */
  channelBotId: string;
  /** 准入 allowlist(飞书 open_id「ou_」前缀 / 企微 userid / Slack member ID
   *  「U」前缀),空数组无法启动 */
  channelAllowlist: string[];
  /** 桌面 → 飞书镜像开关(2026-08-22, v38)。默认关:镜像是全项目唯一
   *  「对话内容出本机」路径,必须显式 opt-in。 */
  channelMirrorEnabled: boolean;
  setChannelMirrorEnabled: (v: boolean) => void;
  // v42 (2026-09-04 使用情况统计): 心跳上报开关,默认开(隐私路线 A,
  // Settings → 账户 可关;未登录用户本就不上报)。
  analyticsEnabled: boolean;
  setAnalyticsEnabled: (v: boolean) => void;
  setChannelEnabled: (v: boolean) => void;
  setChannelKind: (k: "feishu" | "wecom" | "slack") => void;
  setChannelAppId: (v: string) => void;
  setChannelBotId: (v: string) => void;
  setChannelAllowlist: (v: string[]) => void;
  /** IM 渠道运行时状态(channelStatus.ts 全局轮询写入,顶栏 icon 与
   *  Settings 共用)。运行时字段,**不进 partialize**(渠道状态重启后
   *  必须新鲜拉取;同 appInfo 先例)。 */
  channelStatus: ChannelRuntimeStatus | null;
  setChannelStatus: (s: ChannelRuntimeStatus | null) => void;
  /** chat slash 命令(2026-08-18):`/agents` 绑定的目标 agent。会话级
   *  内存态 —— pane id 随 app 重启失效,不持久化(不进 partialize);
   *  startNewChatSession 清空。 */
  agentTarget: AgentTargetBinding | null;
  setAgentTarget: (t: AgentTargetBinding | null) => void;
  /** agent 目标切换(2026-08-18):跨 tab 换绑时生成的一次性上下文便签,
   *  下一条出站 LLM 消息 prepend 后清空(llm.ts runAgent)。会话级内存态,
   *  不持久化(不进 partialize);startNewChatSession 清空。 */
  pendingAgentTargetNote: string | null;
  setPendingAgentTargetNote: (note: string | null) => void;
  /** Shell PTY 是否还活着 —— App.tsx 监听 EOF 翻 false,Terminal 顶栏据此显示重连按钮。
   *  语义边界(2026-10-23 #129 item 98):这是**全局活动 pane** 的标志,不是
   *  任意目标 pane 的存活信号(active pane EOF / fit-bail 都会卡 false,而别的
   *  pane 可能活着)。凡是「针对某个 pane 的动作是否可行」必须查
   *  `terminal.tabs[].panes[paneId].status`(参照 controlGrants 的
   *  isTargetPaneAlive),不要拿本字段当 per-pane 判据。 */
  shellAlive: boolean;

  // audit session
  /** 当前 chat session id —— audit trail 按 session 归档 */
  chatSessionId: string;
  /** 当前 session 开始时间(ms) */
  chatSessionStartedAt: number;
  /** 开新 session:生成随机 id、清空 messages、触发 session-start audit event */
  startNewChatSession: () => void;

  /** 当前活跃的 LLM conversation id —— 由 llm.ts 在 runAgent 时写入,llmEventListener 读取用于事件路由 */
  currentConversationId: string;
  pendingChatThread: PendingChatThread | null;
  chatWorkspace: ChatWorkspace | null;
  setChatWorkspace: (project: ChatWorkspace | null) => void;
  setCurrentConversationId: (id: string) => void;

  // mutators
  pushMessage: (m: Omit<Message, "id" | "createdAt">) => string;
  appendToMessage: (id: string, delta: string) => void;
  /** 流式追加 reasoning chunk 到 message.reasoning。与 appendToMessage 平级。 */
  appendReasoning: (id: string, delta: string) => void;
  updateMessage: (id: string, patch: Partial<Message>) => void;
  /** 成功收尾撤销全部历史「重试」动作并释放其图片快照(C2):
   *  旧 banner 的快照不再受全局 lastSentText 生命周期约束,须显式撤销,
   *  否则可重复提交已成功的指令与原图片。 */
  clearRetryActions: () => void;
  /** 按 id 批量移除消息(review round-4 I-1):host 回合被 Rust host_turn
   *  互斥跳过时撤回乐观上屏的 banner(+截断提示)。不存在的 id 自然
   *  no-op(新会话清空 / capMessages 淘汰后调用安全)。 */
  removeMessages: (ids: string[]) => void;
  setToolCall: (messageId: string, toolCall: ToolCall) => void;
  /** patch a tool call. */
  updateToolCall: (
    messageId: string,
    toolCallId: string,
    patch: Partial<ToolCall>,
  ) => void;
  /** 向进行中的工具调用追加流式输出增量（上限 50_000 字符，已停/已完成则忽略）。 */
  appendToolCallOutput: (
    messageId: string,
    toolCallId: string,
    delta: string,
  ) => void;
  /**
   * 把所有状态为 pending / running 的 tool call 翻成 error + "已停止" 标记。
   * 用户在 tool_call_completed 事件到达前点 ⏹ 时调用 —— Rust 端 run_shell 工具
   * 的 stage 3 (run_subprocess) 是独立子进程,不在 abort 信号的覆盖范围内,
   * 所以走 stream abort 路径不会自动补发 tool_call_completed,UI 上的 tool
   * card 不主动翻就一直停在 "执行中" 绿点。
   *
   * `messageIds` 可选限定作用范围(2026-10-25,PR #131 Task 3):聊天回合
   * 正常收尾只该收**本回合**的卡片 —— ⏹ 的全量语义(不传参)保持不变,
   * 避免另一个并行回合(IM / 队列派发)的 running 卡片被误翻成「已停止」。
   */
  markPendingToolCallsStopped: (messageIds?: string[]) => void;
  setLLMStreaming: (v: boolean) => void;
  setCodingMode: (v: boolean) => void;
  setLLMConfig: (patch: Partial<LLMConfig>) => void;
  /** v52(2026-09-22 快速决策层):decisionEnabled 专用 setter(Settings
   *  开关直连,立即生效,不走模型条目草稿/保存流)。 */
  setDecisionEnabled: (v: boolean) => void;
  // v39 模型一级公民:切换/增改/删除 profile(见 setActiveModel 实现注释)
  setActiveModel: (
    id: string,
    apiKey: string,
    boundary?: ChatBoundary,
    builtinModelId?: string,
  ) => void;
  upsertModelProfile: (profile: ModelProfile) => void;
  /** v43:从运行时镜像摘掉一个条目(删除库 / keychain 仍是调用方的事,见
   *  Settings 的模型列表 —— 2026-09-10 起模型只在那一处管理)。被删条目若是 active,顺带回退到
   *  单条目(内置)并把 `llm` 投影重置成内置 —— 否则会留下对着已删条目的悬空
   *  配置。内置条目 no-op。 */
  removeModelProfile: (id: string) => void;
  /** v43:原始切片快照 + chat 投影一次写入(同一个 IPC 结果的两个视角)。 */
  setModelLibrary: (providers: ModelProvider[], profiles: ModelProfile[]) => void;
  setModelLibrarySynced: (v: boolean) => void;
  /** v43 R11:上推重试来源整批替换(成功后清空,见 legacyChatProfiles)。 */
  setLegacyChatProfiles: (profiles: ModelProfile[]) => void;
  setShellConfig: (patch: Partial<ShellConfig>) => void;
  /**
   * Round-111 review C5 (revised round-112): per-pane cwd setter used
   * by the OSC 7 cwd-capture path. Patches the SPECIFIC pane's cwd
   * without clobbering other panes (so a background pane's cd cannot
   * corrupt the active pane). When the target pane IS the active tab's
   * active pane, also mirrors to the legacy `shell.cwd` field for
   * App.tsx-side consumers that read shell.cwd as the active shell's
   * cwd (safety.ts path-escape detection, SettingsAudit.tsx audit
   * replayer). The round-91 App.tsx CWD watcher that used to fire
   * handleReconnect on shell.cwd change is removed (round-112 fix) —
   * the mirror is now safe: shell.cwd updates without any side
   * effect beyond refreshing its subscribers.
   *
   * v31: 从 setTabCwdById 改名为 setPaneCwdById,按 paneId 寻址;
   * 镜像条件从「active tab」收紧到「active tab 的 active pane」。
   */
  setPaneCwdById: (paneId: string, cwd: string) => void;
  setShellAlive: (v: boolean) => void;
  resetMessages: () => void;

  scrubLevel: ScrubLevel;
  setScrubLevel: (l: ScrubLevel) => void;

  /** probe_env 内存缓存 —— 不持久化 */
  envCache: EnvCache | null;
  setEnvCache: (c: EnvCache) => void;
  clearEnvCache: () => void;

  /**
   * Debug capture 开关 —— 开启后,runAgent 每个 turn 的完整请求/响应数据
   * 写到 ~/.kaya/debug/<sessionId>/turn-N.json。
   * Settings → Debug tab 持久化控制(进 partialize)。
   * 生产 build 中 SettingsDebug 整个 tab 不渲染,但开关本身在 store 里
   * —— 这是故意的,如果用户在 reload 间隙改了 build 配置,本地已存在的
   * debug 文件还能被新 build 看到(purge 仍可用)。
   */
  debugCapture: boolean;
  setDebugCapture: (v: boolean) => void;
  /**
   * Round-89: persist terminal scrollback across app restarts.
   * Default true — most users expect their scrollback to survive
   * app quit. Users on privacy-sensitive workflows (shared Mac,
   * confidential shell output) can disable this. Per-tab log files
   * live in ~/.kaya/terminal/<tabId>.log with file mode 0600 (set
   * by the Rust create on first write).
   */
  scrollbackPersistence: boolean;
  setScrollbackPersistence: (v: boolean) => void;
  /**
   * Round-23: latest ConversationStore write error message
   * (`null` if the last write succeeded). Updated by the boot
   * effect and after each chat turn. The Composer renders a
   * non-null value as a banner warning the user that their
   * conversation history is no longer being persisted (e.g.
   * disk full, read-only mount).
   */
  persistError: string | null;
  setPersistError: (msg: string | null) => void;
  /**
   * Round-38: tracks the most recently dismissed persist-error
   * string. The boot effect in `App.tsx` skips re-setting
   * `persistError` if the live error matches `lastDismissedError`
   * — otherwise the user would see the banner resurrected on
   * every cold start (Tauri reload re-fetches the still-set
   * Rust `last_persist_error` field; round-23 added that
   * field, round-38 closes the cold-start re-show loop).
   * Cleared when the Rust side reports a successful write
   * (`persistError === null`) so a new error can re-show.
   */
  lastDismissedError: string | null;
  setLastDismissedError: (msg: string | null) => void;

  /**
   * 应用构建元信息 —— AboutDialog(系统菜单  → 关于 kaya)显示 + Chat 空状态副落点。
   * App.tsx 启动时调 `getAppInfo()` 拉一次,存这里。AboutDialog 和 empty state
   * 都从 store 读,不重复 IPC。
   *
   * 运行时字段,**不进 partialize**(版本号不会因为 reload 而改变,
   * 启动 fetch 是更准的来源)。不 bump `version` —— CLAUDE.md 警告
   * 的"新增顶层字段不 bump 会 rehydrate 错乱"指的是持久化字段,
   * 运行时内存字段不需要。spec: 2026-06-28-app-version-display-design
   */
  appInfo: AppInfo | null;
  setAppInfo: (info: AppInfo) => void;

  /**
   * 版本更新检查结果 —— UpdateDialog 手动检查 + App 启动自动检查写入。
   * 运行时字段,**不进 partialize**(重启后以启动时的新鲜检查为准;
   * 持久化陈旧结果会让"已是最新"在发布后仍然显示)。不 bump version ——
   * 同 appInfo 的注释,运行时内存字段不需要。
   * spec: 2026-08-09-update-check-and-help-design
   */
  updateInfo: UpdateCheckResult | null;
  setUpdateInfo: (r: UpdateCheckResult) => void;

  /**
   * 上次(自动或手动)更新检查时间(epoch ms)。进 partialize —— 24h
   * 节流要跨重启生效。null = 从未检查(下次启动立即检查一次)。
   */
  lastUpdateCheckAt: number | null;
  setLastUpdateCheckAt: (ts: number) => void;

  /**
   * 更新通道偏好(2026-11-26 预发布更新通道,v67):stable | beta | alpha。
   * 默认 stable;RC 通过 beta 通道交付。进 partialize,跨重启保留。
   */
  updateChannel: UpdateChannel;
  setUpdateChannel: (channel: UpdateChannel) => void;

  // search providers (Tavily integration, round-58)
  searchProviders: SearchProvider[];
  setSearchProviders: (providers: SearchProvider[]) => void;

  // 任务清单(前端权威,持久化;2026-09-21 重设计从「全局 Todo」拆回)
  tasks: Task[];
  addTasks: (titles: string[], folderId?: string | null) => void;
  updateTask: (id: string, patch: { title?: string; completed?: boolean; inProgress?: boolean }) => void;
  deleteTask: (id: string) => void;
  deleteAllTasks: () => void;
  toggleTask: (id: string) => void;
  /** v36: 切换「进行中」标记;置 true 时同时清掉 completed(互斥)。 */
  toggleTaskInProgress: (id: string) => void;
  /** v46: 切换归档标记;不动 completed/inProgress,保留 folderId
   *  (恢复后回原分组)。 */
  toggleTaskArchived: (id: string) => void;
  // 任务文件夹(v35,持久化,折叠状态跨会话保留)
  taskFolders: TaskFolder[];
  addFolder: (name: string) => void;
  renameFolder: (id: string, name: string) => void;
  /** 删除文件夹不级联:组内任务 folderId 置 null 移回未分组。 */
  deleteFolder: (id: string) => void;
  toggleFolderCollapsed: (id: string) => void;
  moveTaskToFolder: (taskId: string, folderId: string | null) => void;
  // 跨 Agent ToDoList(2026-09-21 重设计,前端权威,持久化;spec §3)
  todoList: AgentTodo[];
  /** 空 title/brief 拒绝 —— 返回 null + console.warn(沿用 v2.3.4
   *  review K「忽略 + warn」政策);成功返回新条目 id。 */
  addAgentTodo: (input: EnqueueAgentTodoInput) => Promise<string | null>;
  /** 状态机迁移(AGENT_TODO_TRANSITIONS 之外拒绝,返回 false 不变更);
   *  →failed 记 failReason/failCause,翻离 failed 清掉;→running 打
   *  dispatchedAt。 */
  transitionAgentTodo: (id: string, to: AgentTodoState, failReason?: string, failCause?: AgentTodoFailCause, expectedWriterEpoch?: number, remoteUpdate?: AgentTodoRemoteUpdate) => Promise<boolean>;
  removeAgentTodo: (id: string) => Promise<void>;
  /** →done(2026-10-10):验收通过 / 观察核销 / 用户标记完成共用入口;
   *  落 completedAt/verdictSummary/evidence,清失败痕迹,超 DONE_MAX_ITEMS
   *  FIFO 淘汰最旧 done。条目不存在或迁移非法返回 false。 */
  completeAgentTodo: (id: string, result?: { verdictSummary?: string; evidence?: string }, remoteUpdate?: AgentTodoRemoteUpdate, expectedWriterEpoch?: number) => Promise<boolean>;
  /** 「清空已完成」:只删 done 条目,其余状态不动。 */
  clearDoneAgentTodos: () => Promise<void>;
  /** 重试:failed → pending,attempts 清零,清 failReason/dispatchedAt;
   *  保留 reflection(重派 prompt 携带),清 autoRetriedAfterReflect
   *  (v53,spec §6.3/§6.4)。 */
  retryAgentTodo: (id: string, expectedWriterEpoch?: number) => Promise<void>;
  /** v53(2026-09-25 总指挥角色,spec §6.3):reflect 回合落归因 ——
   *  仅 failed 条目可写(pending/running 没有可归因的失败)。 */
  setAgentTodoReflection: (id: string, reflection: NonNullable<AgentTodo["reflection"]>) => Promise<void>;
  /** 引擎专用(Task 5,ledger Ruling 最小扩面):running → pending 且
   *  attempts+1,清 dispatchedAt —— agent 退出归位。通用原语
   *  transitionAgentTodo 无 patch 通道,无法表达 attempts+1。 */
  requeueAgentTodo: (id: string) => Promise<void>;
  /** 引擎专用(Task 5):派发落 running —— pending → running + attempts+1 +
   *  回填 target.paneId + 打 dispatchedAt。paneId 必须先于 running 落定
   *  (hasInFlight 按 paneId 判定);非 pending 拒绝(返回 false 不变更)。
   *  2026-10-15(跨机 Task 8):paneId 可缺省 —— 远程 hello 清单兜底派发
   *  时无 remote: 实例可钉(执行端以 failed 回帧收口);deviceId 一律随
   *  target 保留。 */
  markAgentTodoRunning: (
    id: string,
    paneId?: string,
    expectedWriterEpoch?: number,
    expectedRemoteAttempt?: AgentTodoRemoteAttempt,
  ) => Promise<boolean>;
  /** 接管(2026-09-26,spec §3):pending → running 的第二条路径 —— kaya
   *  没派发,但观测到目标 pane 在忙,认领并接管验收生命周期。与
   *  markAgentTodoRunning 的分水岭:不加 attempts(没派发就不烧次数)、
   *  不打 dispatchedAt;记 adopted/adoptedFrom/adoptedAt;回填
   *  target.paneId(验收引擎靠 paneId 命中)。非 pending 拒绝(幂等)。 */
  adoptAgentTodo: (id: string, paneId: string, source: "pane" | "agent_fallback") => Promise<boolean>;
  /** 引擎专用(2026-10-10 感知底座 final review):只回填 target.paneId,
   *  不做状态迁移 —— 「重新观察」迁移前解析到的新实例钉(transitionAgentTodo
   *  无 patch 通道,无法表达「只换钉」)。 */
  repinAgentTodoPane: (id: string, paneId: string, expectedWriterEpoch?: number) => Promise<void>;
  /** 实例指针清理(2026-09-21 死 pane 修复):target.paneId / watchPaneId
   *  是运行时实例引用,实例消失(退出/关 pane/重启)时必须清掉,否则
   *  时机/派发解析链(`watchPaneId ?? target.paneId ?? 同 agentId 兜底`)
   *  拿到死 pane 查无实例即短路,同 agent 别的实例闲着也永不命中。
   *  只清非 running 条目的 target(running 的是在途回合指针,由
   *  normalizeTodoListOnAgentExit 先归位再 unpin);watchPaneId 全态清。 */
  unpinAgentTodoPane: (paneId: string) => Promise<void>;
  /** 重启归一用:清全部条目的实例指针(running 已由 reconcile 先归位)。
   *  重启后 pane 还在但 agent 进程必死,指针必然全部失效。 */
  unpinAllAgentTodoPanes: () => Promise<void>;
  setAgentTodoRemoteAttempt: (
    id: string,
    attempt: AgentTodoRemoteAttempt | undefined,
    guard?: SetAgentTodoRemoteAttemptGuard,
  ) => Promise<boolean>;
  /** 原子校验 expectedAttempt 后回填 paneId 并锁定 failed(sensing_failed)。 */
  failAgentTodoRemoteAttempt: (
    id: string,
    expectedAttempt: AgentTodoRemoteAttempt,
    paneId: string,
    reason: string,
  ) => Promise<boolean>;
  patchAgentTodoList: (updater: (items: AgentTodo[]) => AgentTodo[], expectedWriterEpoch?: number, scope?: "legacy" | "remote") => Promise<void>;
  // Chat To Do List 区开合(2026-09-21 重设计):缺省 false(默认收起,
  // 收起态 summary 行显示计数);会话级运行时字段,不进 partialize。
  todoDockOpen: boolean;
  setTodoDockOpen: (open: boolean) => void;
  // v62(2026-10-21 通用 Agent 配置优化):「装完 agent 要不要分析配置?」
  // 引导的一次性关闭位。持久化 —— 关闭后不再弹出(用户明确表达过
  // 「不用了」,反复弹是骚扰)。旧 payload 缺该字段 → migrate 补 false。
  configOptimizePromptDismissed: boolean;
  setConfigOptimizePromptDismissed: (v: boolean) => void;
  // 2026-10-22(配置优化内联进设置页):设置页「分析配置」inline 回合的
  // 运行时相位机。agentId → { phase, at }:
  //   - analyzing:回合在途,卡内显示「正在分析…」;
  //   - no_suggestions:回合结束但 LLM 未提交提案,卡内提示可重试;
  //   - failed:回合以错误收尾(finish_reason=error),卡内提示失败;
  //   - null:无相位(已产出提案 / 已中止 / 已过期)—— 2026-10-24 review R6:
  //     **条目保留不删**,条目里的 conversationId 是设置页会话过滤的
  //     依据;条目被整条删掉后过滤退化成「不过滤」,跨会话会显示上一
  //     会话的卡。
  // 提案到达即清除相位(建议卡改由扫 messages 里 origin="settings" 的
  // 消息渲染)。**运行时字段,不进 partialize** —— 重启后回合已死,
  // analyzing 不该复活(与 llmStreaming 同先例)。
  configOptimizeInline: Record<
    string,
    {
      phase: "analyzing" | "no_suggestions" | "failed" | null;
      at: number;
      conversationId?: string;
      attemptId?: string;
    }
  >;
  setConfigOptimizeInline: (
    agentId: string,
    entry: {
      phase: "analyzing" | "no_suggestions" | "failed" | null;
      at: number;
      conversationId?: string;
      attemptId?: string;
    } | null,
  ) => void;
  // 定时任务(v40,持久化;CRUD actions 见下)
  schedules: ScheduledTask[];
  addSchedule: (t: Omit<ScheduledTask, "id" | "createdAt" | "lastRunAt" | "runCount">) => void;
  removeSchedule: (id: string) => void;
  setScheduleEnabled: (id: string, enabled: boolean) => void;
  /** 调度器触发后写 lastRunAt(due 判定 + 防重)并递增 runCount;
   *  达到 maxRuns 自动置 enabled=false(v41)。 */
  recordScheduleRun: (id: string, ts: number) => void;
  /** 2026-09-03 review:只推进 lastRunAt(防 hammer),不动 runCount /
   *  enabled。maxRuns 语义 = 「实际发起 N 次」而非「消耗 N 个周期」——
   *  skip / failed 从未触达 LLM 不计数;由调度器的预检跳过 / 失败 /
   *  reject 路径调用,recordScheduleRun 仅 started 路径使用。 */
  advanceScheduleLastRun: (id: string, ts: number) => void;
  // v57 兼容字段：Chat 使用技巧 UI 已移除。四个 tips* 字段与 setTipsEnabled /
  // rotateTip 仅为兼容旧持久 payload 保留（字段仍随 partialize 原样读写），
  // UI 不展示技巧、无生产 UI 调用方；不删 action、不动 persist version。
  /** 旧技巧总开关：仅为兼容旧持久字段保留，UI 不展示技巧。 */
  tipsEnabled: boolean;
  /** 旧技巧开关的兼容写入口：仅为兼容保留，无生产 UI 调用方。 */
  setTipsEnabled: (v: boolean) => void;
  /** 旧「各技巧已展示次数」；只保留旧持久数据，不参与选择逻辑。 */
  tipsShown: Record<string, number>;
  /** 旧当前技巧 id("" = 未初始化)。 */
  tipsCurrentId: string;
  /** 旧自动轮换时间戳(epoch ms)；只保留旧持久数据，轮换逻辑已移除。 */
  tipsLastRotateAt: number;
  /** 旧轮换动作：写当前条目 / 计数 +1 / 记轮换时间；仅为兼容旧持久字段保留，
   *  无生产 UI 调用方，不参与展示或选择。 */
  rotateTip: (nextId: string, now: number) => void;
  // 运行时字段（不持久化）
  taskPanelOpen: boolean;
  setTaskPanelOpen: (open: boolean) => void;
  // v45: 运行中 agent 状态栏开合状态(持久化 —— 侧栏开合跨会话记住,
  // 见 partialize 与 PersistedAppState)。
  agentsSidebarOpen: boolean;
  setAgentsSidebarOpen: (open: boolean) => void;
  // v68(2026-11-30 项目维度 Agent 列表):用户定义项目与自动分组折叠态(持久化)。
  workspaceProjects: WorkspaceProject[];
  autoProjectCollapsed: Record<string, boolean>;
  addWorkspaceProject: (input: AddWorkspaceProjectInput) => WorkspaceProjectMutationResult;
  updateWorkspaceProject: (
    id: string,
    patch: UpdateWorkspaceProjectPatch,
  ) => WorkspaceProjectMutationResult;
  removeWorkspaceProject: (id: string) => void;
  toggleWorkspaceProjectCollapsed: (id: string, collapsed?: boolean) => void;
  recordProjectKnownDir: (
    projectId: string,
    dirPath: string,
    options?: { moveToFront?: boolean },
  ) => void;
  syncProjectKnownDirs: (
    updates: ReadonlyArray<{ projectId: string; activeDirs: readonly string[] }>,
  ) => void;
  toggleAutoProjectCollapsed: (groupKey: string, collapsed?: boolean) => void;

  /**
   * v21: 视图模式(分屏 / chat 满屏 / terminal 满屏)。顶栏
   * `.workspace-views` 三态按钮直达 + ⌘⇧F / 综合菜单「聚焦」按
   * lastActivePane 折叠。进 partialize —— reload 后保留。
   * 见 docs/superpowers/specs/2026-07-06-collapsible-panes-design.md。
   */
  viewMode: ViewMode;
  setViewMode: (m: ViewMode) => void;

  /**
   * v21: 上次活跃的 pane(用户最后输入的位置)。⌘⇧F / 综合菜单
   * 「聚焦」在 split mode 下按它决定折叠到哪个 pane。进 partialize —
   * 一致的小 UX 提升(避免 reload 后折叠方向反掉)。
   */
  lastActivePane: ActivePane;
  setLastActivePane: (p: ActivePane) => void;

  /**
   * v22: 多 Tab 终端。每个 Tab 有独立的 PTY session。
   * terminal.tabs 是有序数组,terminal.activeTabId 标识当前 Tab。
   * sessionId 在运行时分配,不持久化。
   * 见 docs/superpowers/specs/2026-07-06-multi-tab-terminal-design.md。
   */
  terminal: TerminalState;
  /** 2026-11-16:shell.cwd 镜像「当前 active tab 的 active pane」cwd
   *  (顶栏目录 / safety / 审计读它)。直接写 activePaneId 的调用方
   *  (closePaneCore 让给 sibling、splitPane)也经这里同步;无匹配
   *  active tab 时不碰 shell.cwd。 */
  setTerminalTabs: (tabs: TerminalTab[]) => void;
  /** 同上不变量:切到目标 tab 时把其 active pane cwd 同步到 shell.cwd;
   *  目标 tab / pane 不存在时只改 activeTabId。 */
  setActiveTabId: (id: string) => void;
  /** v40:tab 重命名 —— trim 后非空写 customTitle;空串删除字段
   *  (回落 active pane 标题)。重名预检在 UI 层,不在此。 */
  renameTab: (tabId: string, title: string) => void;
  /** v51:pane 项目标签(v46 起,2026-09-21 从 tab 级下沉)—— trim 后非空
   *  写 project;空串/空白删除字段。
   *  与 renameTab 同构(空 = 清除),重名不预检(项目名允许重复)。 */
  setPaneProject: (paneId: string, project?: string) => void;
  /** v65:记录 pane 最近观察到的本机 Agent 类型;同值与未知 pane 为 no-op。 */
  setPaneLastAgentId: (paneId: string, agentId: string) => void;

  /**
   * round-98: terminal font size in pixels. Cmd+= / Cmd+- /
   * Cmd+0 hotkey (App.tsx) mutates this; Terminal.tsx reads it on
   * mount and writes it to `term.options.fontSize`. Persisted so
   * the user's preferred font size survives Cmd+Q. Default 12.5px
   * matches the hardcoded value xterm.js used pre-round-98 — users
   * who never pressed Cmd+= get the same UI as before.
   */
  fontSize: number;
  setFontSize: (size: number) => void;

  /**
   * round-99 (D1 follow-up): write the runtime sessionId for a pane
   * AFTER `createShellSession` resolves. Called from Terminal.tsx's
   * mount effect — the actual PTY creation moved out of `createTab`
   * (in terminalTabs.ts) so we can measure the pane size and pass
   * the correct cols/rows to `createShellSession` (otherwise the PTY
   * opens at the Rust fallback 120x40, and Claude Code's /help gets
   * formatted for 120 cols in a 177-col pane). The pane is added as
   * `status: "pending"` (sessionId="") by createTab; this action
   * flips it to `status: "alive"` once the PTY is born at the
   * measured size.
   *
   * v31: 从 setTabSessionId 改名为 setPaneSessionId,按 paneId 寻址。
   */
  setPaneSessionId: (paneId: string, sessionId: string) => void;
  /** v31: 更新 pane 标题(OSC 0/2 hook 路由目标)。 */
  setPaneTitle: (paneId: string, title: string) => void;
  /** v31: 更新 pane 前台进程标记(zsh preexec/precmd hook)。 */
  setPaneHasForeground: (paneId: string, v: boolean) => void;
  /** v31: 切换 tab 内的聚焦 pane(键盘输入路由目标)。
   *  2026-11-16:tab 为 active 时同步 shell.cwd;同一 paneId 重复调用时
   *  只有 shell.cwd 陈旧才写 `{ shell }`(不重建 tabs)。 */
  setActivePaneId: (tabId: string, paneId: string) => void;
  /** v31: 拖动分隔条 —— 更新 split 节点 ratio(内部调 paneLayout.setSplitRatio,clamp [0.1, 0.9])。 */
  setSplitRatioAction: (tabId: string, splitId: string, ratio: number) => void;

  /**
   * v20: 用户当前 locale(zh-CN | en)。LocaleProvider 在 store.locale
   * 为 undefined 时调 detect_system_locale 写入;Settings 下拉切换
   * 通过 setLocale 直接覆写。进 partialize —— 用户偏好跨 reload 保留。
   * Rust ChatOptions.locale(snake_case wire)从 useStore.getState().locale
   * 读取,见 src/lib/llm.ts::runAgent。
   */
  locale?: Locale;
  setLocale: (l: Locale) => void;
}

type PersistedShellConfig = Pick<ShellConfig, "shell" | "cwd"> &
  Partial<Pick<ShellConfig, "sessionId">>;

type PersistedTerminalPane = Pick<
  TerminalPane,
  "id" | "title" | "createdAt" | "cwd" | "status" | "project" | "lastAgentId"
>;

type PersistedTerminalTab = {
  id: string;
  layout: PaneLayoutNode;
  panes: Record<string, PersistedTerminalPane>;
  activePaneId: string;
  createdAt: number;
  // v40: 用户自定义 tab 名(item-level 可选,旧条目天然缺省)。
  customTitle?: string;
};

type PersistedTerminalState = {
  tabs: PersistedTerminalTab[];
  activeTabId: string;
};

type PersistedAppState = {
  llm: LLMConfig;
  // v39: 当前选中模型 id(语义不变)。
  activeModelId: string;
  removedChatModelId: string | null;
  /**
   * v43 (2026-09-10 统一模型库): 仅当 `modelLibrarySynced === false` 时
   * 落盘 —— 单一事实源是 ~/.kaya/model-library.json。这份是「旧 chat
   * profile 还没上推成功」的**专用重试来源**(R11 评审修复:早先用
   * modelProfiles 兼任重试来源,但镜像会被 boot 整批换成库派生结果,
   * 上推失败后下一次 persist 就把原始 baseUrl/model 抹掉、永久失去重试
   * 素材)。上推成功后由 setLegacyChatProfiles([]) 清空,下一次 persist
   * 即从 localStorage 移除。
   */
  legacyChatProfiles?: ModelProfile[];
  // v43 (2026-09-10 统一模型库): 旧 chat profile 上推迁移旗标。旧 payload
  // 缺字段 → migrate 补 false(下次 boot 重试)。
  modelLibrarySynced: boolean;
  // v43: 内置条目可编辑字段(不进统一库,随 store 持久化)。
  builtinModelSettings: { thinking: boolean; maxContextMessages: number };
  shell: PersistedShellConfig;
  scrubLevel: ScrubLevel;
  debugCapture: boolean;
  scrollbackPersistence: boolean;
  chatSessionId: string;
  chatSessionStartedAt: number;
  lastDismissedError: string | null;
  messages: Message[];
  currentConversationId: string;
  pendingChatThread: PendingChatThread | null;
  chatWorkspace: ChatWorkspace | null;
  searchProviders: SearchProvider[];
  // v50 (2026-09-21 跨 Agent ToDoList 重设计): v49 的 todos 拆回两实体 ——
  // tasks/taskFolders(记录型清单,还原 v48 形状)与 todoList(跨 Agent
  // 可执行条目)。旧 payload 缺字段时 migrate 按 version 三源迁移
  // (v48 队列映射 / v49 拆分 / v50+ 穿透,见 migrate 注释)。
  tasks: Task[];
  taskFolders: TaskFolder[];
  todoList: AgentTodo[];
  // v62(2026-10-21 通用 Agent 配置优化):引导一次性关闭位。
  configOptimizePromptDismissed: boolean;
  // v33: coding 模式开关(Task 3)—— 旧 payload 缺字段,migrate 补 false。
  codingMode: boolean;
  // v37 (2026-08-21 IM channel): 渠道配置五件套 —— 旧 payload 缺字段,
  // migrate 补默认值(secret 不在此列,走 keychain)。
  channelEnabled: boolean;
  channelKind: "feishu" | "wecom" | "slack";
  channelAppId: string;
  channelBotId: string;
  channelAllowlist: string[];
  // v38 (2026-08-22 镜像开关): 桌面 → 飞书镜像 opt-in —— 旧 payload 缺
  // 字段,migrate 补 false。
  channelMirrorEnabled: boolean;
  // v42 (2026-09-04 使用情况统计): 心跳上报开关 —— 旧 payload 缺字段,
  // migrate 补默认 true(路线 A 默认开)。
  analyticsEnabled: boolean;
  // v45 (2026-09-14 运行中 agent 状态栏): 侧栏开合 —— 旧 payload 缺字段,
  // migrate 补 false;v48 起语义翻转为默认显示(migrate 一律置 true)。
  agentsSidebarOpen: boolean;
  // v68 (2026-11-30 项目维度 Agent 列表): 用户定义项目与自动分组折叠态。
  workspaceProjects: WorkspaceProject[];
  autoProjectCollapsed: Record<string, boolean>;
  // v53 (2026-09-25 总指挥角色,spec §4): 指令确认模式 —— 旧 payload 缺
  // 字段,migrate 补 "ask"。
  commanderConfirmMode: CommanderConfirmMode;
  // v54 (2026-09-28 内置模型选择器): 内置模型选择 id,"" = 跟随默认 ——
  // 旧 payload 缺字段,migrate 补 ""。
  builtinChatModel: string;
  locale?: Locale;
  // v29: 更新检查 24h 节流时间戳。optional —— 旧 payload 没有它,
  // zustand merge 保留 initial state 的 null。
  lastUpdateCheckAt?: number | null;
  // v67(2026-11-26 预发布更新通道):更新通道偏好(stable | beta | alpha)。
  // 旧 payload 缺失或非法值在 migrate / merge 均一律回退 "stable"。
  updateChannel: UpdateChannel;
  viewMode: ViewMode;
  lastActivePane: ActivePane;
  fontSize: number;
  terminal: PersistedTerminalState;
  // v40: 定时任务(2026-09-02)。旧 payload 缺字段,migrate 补 []。
  schedules: ScheduledTask[];
  // v57: Chat 使用技巧(2026-10-04)。旧 payload 缺字段,migrate 补默认值。
  tipsEnabled: boolean;
  tipsShown: Record<string, number>;
  tipsCurrentId: string;
  tipsLastRotateAt: number;
};

export const defaultLLM: LLMConfig = {
  // v28: 默认内置(yunhou /chat 代理)—— 新用户无需配置任何 LLM key
  // 即可聊天(需 yunhou 登录 + 订阅,trial 自动发放)。自备 key 用户在
  // Settings 切到 OpenAI 兼容即可;migrate v28 已按配置痕迹回填。
  provider: "yunhou",
  baseUrl: "https://api.deepseek.com/v1",
  apiKey: "",
  // 默认模型:用户指定的 deepseek-v4-flash。若该名在 DeepSeek 文档里尚未发布,
  // 在 Settings 里把 model 改回 deepseek-chat 即可 —— 代码不感知具体名。
  model: "deepseek-v4-flash",
  // 推理模型:用户 2026-06-17 决定改用 deepseek-v4-flash(deepseek-reasoner
  // 已不再是默认)。thinking-mode 下切到 reasoningModel —— deepseek-v4-flash
  // 自带 COT,跟 reasoningModel 字段同名表示不开额外路由。如果用户之后想用
  // 别的 reasoning 模型,在 Settings 里改 reasoningModel 即可。
  reasoningModel: "deepseek-v4-flash",
  thinking: false,
  maxContextMessages: 50,
  // v52(2026-09-22 快速决策层):默认开;老 payload 由 migrate `?? true` 补齐。
  decisionEnabled: true,
};

/** 内置 profile 工厂。thinking/maxContextMessages 是内置条目上用户仅有的
 *  可编辑字段(Settings 语义),迁移时从旧 llm 带入。 */
export function builtinModelProfile(
  thinking = defaultLLM.thinking,
  maxContextMessages = defaultLLM.maxContextMessages,
): ModelProfile {
  return {
    id: "builtin",
    kind: "builtin",
    name: "",
    baseUrl: defaultLLM.baseUrl,
    model: defaultLLM.model,
    reasoningModel: defaultLLM.reasoningModel,
    thinking,
    maxContextMessages,
  };
}

/** profileId:"m_" + 8 hex(crypto 随机,与 chatSessionId 同款)。
 *  keychain key 形状规则 ^[a-z0-9_]{1,64}$ 只允许小写/数字/下划线,
 *  该形态直接兼容(`llm_api_key_${id}`)。 */
export function genModelProfileId(): string {
  return (
    "m_" +
    Array.from(crypto.getRandomValues(new Uint8Array(4)))
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("")
  );
}

export const defaultSearchProviders: SearchProvider[] = [];

/**
 * round-98: font-size clamp range for the terminal pane. Matches
 * the working range of xterm.js at common pane sizes — below FONT_SIZE_MIN
 * (8px) text becomes unreadable, above FONT_SIZE_MAX (32px) the
 * pane overflows on typical laptop screens. setFontSize clamps the
 * input; users can't accidentally go outside this band via Cmd+=
 * or Cmd+-. The default (12.5) matches the pre-round-98 hardcoded
 * value in Terminal.tsx.
 */
export const FONT_SIZE_MIN = 8;
export const FONT_SIZE_MAX = 32;
export const FONT_SIZE_DEFAULT = 12.5;
export const FONT_SIZE_STEP = 1;

const defaultShell: ShellConfig = {
  sessionId: null,
  shell: "/bin/zsh",
  cwd: "~/.kaya",
};

/** 2026-11-16:shell.cwd 镜像「当前 active tab 的 active pane」cwd
 *  (顶栏目录 / safety / 审计读它);无目标 tab / pane 时返回 undefined。 */
function activePaneCwd(
  tabs: TerminalTab[],
  activeTabId: string,
): string | undefined {
  const tab = tabs.find((t) => t.id === activeTabId);
  return tab?.panes[tab.activePaneId]?.cwd;
}

function shellWithActiveCwd(
  shell: ShellConfig,
  cwd: string | undefined,
): ShellConfig {
  return cwd === undefined || cwd === shell.cwd ? shell : { ...shell, cwd };
}

/** v50 迁移:旧队列态(v48 QueuedTaskState 与 v49 Todo 可执行态的并集)
 *  → AgentTodoState。done 不是状态 —— 验收 pass 即删条目(spec §5),
 *  迁移时丢弃(返回 null)。 */
function mapLegacyQueueState(s: string): AgentTodoState | null {
  if (s === "done") return null;                       // 丢弃
  if (s === "failed") return "failed";
  if (s === "queued" || s === "open" || s === "ready" || s === "waiting_precondition") return "pending";
  return "running";                                    // dispatching/dispatched/verifying
}

/** v48 taskQueue 条目(线上 v2.3.6 用户)。 */
type LegacyQueuedTask = {
  id: string; title: string; brief: string;
  target: { agentId: string; paneId?: string };
  sourcePaneId?: string; state: string; createdAt: number;
  dispatchedAt?: number; completedAt?: number;
  verdict?: string; verdictSummary?: string;
  attempts?: number; verifyAttempts?: number;
};

/** v49 全局 Todo(仅开发机,未发布)。 */
type LegacyTodo = {
  id: string; title: string; createdAt: number;
  state: string; dispatchMode?: string;
  archived?: boolean; inProgress?: boolean;
  brief?: string; target?: { agentId?: string; paneId?: string };
  precondition?: string; preconditionState?: string;
  watchPaneId?: string; context?: string;
  sourcePaneId?: string; dispatchedAt?: number; completedAt?: number;
  verdict?: string; verdictSummary?: string;
  attempts?: number; verifyAttempts?: number;
};

/** v48 taskQueue → AgentTodo(spec §4:attempts 带回,failed 的
 *  verdictSummary → failReason;verdict/verifyAttempts/completedAt 丢弃)。 */
function mapV48QueuedToAgentTodo(q: LegacyQueuedTask): AgentTodo | null {
  // 2026-09-21 发版 R6 Minor-1:脏 v48 payload 的 target 守卫(与 v49
  // 路径 N3 同款)—— 缺 target 的条目迁出 target:undefined 会在 boot
  // 主链 unpinAllAgentTodoPanes 直接抛 TypeError;空 agentId 是永不
  // 命中的幽灵条目。
  if (!q.target?.agentId) return null;
  const state = mapLegacyQueueState(q.state);
  if (!state) return null;
  return {
    id: q.id,
    title: q.title,
    brief: q.brief ?? "",
    target: q.target,
    ...(q.sourcePaneId ? { sourcePaneId: q.sourcePaneId } : {}),
    state,
    attempts: typeof q.attempts === "number" ? q.attempts : 0,
    createdAt: typeof q.createdAt === "number" ? q.createdAt : Date.now(),
    ...(typeof q.dispatchedAt === "number" ? { dispatchedAt: q.dispatchedAt } : {}),
    ...(state === "failed" && typeof q.verdictSummary === "string"
      ? { failReason: q.verdictSummary }
      : {}),
  };
}

/** v49 无 target 的 Todo → Task(spec §4:state "done" → completed,
 *  inProgress/archived 带回,updatedAt = completedAt ?? createdAt;
 *  folderId v49 已丢,无法恢复)。 */
function mapV49TodoToTask(t: LegacyTodo): Task {
  return {
    id: t.id,
    title: t.title,
    completed: t.state === "done",
    createdAt: typeof t.createdAt === "number" ? t.createdAt : Date.now(),
    updatedAt:
      typeof t.completedAt === "number"
        ? t.completedAt
        : typeof t.createdAt === "number"
          ? t.createdAt
          : Date.now(),
    ...(t.inProgress ? { inProgress: true } : {}),
    ...(t.archived ? { archived: true } : {}),
  };
}

/** v49 有 target 的 Todo → AgentTodo(spec §4:precondition/watchPaneId/
 *  context 带回,attempts 带回;dispatchMode/preconditionState/archived/
 *  inProgress 丢弃)。 */
function mapV49TodoToAgentTodo(t: LegacyTodo): AgentTodo | null {
  // 2026-09-21 发版 R5 N3:v49 `target: {}` 幽灵条目(agentId 缺省)丢弃
  // —— 空 agentId 永不命中任何实例、永不被询问,只能手动删。
  if (!t.target?.agentId) return null;
  const state = mapLegacyQueueState(t.state);
  if (!state) return null;
  return {
    id: t.id,
    title: t.title,
    brief: t.brief ?? "",
    target: {
      agentId: t.target.agentId,
      ...(t.target.paneId ? { paneId: t.target.paneId } : {}),
    },
    ...(t.sourcePaneId ? { sourcePaneId: t.sourcePaneId } : {}),
    ...(t.precondition ? { precondition: t.precondition } : {}),
    ...(t.watchPaneId ? { watchPaneId: t.watchPaneId } : {}),
    ...(t.context ? { context: t.context } : {}),
    state,
    attempts: typeof t.attempts === "number" ? t.attempts : 0,
    createdAt: typeof t.createdAt === "number" ? t.createdAt : Date.now(),
    ...(typeof t.dispatchedAt === "number" ? { dispatchedAt: t.dispatchedAt } : {}),
    ...(state === "failed" && typeof t.verdictSummary === "string"
      ? { failReason: t.verdictSummary }
      : {}),
  };
}

function collectUnfinalizedPeerHostMessageIds(raw: unknown): Set<string> {
  const ids = new Set<string>();
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return ids;
  for (const entry of Object.values(raw as Record<string, unknown>)) {
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) continue;
    const rec = entry as { pendingMessageId?: unknown; finalizedAt?: unknown };
    const isFinalized =
      typeof rec.finalizedAt === "number" && Number.isFinite(rec.finalizedAt);
    if (
      !isFinalized &&
      typeof rec.pendingMessageId === "string" &&
      rec.pendingMessageId
    ) {
      ids.add(rec.pendingMessageId);
    }
  }
  return ids;
}

function finalizeLegacyPeerHostMessages(
  messages: Message[],
  pendingIds: Set<string>,
  locale?: string,
): Message[] {
  if (pendingIds.size === 0 || !Array.isArray(messages)) return messages;
  const translated = i18n.isInitialized ? i18n.t("chat:commands.peerHostLegacyUnknown") : "";
  const content =
    typeof translated === "string" && translated && translated !== "commands.peerHostLegacyUnknown"
      ? translated
      : locale === "en"
        ? "Cross-device request outcome unknown (legacy cross-device chat ended across upgrade/restart; check the remote device before sending again)"
        : "跨机请求在对端执行状态未知（旧版跨机对话已在升级/重启后终止，请检查对端状态后再决定是否重新发起）";
  return messages.map((m) =>
    pendingIds.has(m.id)
      ? {
          ...m,
          role: "assistant" as const,
          kind: "warning" as const,
          content,
        }
      : m,
  );
}

const BUILTIN_MODEL_ID_MAX_LEN = 128;
const BUILTIN_OPAQUE_TOKEN_MIN_LEN = 32;
const BUILTIN_SECRET_PREFIXES = [
  "sk-", "sk_live_", "sk_test_", "rk_live_", "rk_test_", "pk_live_",
  "kayacp_", "kayagw_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_",
  "github_pat_", "glpat-", "xoxb-", "xoxp-", "xoxa-", "xoxr-",
  "AKIA", "ASIA", "AIza", "LTAI", "ya29.", "eyJ", "hf_", "r8_", "npm_",
  "pypi-", "SG.", "sq0atp-", "sq0csp-", "dckr_pat_", "tvly-", "AGE-SECRET-KEY-1",
  "-----BEGIN",
];
const BUILTIN_SECRET_PREFIXES_LOWER = [
  "accountkey=", "authorization:", "bearer ", "basic ",
  "token_", "token-", "secret_", "secret-",
  "api_key=", "api-key=", "apikey=", "access_token=", "refresh_token=",
];

function builtinLooksLikeJwtThreeSegments(seg: string): boolean {
  const parts = seg.split(".");
  if (parts.length !== 3) return false;
  const [a, b, c] = parts;
  const b64url = (s: string, minLen: number) => s.length >= minLen && /^[A-Za-z0-9_-]+$/.test(s);
  return a.startsWith("eyJ") && b64url(a, 4) && b64url(b, 4) && b64url(c, 1);
}

function builtinLooksLikeTwilioOrTelegramSecret(seg: string): boolean {
  if (/^SK[0-9a-fA-F]{32}$/.test(seg)) return true;
  const idx = seg.indexOf(":");
  if (idx >= 6) {
    const digits = seg.slice(0, idx);
    const token = seg.slice(idx + 1);
    if (/^\d{6,}$/.test(digits) && token.length >= 30 && /^[A-Za-z0-9_-]+$/.test(token)) {
      return true;
    }
  }
  return false;
}

function builtinLooksLikeOpaqueTokenSegment(seg: string): boolean {
  if (seg.length >= 24 && /^[A-Za-z0-9]+$/.test(seg)) return true;
  const parts = seg.split(/[-_]/);
  if (parts.some((p) => p.length >= 24 && /^[A-Za-z0-9]+$/.test(p))) return true;
  if (seg.length >= BUILTIN_OPAQUE_TOKEN_MIN_LEN && /^[A-Za-z0-9_-]+$/.test(seg)) {
    let randomCaseParts = 0;
    let mixedAlnumLongParts = 0;
    for (const p of parts) {
      if (/[a-z][A-Z]/.test(p) || /[0-9][A-Za-z][0-9]/.test(p)) randomCaseParts += 1;
      if (p.length >= 8 && /[A-Za-z]/.test(p) && /[0-9]/.test(p)) mixedAlnumLongParts += 1;
    }
    if (
      randomCaseParts >= 2 ||
      (randomCaseParts >= 1 && seg.includes("_")) ||
      mixedAlnumLongParts >= 2 ||
      (seg.includes("_") && parts.some((p) => p.length >= 16))
    ) {
      return true;
    }
  }
  return false;
}

function builtinHasEmbeddedSecretAtDelimiter(value: string): boolean {
  for (let idx = 0; idx < value.length; idx += 1) {
    if (idx > 0 && !":/@._- ".includes(value[idx - 1])) continue;
    const sub = value.slice(idx);
    const subLow = sub.toLowerCase();
    if (
      BUILTIN_SECRET_PREFIXES.some((p) => sub.startsWith(p)) ||
      BUILTIN_SECRET_PREFIXES_LOWER.some((p) => subLow.startsWith(p)) ||
      builtinLooksLikeJwtThreeSegments(sub) ||
      builtinLooksLikeTwilioOrTelegramSecret(sub)
    ) {
      return true;
    }
  }
  return false;
}

function builtinSegmentLooksSecret(seg: string): boolean {
  if (!seg) return false;
  if (BUILTIN_SECRET_PREFIXES.some((p) => seg.startsWith(p))) return true;
  const lower = seg.toLowerCase();
  if (BUILTIN_SECRET_PREFIXES_LOWER.some((p) => lower.startsWith(p))) return true;
  if (builtinLooksLikeJwtThreeSegments(seg)) return true;
  if (builtinLooksLikeTwilioOrTelegramSecret(seg)) return true;
  return builtinLooksLikeOpaqueTokenSegment(seg);
}

export function isValidBuiltinModelId(raw: unknown): raw is string {
  if (typeof raw !== "string") return false;
  if (!raw || raw.length > BUILTIN_MODEL_ID_MAX_LEN || raw !== raw.trim()) return false;
  if (raw.includes("://") || raw.includes("..") || raw.includes("//")) return false;
  if (!/^[A-Za-z0-9][A-Za-z0-9._:/@-]*$/.test(raw)) return false;
  const scrubbed = scrubText(raw, { level: "balanced" });
  if (
    scrubbed.redactions.some((r) =>
      r.category === "entropy-string"
        ? false
        : r.category === "url-credentials"
          ? raw.includes("://")
          : true,
    )
  ) {
    return false;
  }
  if (builtinSegmentLooksSecret(raw) || builtinHasEmbeddedSecretAtDelimiter(raw)) return false;
  if (raw.split(/[:/@ ]/).some((seg) => builtinSegmentLooksSecret(seg))) return false;
  return !raw.split(/[:/@. ]/).some((seg) => builtinSegmentLooksSecret(seg));
}

export function sanitizeBuiltinModelId(raw: unknown): string {
  if (typeof raw !== "string") return "";
  const trimmed = raw.trim();
  return isValidBuiltinModelId(trimmed) ? trimmed : "";
}

export const useStore = create<AppState>()(
  persist(
    (set, get) => ({
      messages: [],
      llm: defaultLLM,
      // v39 模型一级公民:新装仅内置 profile,active = builtin
      modelProfiles: [builtinModelProfile()],
      activeModelId: "builtin",
      removedChatModelId: null,
      // v43 统一模型库:迁移旗标(boot 时按需上推旧 profile)
      modelLibrarySynced: false,
      // v43 R11:上推重试来源(新装为空;migrate 从旧 payload 抄入)
      legacyChatProfiles: [],
      // v43:内置条目可编辑字段(不进统一库)
      builtinModelSettings: {
        thinking: defaultLLM.thinking,
        maxContextMessages: defaultLLM.maxContextMessages,
      },
      // v43:库 provider 原始切片运行时快照(不落盘,boot 时由库加载填充)
      modelLibraryProviders: [],
      shell: defaultShell,
      llmStreaming: false,
      codexTurnPhase: null,
      codexRuntimeStatus: null,
      codexPermissionMode: "ask_workspace",
      codexCollaborationMode: "default",
      codexReasoningEffort: "auto",
      codexAllowExternalEcosystem: false,
      setCodexRuntimeStatus: (status) => set({ codexRuntimeStatus: status }),
      setCodexPermissionMode: (mode) =>
        set((s) => ({
          codexPermissionMode: mode,
          codexAllowExternalEcosystem:
            mode === "read_only" ? false : s.codexAllowExternalEcosystem,
        })),
      setCodexCollaborationMode: (mode) => set({ codexCollaborationMode: mode }),
      setCodexReasoningEffort: (effort) => set({ codexReasoningEffort: effort }),
      setCodexAllowExternalEcosystem: (allow) =>
        set((s) => ({
          codexAllowExternalEcosystem:
            s.codexPermissionMode === "read_only" ? false : allow === true,
        })),
      compactInProgress: false,
      // E51:重试暂存,运行时字段(不进 partialize)
      lastSentText: null,
      codingMode: false,
      // v53 (2026-09-25 总指挥角色): 指令确认模式,默认询问
      commanderConfirmMode: "ask",
      // v54 (2026-09-28 内置模型选择器): 默认「跟随默认」(空串)
      builtinChatModel: "",
      pendingHandoffSummary: null,
      pendingHandoffId: null,
      // v37 (2026-08-21 IM channel): 渠道配置默认值(secret 走 keychain)
      channelEnabled: false,
      channelKind: "feishu",
      channelAppId: "",
      channelBotId: "",
      channelAllowlist: [],
      // v38 (2026-08-22 镜像开关): 默认关(opt-in)
      channelMirrorEnabled: false,
      // v42 (2026-09-04 使用情况统计): 心跳上报开关,默认开(路线 A)
      analyticsEnabled: true,
      // 2026-09-01:渠道运行时状态缓存,运行时字段不持久化(同 appInfo)
      channelStatus: null,
      agentTarget: null,
      pendingAgentTargetNote: null,
      // 默认 true(乐观):冷启动时 UI 不会先 flash 一帧"已断开"。
      // createShellSession 失败时 App.tsx 的 catch 会翻 false;
      // 真正死了的时候 App.tsx 的 EOF listener 也会翻 false。
      // 也就是说,真正出错时才会从 true 翻 false,正常路径不闪。
      shellAlive: true,

      chatSessionId: "",
      chatSessionStartedAt: 0,
      currentConversationId: "",
      pendingChatThread: null,
      chatWorkspace: null,
      setChatWorkspace: (project) => {
        const state = get();
        if (state.llmStreaming || state.compactInProgress) return;
        const next = parseChatWorkspace(project);
        if (project && !next) return;
        if (JSON.stringify(next) === JSON.stringify(state.chatWorkspace)) return;
        invalidateChatRuntimeSwitch();
        setLastSentImages(null);
        set({
          chatWorkspace: next, currentConversationId: "", pendingHandoffId: null, pendingHandoffSummary: null,
          pendingChatThread: invalidateResume(state.pendingChatThread),
          lastSentText: null,
          // 保留错误记录，删除动作和原文，避免新项目再次发送后旧按钮恢复。
          messages: state.messages.map((message) => message.action === "retry"
            ? { ...message, action: undefined, retryText: undefined, retryImages: undefined, retryHadImages: undefined }
            : message),
        });
      },
      setCurrentConversationId: (id) => {
        let changed = false;
        set((s) => {
          changed = s.currentConversationId !== id;
          return {
            currentConversationId: id,
            ...(changed ? {
              pendingHandoffSummary: null, pendingHandoffId: null,
              pendingChatThread: pendingAfterSwitch(s, id),
            } : {}),
          };
        });
        if (changed) invalidateChatRuntimeSwitch();
      },

      startNewChatSession: () => {
        invalidateChatRuntimeSwitch();
        setLastSentImages(null);
        const prev = get().chatSessionId;
        const newId =
          "s_" +
          Array.from(crypto.getRandomValues(new Uint8Array(4)))
            .map((b) => b.toString(16).padStart(2, "0"))
            .join("");
        // 新会话必须开新 Rust conv,否则 Rust 端把新 turn append 到旧
        // conv_id (ConversationStore::append_message 自动 or_insert_with
        // 建空 conv —— 见 conversation.rs:62-79 注释),旧 session UI
        // messages 跟新 conv LLM 上下文错位。
        set({
          chatSessionId: newId,
          chatSessionStartedAt: Date.now(),
          messages: [],
          lastSentText: null,
          currentConversationId: "",
          pendingChatThread: null,
          agentTarget: null,
          pendingAgentTargetNote: null,
          pendingHandoffSummary: null,
          pendingHandoffId: null,
        });
        // fire-and-forget audit event. 之前用 dynamic import + .catch(()=>{})
        // 静默吞错,导致 session-start 事件 0 落盘(其他 6 个 kind 走静态
        // import 正常工作)—— 见 audit.ts:55-56 注释,dynamic import 反
        // 而贵且会出 reject。recordEvent 自身在 queueMicrotask 里 catch
        // write 失败并 console.warn,这里不需要再套一层 catch。
        recordEvent({
          kind: "session-start",
          ts: Date.now(),
          sessionId: newId,
          previousSessionId: prev || undefined,
        });
      },

      pushMessage: (m) => {
        const id = crypto.randomUUID();
        set((s) => ({
          // 审查修复 Task 5:无界增长 → 保留最近 MAX_STORE_MESSAGES 条。
          messages: capMessages([...s.messages, { ...m, id, createdAt: Date.now() }]),
        }));
        return id;
      },
      appendToMessage: (id, delta) =>
        set((s) => ({
          messages: s.messages.map((m) =>
            m.id === id ? { ...m, content: m.content + delta } : m,
          ),
        })),
      appendReasoning: (id, delta) =>
        set((s) => ({
          messages: s.messages.map((m) =>
            m.id === id ? { ...m, reasoning: (m.reasoning ?? "") + delta } : m,
          ),
        })),
      updateMessage: (id, patch) =>
        set((s) => ({
          messages: s.messages.map((m) =>
            m.id === id ? { ...m, ...patch } : m,
          ),
        })),
      clearRetryActions: () =>
        set((s) =>
          s.messages.some((m) => m.action === "retry")
            ? {
                messages: s.messages.map((message) =>
                  message.action === "retry"
                    ? {
                        ...message,
                        action: undefined,
                        retryText: undefined,
                        retryImages: undefined,
                        retryHadImages: undefined,
                      }
                    : message,
                ),
              }
            : {},
        ),
      removeMessages: (ids) =>
        set((s) => {
          const drop = new Set(ids);
          return { messages: s.messages.filter((m) => !drop.has(m.id)) };
        }),
      setToolCall: (messageId, toolCall) => {
        set((s) => ({
          messages: s.messages.map((m) => {
            if (m.id !== messageId) return m;
            const tcs = m.toolCalls ?? [];
            const idx = tcs.findIndex((t) => t.id === toolCall.id);
            const next =
              idx >= 0
                ? tcs.map((t) => (t.id === toolCall.id ? toolCall : t))
                : [...tcs, toolCall];
            return { ...m, toolCalls: next };
          }),
        }));
      },
      updateToolCall: (messageId, toolCallId, patch) => {
        set((s) => ({
          messages: s.messages.map((m) => {
            if (m.id !== messageId) return m;
            return {
              ...m,
              toolCalls: m.toolCalls?.map((t) =>
                t.id === toolCallId ? { ...t, ...patch } : t,
              ),
            };
          }),
        }));
      },
      appendToolCallOutput: (messageId, toolCallId, delta) => {
        if (!delta) return;
        const limit = 50_000;
        set((s) => {
          let changed = false;
          const messages = s.messages.map((m) => {
            if (m.id !== messageId || !m.toolCalls) return m;
            const idx = m.toolCalls.findIndex((t) => t.id === toolCallId);
            if (idx < 0) return m;
            const tc = m.toolCalls[idx]!;
            if (tc.status === "error" || tc.status === "done") return m;
            const prev = tc.output ?? "";
            if (prev.length >= limit) {
              if (tc.outputTruncated) return m;
              changed = true;
              const nextTcs = [...m.toolCalls];
              nextTcs[idx] = { ...tc, outputTruncated: true };
              return { ...m, toolCalls: nextTcs };
            }
            const room = limit - prev.length;
            const truncated = delta.length > room;
            const nextOut = prev + (truncated ? delta.slice(0, room) : delta);
            changed = true;
            const nextTcs = [...m.toolCalls];
            nextTcs[idx] = {
              ...tc,
              output: nextOut,
              ...(truncated ? { outputTruncated: true } : {}),
            };
            return { ...m, toolCalls: nextTcs };
          });
          return changed ? { messages } : s;
        });
      },
      markPendingToolCallsStopped: (messageIds) => {
        const stoppedAt = Date.now();
        // 限定作用域(2026-10-25,PR #131 Task 3):只翻本回合登记的
        // store 消息;不传 = 全量(⏹ 的旧语义)。
        const limited = messageIds ? new Set(messageIds) : null;
        set((s) => ({
          messages: s.messages.map((m) => {
            if (limited && !limited.has(m.id)) return m;
            const tcs = m.toolCalls;
            if (!tcs) return m;
            // 只翻 status="pending" / "running" 的;已 done/error 的不动,避免
            // 覆盖掉 tool_call_completed 已经写好的真实结果。
            const next = tcs.map((t) =>
              t.status === "pending" || t.status === "running"
                ? {
                    ...t,
                    status: "error" as const,
                    error: "已停止",
                    finishedAt: stoppedAt,
                  }
                : t,
            );
            return { ...m, toolCalls: next };
          }),
        }));
      },
      setLLMStreaming: (v) => {
        set((s) => ({
          llmStreaming: v,
          ...(!v || !s.llmStreaming ? { codexTurnPhase: null } : {}),
        }));
        if (v) invalidateChatRuntimeSwitch();
      },
      setCompactInProgress: (v) => {
        set({ compactInProgress: v });
        if (v) invalidateChatRuntimeSwitch();
      },
      setLastSentText: (t) => set({ lastSentText: t }),
      setCodingMode: (v) => set({ codingMode: v }),
      // v53 (2026-09-25 总指挥角色): 指令确认模式 setter
      setCommanderConfirmMode: (mode) => set({ commanderConfirmMode: mode }),
      setBuiltinChatModel: (id) => set({ builtinChatModel: sanitizeBuiltinModelId(id) }),
      setPendingHandoffSummary: (summary) => {
        let changed = false;
        const next =
          typeof summary === "string" && summary.length > 0 ? summary : null;
        set((s) => {
          changed = next !== s.pendingHandoffSummary;
          return { pendingHandoffSummary: next, ...(next === null ? { pendingHandoffId: null } : {}) };
        });
        if (changed) invalidateChatRuntimeSwitch();
      },
      // v37 (2026-08-21 IM channel): 渠道配置 setter(逐字段,同 setCodingMode 模式)
      setChannelEnabled: (v) => set({ channelEnabled: v }),
      setChannelKind: (k) => set({ channelKind: k }),
      setChannelAppId: (v) => set({ channelAppId: v }),
      setChannelBotId: (v) => set({ channelBotId: v }),
      setChannelAllowlist: (v) => set({ channelAllowlist: v }),
      // v38 (2026-08-22 镜像开关): 同 setCodingMode 模式
      setChannelMirrorEnabled: (v) => set({ channelMirrorEnabled: v }),
      // v42 (2026-09-04 使用情况统计): 同 setCodingMode 模式
      setAnalyticsEnabled: (v) => set({ analyticsEnabled: v }),
      setChannelStatus: (s) => set({ channelStatus: s }),
      setAgentTarget: (t) => set({ agentTarget: t }),
      setPendingAgentTargetNote: (note) => set({ pendingAgentTargetNote: note }),
      setLLMConfig: (patch) => set((s) => ({ llm: { ...s.llm, ...patch } })),
      setDecisionEnabled: (v) =>
        set((s) => ({ llm: { ...s.llm, decisionEnabled: v } })),
      // v39 模型一级公民:切换 = profile 全量投影进 llm 快照(唯一双写点)。
      // apiKey 由调用方(modelProfiles.ts::switchActiveModel / Settings save)
      // 先经 keychain 异步读出再传入 —— store action 保持同步,且 store 不
      // 反向依赖 secrets.ts(避免循环 import:secrets.ts import store)。
      setActiveModel: (id, apiKey, boundary, builtinModelId) =>
        set((s) => {
          const p = s.modelProfiles.find((x) => x.id === id);
          if (!p) return {};
          const providerId = profileProviderId(id);
          const changesProvider = profileProviderId(s.activeModelId) !== providerId;
          const oldModel = s.legacyChatProfiles.find((profile) => profile.id === s.activeModelId)?.model ?? s.llm.model;
          const sameMigratedModel = changesProvider && p.model === oldModel &&
            s.modelLibraryProviders.some((provider) => provider.id === providerId && provider.legacy_entry_id === s.activeModelId);
          const normalizedBuiltin =
            p.kind === "builtin" && builtinModelId !== undefined
              ? sanitizeBuiltinModelId(builtinModelId)
              : undefined;
          const builtinSubmodelChanged =
            p.kind === "builtin" &&
            normalizedBuiltin !== undefined &&
            s.activeModelId === id &&
            s.builtinChatModel !== normalizedBuiltin;
          const rotatesConversation =
            (id !== s.activeModelId || builtinSubmodelChanged) && !sameMigratedModel;
          if (rotatesConversation && (s.llmStreaming || s.compactInProgress)) return {};
          return {
            ...(boundary ?? (rotatesConversation ? {
              currentConversationId: "",
              pendingHandoffSummary: null,
              pendingHandoffId: null,
            } : {})),
            pendingChatThread: rotatesConversation && boundary?.currentConversationId !== s.currentConversationId
              ? pendingAfterSwitch(s, boundary?.currentConversationId ?? "")
              : s.pendingChatThread,
            activeModelId: id,
            removedChatModelId: null,
            ...(normalizedBuiltin !== undefined ? { builtinChatModel: normalizedBuiltin } : {}),
            llm: {
              provider: p.kind === "builtin" ? "yunhou" : "openai-compatible",
              baseUrl: p.baseUrl,
              apiKey,
              model: p.model,
              reasoningModel: p.reasoningModel,
              thinking: p.thinking,
              maxContextMessages: p.maxContextMessages,
              // v52:decisionEnabled 是全局开关(非条目级),全量重建时保留
              // 当前值,不随切模型重置。
              decisionEnabled: s.llm.decisionEnabled,
            },
          };
        }),
      upsertModelProfile: (profile) =>
        set((s) => {
          const idx = s.modelProfiles.findIndex((x) => x.id === profile.id);
          return {
            modelProfiles:
              idx >= 0
                ? s.modelProfiles.map((x) => (x.id === profile.id ? profile : x))
                : [...s.modelProfiles, profile],
            // v43 统一模型库:内置条目不进库,它的可编辑字段单独持久化
            // (否则重启后随运行时镜像一起丢)。
            ...(profile.id === "builtin"
              ? {
                  builtinModelSettings: {
                    thinking: profile.thinking,
                    maxContextMessages: profile.maxContextMessages,
                  },
                }
              : {}),
          };
        }),
      removeModelProfile: (id) =>
        set((s) => {
          const target = s.modelProfiles.find((x) => x.id === id);
          // 内置条目不可删(恒在首位,是删除 active 项时的回退目标)。
          if (!target || target.kind === "builtin") return {};
          const modelProfiles = s.modelProfiles.filter((x) => x.id !== id);
          if (s.activeModelId !== id) return { modelProfiles };
          // v43 R11:删除路径的组件还会补一次「activeModelId === 被删 id →
          // 回退内置」的守卫 —— 那条不依赖镜像,能兜住「条目的 chat 端点被
          // 摘掉后已不在镜像里、但 activeModelId 还指着它」的悬空态。
          // 回退目标按 kind 找内置条目(它不可删,且 setModelLibrary 恒把它
          // 置于首位);不写死下标,免得那条不变量将来被打破时静默退化。
          const b =
            modelProfiles.find((x) => x.kind === "builtin") ?? modelProfiles[0];
          if (!b) return { modelProfiles };
          return {
            modelProfiles,
            activeModelId: b.id,
            removedChatModelId: null,
            llm: {
              provider: "yunhou",
              baseUrl: b.baseUrl,
              apiKey: "",
              model: b.model,
              reasoningModel: b.reasoningModel,
              thinking: b.thinking,
              maxContextMessages: b.maxContextMessages,
              // v52:同 setActiveModel —— 全局开关在回退重建时保留。
              decisionEnabled: s.llm.decisionEnabled,
            },
          };
        }),
      // v43:原始切片 + chat 投影一起落(避免两次 set / 两个渲染帧的中间态)
      setModelLibrary: (providers, profiles) =>
        set({ modelLibraryProviders: providers, modelProfiles: profiles }),
      setModelLibrarySynced: (v) => set({ modelLibrarySynced: v }),
      setLegacyChatProfiles: (profiles) => set({ legacyChatProfiles: profiles }),
      setShellConfig: (patch) =>
        set((s) => ({ shell: { ...s.shell, ...patch } })),
      // Round-112 fix: per-pane cwd setter used by the OSC 7 cwd-capture
      // path. Patches the SPECIFIC pane's cwd (background pane cd cannot
      // corrupt the active pane). When the target pane is the active
      // tab's ACTIVE pane, additionally mirrors to `shell.cwd` so the
      // App.tsx consumers that read `shell.cwd` as the "active shell's
      // cwd" stay in sync:
      //   - `src/lib/safety.ts::297` — LLM run_shell path-escape
      //     detection uses shell.cwd as the trusted root
      //   - `src/components/SettingsAudit.tsx::58` — audit replayer
      //     uses shell.cwd as the cwd context for replay
      //
      // Pre-round-112 the same mirror triggered the dead round-91 App.tsx
      // CWD watcher (`useEffect(() => handleReconnect(), [cwd])`), which
      // killed + re-spawned the PTY on every `cd` — visible as "shell
      // reloads on cd". The watcher is removed in this round (round-91
      // TODO option b cleanup), so the mirror is now safe: shell.cwd
      // updates without any side effect beyond updating subscribers.
      //
      // Skip-no-op: identical cwd on the target pane is a no-op (no new
      // tabs array reference) so React subscribers don't re-render.
      //
      // v31: 按 paneId 寻址(内部遍历 tabs 找 pane);镜像条件从
      // 「active tab」收紧到「active tab 的 active pane」。
      setPaneCwdById: (paneId, cwd) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.panes[paneId] !== undefined);
          if (idx === -1) return s;
          const current = s.terminal.tabs[idx]!;
          const pane = current.panes[paneId]!;
          if (pane.cwd === cwd) return s;
          const tabs = s.terminal.tabs.map((t, i) =>
            i === idx ? { ...t, panes: { ...t.panes, [paneId]: { ...pane, cwd } } } : t,
          );
          // Only mirror to shell.cwd when the target pane is the active
          // tab's active pane AND shell.cwd is stale. Skipping the
          // stale-sync-on-no-change branch that the round-111 review C5
          // mirror had — pre-fix the stale-sync was a workaround for
          // tab.cwd and shell.cwd diverging, but the v22 migration
          // initializer now seeds both from the same source at boot, so
          // they start in sync.
          const shouldMirrorShell =
            s.terminal.activeTabId === current.id &&
            current.activePaneId === paneId &&
            s.shell.cwd !== cwd;
          return {
            shell: shouldMirrorShell ? { ...s.shell, cwd } : s.shell,
            terminal: { ...s.terminal, tabs },
          };
        }),
      setShellAlive: (v) => set({ shellAlive: v }),
      resetMessages: () => set({ messages: [] }),

      scrubLevel: "aggressive",
      setScrubLevel: (l) => set({ scrubLevel: l }),

      // Round-23: persist-error banner. Boot effect in App.tsx
      // populates this via `llmLastPersistError()`; reset to null
      // when the user dismisses the banner.
      persistError: null,
      setPersistError: (msg) => set({ persistError: msg }),
      // Round-38: tracks the last-dismissed persist-error so
      // the boot effect can avoid resurrecting it. See
      // `App.tsx:101-112` and `Composer.tsx:111-113`.
      lastDismissedError: null,
      setLastDismissedError: (msg) => set({ lastDismissedError: msg }),

      // Round-56 (2026-06-28): app 构建元信息,启动 fetch 一次,
      // 运行时字段不持久化。AboutDialog 和 Chat empty state 都从这里读。
      appInfo: null,
      setAppInfo: (info) => set({ appInfo: info }),
      updateInfo: null,
      setUpdateInfo: (r) => set({ updateInfo: r }),
      lastUpdateCheckAt: null,
      setLastUpdateCheckAt: (ts) => set({ lastUpdateCheckAt: ts }),
      updateChannel: "stable",
      setUpdateChannel: (channel) =>
        set((s) => {
          const next = normalizeUpdateChannel(channel);
          return {
            updateChannel: next,
            // 切换通道后旧通道的检查结果立即失效,避免新通道检查失败或关闭弹窗时残留旧通道 updateInfo。
            ...(s.updateInfo && s.updateInfo.channel !== next
              ? { updateInfo: null }
              : {}),
          };
        }),

      // search providers (Tavily integration, round-58)
      searchProviders: defaultSearchProviders,
      setSearchProviders: (providers) => set({ searchProviders: providers }),

      tasks: [],
      taskFolders: [],
      todoList: [],
      // v62(2026-10-21 通用 Agent 配置优化):引导关闭位(持久化)
      configOptimizePromptDismissed: false,
      setConfigOptimizePromptDismissed: (v: boolean) =>
        set({ configOptimizePromptDismissed: v }),
      // 2026-10-22(配置优化内联进设置页):inline 回合相位机(运行时,
      // 不进 partialize —— 重启后回合已死,analyzing 不该复活)。
      configOptimizeInline: {},
      setConfigOptimizeInline: (agentId, entry) =>
        set((s) => {
          const next = { ...s.configOptimizeInline };
          if (entry) next[agentId] = entry;
          else delete next[agentId];
          return { configOptimizeInline: next };
        }),
      taskPanelOpen: false,
      // v45: 运行中 agent 状态栏开合(持久化)
      // v48 (2026-09-19 持久显示):默认 true —— coding 模式下一眼看到
      // agent 状态;手动收起(‹ / 背板)才写回 false 并记住。
      agentsSidebarOpen: true,
      // v68: 工作区用户定义项目列表与自动分组折叠态(持久化)
      workspaceProjects: [],
      autoProjectCollapsed: {},
      // v40: 定时任务列表(持久化)
      schedules: [],
      // v57(2026-10-04)Chat 使用技巧:UI 已移除;四个字段与两个 action 仅为兼容
      // 旧 payload 保留(默认值 / 写入路径照旧),UI 不展示技巧。
      tipsEnabled: true,
      setTipsEnabled: (v) => set({ tipsEnabled: v }),
      tipsShown: {},
      tipsCurrentId: "",
      tipsLastRotateAt: 0,
      rotateTip: (nextId, now) =>
        set((s) => ({
          tipsCurrentId: nextId,
          tipsLastRotateAt: now,
          tipsShown: {
            ...s.tipsShown,
            [nextId]: (s.tipsShown[nextId] ?? 0) + 1,
          },
        })),

      addSchedule: (t) =>
        set((s) => {
          const createdAt = Date.now();
          // v41(2026-09-02 次数上限):runCount 是调度器内部计数,外部传入
          // 一律丢弃(防伪造「从未跑过 / 已跑满」—— 调用方可能绕过 UI 直接
          // 调 action);maxRuns 非有限 number 或 <1 → 只丢该字段不拒整条
          // (脏值 fail-closed 由 isDue 兜底,这里先把持久化 shape 归一)。
          const {
            runCount: _dropRunCount,
            maxRuns: rawMaxRuns,
            ...rest
          } = t as typeof t & { runCount?: unknown; maxRuns?: unknown };
          const cleanMaxRuns =
            typeof rawMaxRuns === "number" &&
            Number.isFinite(rawMaxRuns) &&
            rawMaxRuns >= 1
              ? rawMaxRuns
              : undefined;
          return {
            schedules: [
              ...s.schedules,
              {
                ...rest,
                ...(cleanMaxRuns !== undefined
                  ? { maxRuns: cleanMaxRuns }
                  : {}),
                // R4-J3(2026-09-02):prompt trim + 截断 32 KiB(对齐 user
                // input guard 的 32 KiB 上限)——一次超大粘贴可撑爆
                // localStorage 5MB 配额,连带整个 store persist 失败。
                // UI 层 textarea 另有 maxLength=32768(字符),这里是兜底。
                // R5-K2(2026-09-02):截断与 guard 同一把尺 —— 按 UTF-8
                // 字节切(code-point 边界,不切孤代理),「存的就是会发的」:
                // 旧 slice(0, 32*1024) 按 UTF-16 单元切,全中文 prompt
                // ≈96KiB 字节照存、每次 fire 被 guard 再截推「已截断」噪音;
                // 骑 surrogate 切出的孤代理经 JSON.stringify 转义后 Rust
                // serde 拒收,任务每周期静默失败。
                prompt: truncateToUtf8Bytes(rest.prompt.trim(), 32 * 1024).text,
                id: crypto.randomUUID(),
                createdAt,
                // F10(2026-09-02 review):daily 任务创建当天时刻已过会立即
                // fire(意外)—— 初始化 lastRunAt=createdAt,语义 = 「从
                // 明天起生效」(createdAt 在当天时刻之前时,该天时刻到了
                // 仍 due:lastRunAt < target)。interval 不变(lastRunAt
                // 缺省 = 以 createdAt 为基准起算)。
                ...(rest.kind === "daily" ? { lastRunAt: createdAt } : {}),
              },
            ],
          };
        }),
      removeSchedule: (id) =>
        set((s) => ({ schedules: s.schedules.filter((x) => x.id !== id) })),
      setScheduleEnabled: (id, enabled) =>
        set((s) => ({
          schedules: s.schedules.map((x) => {
            if (x.id !== id) return x;
            // v41(2026-09-02):重新启用已跑满(maxRuns 合法且 runCount ≥
            // maxRuns)的任务 = 「再来 N 次」—— 重置 runCount=0,否则启用
            // 后第一次 fire 又被 recordScheduleRun 的跑满判定立即停用
            // (永不 due)。未跑满的启用不动 runCount(继续累计)。
            const resetRunCount =
              enabled === true &&
              typeof x.maxRuns === "number" &&
              Number.isFinite(x.maxRuns) &&
              x.maxRuns >= 1 &&
              (x.runCount ?? 0) >= x.maxRuns;
            return {
              ...x,
              enabled,
              ...(resetRunCount ? { runCount: 0 } : {}),
            };
          }),
        })),
      recordScheduleRun: (id, ts) =>
        set((s) => ({
          schedules: s.schedules.map((x) => {
            if (x.id !== id) return x;
            // v41(2026-09-02 次数上限):递增 runCount(undefined = 0 起);
            // 达到合法 maxRuns 自动置 enabled=false —— 跑满即停,记录保留
            // 不删除(用户在 Settings 里仍可见可删)。「跑满」只由这里表达,
            // isDue 的 enabled!==true 检查天然挡住后续 fire。
            const runCount = (x.runCount ?? 0) + 1;
            const maxed =
              typeof x.maxRuns === "number" &&
              Number.isFinite(x.maxRuns) &&
              x.maxRuns >= 1 &&
              runCount >= x.maxRuns;
            return {
              ...x,
              lastRunAt: ts,
              runCount,
              ...(maxed ? { enabled: false } : {}),
            };
          }),
        })),
      advanceScheduleLastRun: (id, ts) =>
        set((s) => ({
          schedules: s.schedules.map((x) => {
            if (x.id !== id) return x;
            // 2026-09-03 review:skip / failed 专用 —— 只写 lastRunAt
            // (防 hammer),不递增 runCount、不碰 enabled;否则 maxRuns=1
            // 的任务在订阅过期期间一次没跑就被静默自动停用。
            return { ...x, lastRunAt: ts };
          }),
        })),

      addTasks: (titles, folderId) => {
        const now = Date.now();
        const items: Task[] = titles
          .map((t) => t.trim())
          .filter((t) => t.length > 0)
          .map((title) => ({
            id: crypto.randomUUID(),
            title,
            completed: false,
            createdAt: now,
            updatedAt: now,
            folderId: folderId ?? null,
          }));
        if (items.length === 0) return;
        // 防御悬空 folderId(review 2026-08-19):调用方可能拿着已删除
        // 文件夹的 id(TaskPanel 的 select 局部 state 滞后)。悬空 id 的
        // 任务在 UI(未分组谓词 !folderId 为假)与 taskChat 里都不渲染,
        // 永久不可见 —— store 层统一拦成 null,把「无悬空 folderId」
        // 变成结构不变量。
        set((s) => ({
          tasks: [
            ...s.tasks,
            ...items.map((t) => ({
              ...t,
              folderId:
                t.folderId && s.taskFolders.some((f) => f.id === t.folderId)
                  ? t.folderId
                  : null,
            })),
          ],
        }));
      },
      updateTask: (id, patch) =>
        set((s) => ({
          tasks: s.tasks.map((t) =>
            t.id === id
              ? {
                  ...t,
                  ...patch,
                  // v36 互斥兜底:任何入口把任务标成完成(含未来 LLM
                  // 经 updateTask 完成任务的路径)都必须清掉「进行中」,
                  // 与 toggleTask 的行为保持一致,防 completed∧inProgress
                  // 双 true 脏数据进入持久化。注意用 `patch.inProgress ??
                  // t.inProgress` 而非直接覆盖 —— patch 显式传的 inProgress
                  // 必须生效(review round-3 修复)。
                  inProgress: patch.completed === true ? false : patch.inProgress ?? t.inProgress,
                  updatedAt: Date.now(),
                }
              : t,
          ),
        })),
      deleteTask: (id) =>
        set((s) => ({ tasks: s.tasks.filter((t) => t.id !== id) })),
      deleteAllTasks: () => set({ tasks: [] }),
      toggleTask: (id) =>
        set((s) => ({
          tasks: s.tasks.map((t) =>
            t.id === id
              ? {
                  ...t,
                  completed: !t.completed,
                  // v36: 勾选完成时清掉「进行中」(两态互斥);取消完成不动它。
                  inProgress: t.completed ? t.inProgress : false,
                  updatedAt: Date.now(),
                }
              : t,
          ),
        })),
      // v36: 「进行中」三态的第三态。置 true 时清 completed —— 进行中的
      // 任务必然未完成,避免 UI 同时显示 ✅ 与进行中 badge。
      toggleTaskInProgress: (id) =>
        set((s) => ({
          tasks: s.tasks.map((t) =>
            t.id === id
              ? {
                  ...t,
                  inProgress: !t.inProgress,
                  completed: t.inProgress ? t.completed : false,
                  updatedAt: Date.now(),
                }
              : t,
          ),
        })),
      // v46: 归档切换 —— 只翻 archived + updatedAt;completed/inProgress
      // 与 folderId 原样保留,恢复后任务回到归档前的状态与分组。
      toggleTaskArchived: (id) =>
        set((s) => ({
          tasks: s.tasks.map((t) =>
            t.id === id
              ? { ...t, archived: !t.archived, updatedAt: Date.now() }
              : t,
          ),
        })),
      addFolder: (name) => {
        const trimmed = name.trim();
        if (!trimmed) return;
        const folder: TaskFolder = {
          id: crypto.randomUUID(),
          name: trimmed,
          createdAt: Date.now(),
          collapsed: false,
        };
        set((s) => ({ taskFolders: [...s.taskFolders, folder] }));
      },
      renameFolder: (id, name) => {
        const trimmed = name.trim();
        if (!trimmed) return;
        set((s) => ({
          taskFolders: s.taskFolders.map((f) =>
            f.id === id ? { ...f, name: trimmed } : f,
          ),
        }));
      },
      // 不级联删除:组内任务移回未分组,避免误删清单内容。
      deleteFolder: (id) =>
        set((s) => ({
          taskFolders: s.taskFolders.filter((f) => f.id !== id),
          tasks: s.tasks.map((t) =>
            t.folderId === id ? { ...t, folderId: null } : t,
          ),
        })),
      toggleFolderCollapsed: (id) =>
        set((s) => ({
          taskFolders: s.taskFolders.map((f) =>
            f.id === id ? { ...f, collapsed: !f.collapsed } : f,
          ),
        })),
      moveTaskToFolder: (taskId, folderId) =>
        // 同 addTasks 的悬空 folderId 防御:不存在的文件夹 id 置 null。
        set((s) => ({
          tasks: s.tasks.map((t) =>
            t.id === taskId
              ? {
                  ...t,
                  folderId:
                    folderId && s.taskFolders.some((f) => f.id === folderId)
                      ? folderId
                      : null,
                  updatedAt: Date.now(),
                }
              : t,
          ),
        })),
      addAgentTodo: async (input) => {
        const title = input.title.trim();
        const brief = input.brief.trim();
        // 空 title/空 brief 不入列;与旧 queue 同款「忽略 + warn」政策
        // (v2.3.4 review K)—— 静默吞掉时 LLM 侧完全无迹可查。
        if (!title || !brief) {
          console.warn("[todoList] addAgentTodo ignored: empty title/brief");
          return null;
        }
        const isRemote = Boolean(input.target.deviceId);
        return gateTodoWrite(isRemote, null, () => {
          const id = crypto.randomUUID();
          set((s) => ({
            todoList: [
              ...s.todoList,
              {
                id, title, brief,
                target: {
                  agentId: input.target.agentId,
                  ...(input.target.paneId ? { paneId: input.target.paneId } : {}),
                  ...(input.target.deviceId ? { deviceId: input.target.deviceId } : {}),
                },
                ...(input.sourcePaneId ? { sourcePaneId: input.sourcePaneId } : {}),
                ...(input.context ? { context: input.context } : {}),
                ...(input.precondition ? { precondition: input.precondition } : {}),
                ...(input.watchPaneId ? { watchPaneId: input.watchPaneId } : {}),
                state: "pending" as const,
                attempts: 0,
                everDispatched: false,
                createdAt: Date.now(),
              },
            ],
          }));
          return id;
        });
      },
      transitionAgentTodo: async (id, to, failReason, failCause, expectedWriterEpoch, remoteUpdate) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, false, () => {
        // 通用状态机原语(引擎/验收用)。注意:用户「重试」不要走这条
        // (failed → pending 虽然合法),请用 retryAgentTodo —— 它会额外
        // 清 attempts / failReason / dispatchedAt,本原语不动 attempts。
        let ok = false;
        let applied: AgentTodo | undefined;
        set((s) => ({
          todoList: s.todoList.map((t) => {
            if (t.id !== id || (isRemote && !t.target.deviceId) || !canAgentTodoTransition(t.state, to)) return t;
            if (remoteUpdate && (t.remoteTaskId ?? t.id) !== remoteUpdate.taskId) return t;
            if (remoteUpdate?.reconcileDeviceId !== undefined &&
                (t.remoteLink?.linkState !== "down" ||
                 t.remoteLink.deviceId !== remoteUpdate.reconcileDeviceId ||
                 t.target.deviceId !== remoteUpdate.reconcileDeviceId)) return t;
            ok = true;
            return applied = {
              ...t,
              state: to,
              // →failed 记原因与结构化分类;翻离 failed 一律清掉,防旧
              // 痕迹残留到下一轮(failCause 与 failReason 同口径)。
              failReason: to === "failed" ? failReason : undefined,
              failCause: to === "failed" ? failCause : undefined,
              // v53(spec §6.3):reflection 与 failReason 同口径 —— 进入
              // failed 清掉上一轮旧归因(reflect 回合随后覆写),翻离
              // failed 一并清。
              reflection: undefined,
              remoteAttempt: undefined,
              ...(to === "failed" && remoteUpdate?.reconcileDeviceId !== undefined
                ? {
                    target: { agentId: t.target.agentId, deviceId: t.target.deviceId },
                    ...(t.watchPaneId === t.target.paneId ? { watchPaneId: undefined } : {}),
                  }
                : {}),
              // 派发(pending → running)打时间戳;归位(running →
              // pending)不清 —— 重派进 running 时自然覆写。
              ...(to === "running" ? { dispatchedAt: Date.now(), everDispatched: true } : {}),
              // 2026-10-18 发版 review I1:failed/done 终态清远程链路与
              // wire id —— 否则 failed 行永远挂「重连中」且行操作被
              // linkDown 闸藏死(重试/完成都不可见);终态条目也不应再被
              // 旧轮迟到帧命中。pending/running 保留(对账窗口语义依赖)。
              ...(to === "failed" || to === "done"
                ? { remoteLink: undefined, remoteTaskId: undefined }
                : {}),
            };
          }),
        }));
        if (applied && get().todoList.find((t) => t.id === id) === applied) remoteUpdate?.onApplied?.();
        return ok;
        }, expectedWriterEpoch);
      },
      removeAgentTodo: async (id) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, undefined, () => {
          set((s) => ({
            todoList: s.todoList.filter((t) => !(t.id === id && (!isRemote || Boolean(t.target.deviceId)))),
          }));
        });
      },
      completeAgentTodo: async (id, result, remoteUpdate, expectedWriterEpoch) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, false, () => {
        let ok = false;
        let applied: AgentTodo | undefined;
        set((s) => {
          const next = s.todoList.map((t) => {
            if (t.id !== id || (isRemote && !t.target.deviceId) || !canAgentTodoTransition(t.state, "done")) return t;
            if (remoteUpdate && (t.remoteTaskId ?? t.id) !== remoteUpdate.taskId) return t;
            ok = true;
            return applied = {
              ...t,
              state: "done" as const,
              completedAt: Date.now(),
              verdictSummary: result?.verdictSummary,
              evidence: result?.evidence,
              // 翻离 running/failed 的失败痕迹(与 transitionAgentTodo
              // 同口径):done 是干净终态。
              failReason: undefined,
              failCause: undefined,
              reflection: undefined,
              remoteAttempt: undefined,
              // 2026-10-18 发版 review I1:done 终态同清远程链路与 wire
              // id(理由同 transitionAgentTodo 的终态清理)。
              remoteLink: undefined,
              remoteTaskId: undefined,
            };
          });
          if (!ok) return {};
          // DONE_MAX_ITEMS FIFO:超限移除最旧 completedAt 的 done(静默,
          // spec §3.1;显式清口是「清空已完成」)。
          // 远程完成时只统计并淘汰远程 done 条目,绝不跨界删除本机 done
          // 条目(coordination 权威下本机写严格禁入)。
          const doneCandidates = next.filter(
            (t) => t.state === "done" && (!isRemote || Boolean(t.target.deviceId)),
          );
          if (doneCandidates.length <= DONE_MAX_ITEMS) return { todoList: next };
          const overflowIds = new Set(
            doneCandidates
              .sort((a, b) => (a.completedAt ?? 0) - (b.completedAt ?? 0))
              .slice(0, doneCandidates.length - DONE_MAX_ITEMS)
              .map((t) => t.id),
          );
          return { todoList: next.filter((t) => !overflowIds.has(t.id)) };
        });
        if (applied && get().todoList.find((t) => t.id === id) === applied) remoteUpdate?.onApplied?.();
        return ok;
        }, expectedWriterEpoch);
      },
      clearDoneAgentTodos: async () =>
        gatedRemoteTodoWrite(undefined, (snapshot) => {
          const allowLegacy =
            snapshot.authority === "legacy" && snapshot.tombstone === false;
          set((s) => ({
            todoList: s.todoList.filter(
              (t) => t.state !== "done" || (!allowLegacy && !t.target.deviceId),
            ),
          }));
        }),
      retryAgentTodo: async (id, expectedWriterEpoch) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, undefined, () => {
          set((s) => ({
          todoList: s.todoList.map((t) =>
            t.id === id && (!isRemote || Boolean(t.target.deviceId)) && t.state === "failed"
              ? // attempts 清零,failReason/dispatchedAt 一并清掉(同旧
                // v2.3.4 review2-3:翻回重跑后旧痕迹会让 UI 读到上一轮尸体)。
                // v53(spec §6.3/§6.4):autoRetriedAfterReflect 单发上限
                // 重置(允许再次自动重试);reflection 刻意保留 —— 重派
                // prompt 携带归因(buildDispatchPrompt)。
                // 2026-10-16(Task 9 fix round 1):remoteLink 一并清 ——
                // 重试是「重头来过」,上一轮断线/对账标记(down)会让
                // reconciling 闸与「重连中」徽标误伤新一轮。
                // 2026-10-18 发版 review C1/I1:remoteTaskId 同清(下一轮
                // 派发新铸 wire id,重试天然通过执行端受理去重)。
                { ...t, state: "pending" as const, attempts: 0, failReason: undefined, failCause: undefined, dispatchedAt: undefined, autoRetriedAfterReflect: undefined, remoteLink: undefined, remoteTaskId: undefined, remoteAttempt: undefined }
              : t,
          ),
          }));
        }, expectedWriterEpoch);
      },
      setAgentTodoReflection: async (id, reflection) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, undefined, () => {
          set((s) => ({
            todoList: s.todoList.map((t) =>
              // 只写 failed 条目(pending/running 没有可归因的失败)。
              t.id === id && (!isRemote || Boolean(t.target.deviceId)) && t.state === "failed" ? { ...t, reflection } : t,
            ),
          }));
        });
      },
      requeueAgentTodo: async (id) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, undefined, () => {
          set((s) => ({
            todoList: s.todoList.map((t) =>
              t.id === id && (!isRemote || Boolean(t.target.deviceId)) && t.state === "running"
                ? { ...t, state: "pending" as const, attempts: t.attempts + 1, dispatchedAt: undefined, remoteAttempt: undefined }
                : t,
            ),
          }));
        });
      },
      markAgentTodoRunning: async (id, paneId, expectedWriterEpoch, expectedRemoteAttempt) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, false, () => {
        let ok = false;
        set((s) => ({
          todoList: s.todoList.map((t) => {
            if (t.id !== id || (isRemote && !t.target.deviceId) || t.state !== "pending") return t;
            if (expectedRemoteAttempt) {
              if (
                !t.target.deviceId ||
                !remoteAttemptsEqual(t.remoteAttempt, expectedRemoteAttempt) ||
                t.target.deviceId !== expectedRemoteAttempt.deviceId ||
                t.target.agentId !== expectedRemoteAttempt.agentId ||
                (t.target.paneId !== undefined && t.target.paneId !== expectedRemoteAttempt.paneId)
              ) {
                return t;
              }
            }
            ok = true;
            return {
              ...t,
              state: "running" as const,
              attempts: t.attempts + 1,
              everDispatched: true,
              dispatchedAt: Date.now(),
              remoteAttempt: undefined,
              // 2026-10-15(跨机 Task 8):paneId 可缺省(hello 清单兜底);
              // deviceId 必须随重建保留,否则远程条目一进 running 就退化成
              // 本机条目。
              target: {
                agentId: t.target.agentId,
                ...(paneId ? { paneId } : {}),
                ...(t.target.deviceId ? { deviceId: t.target.deviceId } : {}),
              },
              // 真实派发把「接管」升级为「派发」(spec §3.3):清接管标记,
              // 此后退出归位等路径恢复正常的 attempts 记账语义。
              adopted: undefined,
              adoptedFrom: undefined,
              adoptedAt: undefined,
            };
          }),
        }));
        return ok;
        }, expectedWriterEpoch);
      },
      adoptAgentTodo: async (id, paneId, source) => {
        const initial = get().todoList.find((t) => t.id === id);
        if (!initial || initial.state !== "pending" || initial.remoteAttempt !== undefined) {
          return false;
        }
        const expectedDeviceId = initial.target.deviceId;
        const expectedAgentId = initial.target.agentId;
        const expectedPaneId = initial.target.paneId;
        const isRemote = Boolean(expectedDeviceId);
        if (isRemote) {
          if (remotePaneDeviceId(paneId) !== expectedDeviceId) return false;
        } else {
          if (isRemotePaneId(paneId)) return false;
        }
        return gateTodoWrite(isRemote, false, () => {
        let ok = false;
        set((s) => ({
          todoList: s.todoList.map((t) => {
            if (
              t.id !== id ||
              t.state !== "pending" ||
              t.remoteAttempt !== undefined ||
              t.target.deviceId !== expectedDeviceId ||
              t.target.agentId !== expectedAgentId ||
              t.target.paneId !== expectedPaneId
            ) {
              return t;
            }
            ok = true;
            return {
              ...t,
              state: "running" as const,
              // 没派发就不烧次数(与 markAgentTodoRunning 的分水岭)——
              // refundAttempt 的成对记账只配 dispatch 回合。
              adopted: true,
              everDispatched: true,
              adoptedFrom: source,
              adoptedAt: Date.now(),
              // deviceId 随重建保留(2026-10-15,Task 8;同 markAgentTodoRunning)。
              target: {
                agentId: t.target.agentId,
                paneId,
                ...(t.target.deviceId ? { deviceId: t.target.deviceId } : {}),
              },
            };
          }),
        }));
        return ok;
        });
      },
      repinAgentTodoPane: async (id, paneId, expectedWriterEpoch) => {
        const isRemote = Boolean(get().todoList.find((t) => t.id === id)?.target.deviceId);
        return gateTodoWrite(isRemote, undefined, () => {
          set((s) => ({
          todoList: s.todoList.map((t) =>
            // deviceId 随重建保留(2026-10-15,Task 8)。
            t.id === id && (!isRemote || Boolean(t.target.deviceId))
              ? {
                  ...t,
                  target: {
                    agentId: t.target.agentId,
                    paneId,
                    ...(t.target.deviceId ? { deviceId: t.target.deviceId } : {}),
                  },
                }
              : t,
          ),
          }));
        }, expectedWriterEpoch);
      },
      unpinAgentTodoPane: async (paneId) => {
        // authority IPC可等待；只清事件到达时的绑定，不能摘掉新实例的晚到任务。
        const remotePane = isRemotePaneId(paneId);
        const matching = get().todoList.filter((item) =>
          item.watchPaneId === paneId ||
          (item.target.paneId === paneId && Boolean(item.target.deviceId) === remotePane),
        );
        const guardedItems = new Map(matching.map((item) => [item.id, item]));
        const scopes = new Set(matching.map((item) => Boolean(item.target.deviceId)));
        // 观察窗格和执行目标可以分属不同设备，各条目按执行目标的写权威更新。
        await Promise.all([...scopes].map((isRemote) => gateTodoWrite(isRemote, undefined, () => {
          set((s) => ({
            todoList: s.todoList.map((t) => {
              const previous = guardedItems.get(t.id);
              if (previous?.target !== t.target || Boolean(t.target.deviceId) !== isRemote) return t;
              const preserveRemoteAttribution =
                isRemote &&
                ((t.state === "failed" && t.failCause === "sensing_failed") ||
                  Boolean(t.remoteAttempt));
              const clearTarget =
                isRemote === remotePane && !preserveRemoteAttribution &&
                t.state !== "running" && t.target.paneId === paneId;
              const clearWatch = previous.watchPaneId === paneId && t.watchPaneId === paneId;
              if (!clearTarget && !clearWatch) return t;
              return {
                ...t,
                ...(clearTarget
                  ? {
                      target: {
                        agentId: t.target.agentId,
                        ...(t.target.deviceId ? { deviceId: t.target.deviceId } : {}),
                      },
                    }
                  : {}),
                ...(clearWatch ? { watchPaneId: undefined } : {}),
              };
            }),
          }));
        })));
      },
      unpinAllAgentTodoPanes: async () => {
        const targets = new Map(get().todoList.map((item) => [item.id, item.target]));
        return gatedLegacyTodoWrite(undefined, () => {
          set((s) => ({
            todoList: s.todoList.map((t) => targets.get(t.id) !== t.target ? t : ({
              ...t,
              ...(t.state !== "running"
                ? {
                    target: {
                      agentId: t.target.agentId,
                      ...(t.target.deviceId ? { deviceId: t.target.deviceId } : {}),
                    },
                  }
                : {}),
              watchPaneId: undefined,
            })),
          }));
        });
      },
      setAgentTodoRemoteAttempt: async (id, attempt, guard) =>
        gatedRemoteTodoWrite(false, () => {
          let ok = false;
          set((s) => ({
            todoList: s.todoList.map((t) => {
              if (t.id !== id || !t.target.deviceId || t.state !== "pending") return t;
              if (guard && "expectedAttempt" in guard && guard.expectedAttempt !== undefined) {
                if (!remoteAttemptsEqual(t.remoteAttempt, guard.expectedAttempt)) return t;
              }
              if (guard?.expectedTodo && !matchesRemoteDispatchSnapshot(t, guard.expectedTodo)) {
                return t;
              }
              ok = true;
              return {
                ...t,
                remoteAttempt: attempt,
              };
            }),
          }));
          return ok;
        }),
      failAgentTodoRemoteAttempt: async (id, expectedAttempt, paneId, reason) =>
        gatedRemoteTodoWrite(false, () => {
          let ok = false;
          set((s) => ({
            todoList: s.todoList.map((t) => {
              if (
                t.id !== id ||
                !t.target.deviceId ||
                t.state !== "pending" ||
                !remoteAttemptsEqual(t.remoteAttempt, expectedAttempt)
              ) {
                return t;
              }
              ok = true;
              const nextPaneId = paneId || t.target.paneId;
              return {
                ...t,
                state: "failed" as const,
                failReason: reason,
                failCause: "sensing_failed" as const,
                reflection: undefined,
                remoteAttempt: undefined,
                remoteLink: undefined,
                remoteTaskId: undefined,
                target: {
                  agentId: t.target.agentId,
                  deviceId: t.target.deviceId,
                  ...(nextPaneId ? { paneId: nextPaneId } : {}),
                },
              };
            }),
          }));
          return ok;
        }),
      patchAgentTodoList: async (updater, expectedWriterEpoch, scope = "legacy") =>
        scope === "remote"
          ? gatedRemoteTodoWrite(
              undefined,
              () => {
                set((s) => {
                  const next = updater(s.todoList);
                  const updatedRemoteById = new Map(
                    next
                      .filter((t) => Boolean(t.target.deviceId))
                      .map((t) => [t.id, t] as const),
                  );
                  return {
                    todoList: s.todoList.map((t) =>
                      t.target.deviceId ? (updatedRemoteById.get(t.id) ?? t) : t,
                    ),
                  };
                });
              },
              expectedWriterEpoch,
            )
          : gatedLegacyTodoWrite(
              undefined,
              () => {
                set((s) => ({ todoList: updater(s.todoList) }));
              },
              expectedWriterEpoch,
            ),
      todoDockOpen: false,
      setTodoDockOpen: (open) => set({ todoDockOpen: open }),
      setTaskPanelOpen: (open) => set({ taskPanelOpen: open }),
      // v45: 运行中 agent 状态栏开合
      setAgentsSidebarOpen: (open) => set({ agentsSidebarOpen: open }),
      // v68: 工作区项目列表 CRUD 与折叠态
      addWorkspaceProject: (input) => {
        const name = normalizeProject(input.name);
        if (!name) return { ok: false, error: "empty_name" };
        const current = get().workspaceProjects;
        const collapsed = input.collapsed ?? false;
        const createdAt = Date.now();
        if (input.kind === "git") {
          const repoKey = input.repoKey?.trim() ?? "";
          if (!repoKey) return { ok: false, error: "missing_target" };
          if (current.some((p) => p.kind === "git" && p.repoKey === repoKey)) {
            return { ok: false, error: "duplicate" };
          }
          const repoUrl = input.repoUrl?.trim() || `https://${repoKey}`;
          const knownDirs = sanitizeKnownDirs(input.knownDirs);
          const project: WorkspaceProject = {
            id: crypto.randomUUID(),
            name,
            kind: "git",
            repoKey,
            repoUrl,
            ...(knownDirs ? { knownDirs } : {}),
            collapsed,
            createdAt,
          };
          set({ workspaceProjects: [...current, project] });
          return { ok: true, project };
        }
        const directoryPath = input.directoryPath?.trim() ?? "";
        const dirKey = normalizeWorkspaceProjectDirKey(directoryPath);
        if (!dirKey) return { ok: false, error: "missing_target" };
        if (
          current.some(
            (p) =>
              p.kind === "directory" &&
              p.directoryPath &&
              normalizeWorkspaceProjectDirKey(p.directoryPath) === dirKey,
          )
        ) {
          return { ok: false, error: "duplicate" };
        }
        const project: WorkspaceProject = {
          id: crypto.randomUUID(),
          name,
          kind: "directory",
          directoryPath,
          collapsed,
          createdAt,
        };
        set({ workspaceProjects: [...current, project] });
        return { ok: true, project };
      },
      updateWorkspaceProject: (id, patch) => {
        const current = get().workspaceProjects;
        const existing = current.find((p) => p.id === id);
        if (!existing) return { ok: false, error: "not_found" };
        const nextKind = patch.kind ?? existing.kind;
        const nextName =
          patch.name !== undefined ? normalizeProject(patch.name) : existing.name;
        if (!nextName) return { ok: false, error: "empty_name" };
        const nextCollapsed = patch.collapsed ?? existing.collapsed;
        let updated: WorkspaceProject;
        if (nextKind === "git") {
          const repoKey = (patch.repoKey ?? existing.repoKey ?? "").trim();
          if (!repoKey) return { ok: false, error: "missing_target" };
          if (current.some((p) => p.id !== id && p.kind === "git" && p.repoKey === repoKey)) {
            return { ok: false, error: "duplicate" };
          }
          const repoUrl = (patch.repoUrl ?? existing.repoUrl ?? "").trim() || `https://${repoKey}`;
          const keepKnownDirs =
            existing.kind === "git" && existing.repoKey === repoKey
              ? existing.knownDirs
              : undefined;
          updated = {
            id: existing.id,
            name: nextName,
            kind: "git",
            repoKey,
            repoUrl,
            ...(keepKnownDirs ? { knownDirs: keepKnownDirs } : {}),
            collapsed: nextCollapsed,
            createdAt: existing.createdAt,
          };
        } else {
          const directoryPath = (patch.directoryPath ?? existing.directoryPath ?? "").trim();
          const dirKey = normalizeWorkspaceProjectDirKey(directoryPath);
          if (!dirKey) return { ok: false, error: "missing_target" };
          if (
            current.some(
              (p) =>
                p.id !== id &&
                p.kind === "directory" &&
                p.directoryPath &&
                normalizeWorkspaceProjectDirKey(p.directoryPath) === dirKey,
            )
          ) {
            return { ok: false, error: "duplicate" };
          }
          updated = {
            id: existing.id,
            name: nextName,
            kind: "directory",
            directoryPath,
            collapsed: nextCollapsed,
            createdAt: existing.createdAt,
          };
        }
        set({
          workspaceProjects: current.map((p) => (p.id === id ? updated : p)),
        });
        return { ok: true, project: updated };
      },
      removeWorkspaceProject: (id) =>
        set((s) => ({
          workspaceProjects: s.workspaceProjects.filter((p) => p.id !== id),
        })),
      toggleWorkspaceProjectCollapsed: (id, collapsed) =>
        set((s) => ({
          workspaceProjects: s.workspaceProjects.map((p) =>
            p.id === id ? { ...p, collapsed: collapsed ?? !p.collapsed } : p,
          ),
        })),
      recordProjectKnownDir: (projectId, dirPath, options) =>
        set((s) => {
          const trimmed = dirPath.trim();
          const key = normalizeWorkspaceProjectDirKey(trimmed);
          if (!key) return s;
          const moveToFront = options?.moveToFront ?? true;
          let changed = false;
          const nextProjects = s.workspaceProjects.map((p) => {
            if (p.id !== projectId || p.kind !== "git") return p;
            const prev = p.knownDirs ?? [];
            const alreadyIdx = prev.findIndex(
              (d) => normalizeWorkspaceProjectDirKey(d) === key,
            );
            if (alreadyIdx === 0 || (alreadyIdx > 0 && !moveToFront)) {
              return p;
            }
            const filtered = prev.filter((d) => normalizeWorkspaceProjectDirKey(d) !== key);
            const nextDirs = [trimmed, ...filtered].slice(0, WORKSPACE_PROJECT_KNOWN_DIRS_CAP);
            changed = true;
            return { ...p, knownDirs: nextDirs };
          });
          return changed ? { workspaceProjects: nextProjects } : s;
        }),
      syncProjectKnownDirs: (updates) =>
        set((s) => {
          if (updates.length === 0) return s;
          const byId = new Map<string, readonly string[]>();
          for (const u of updates) {
            if (u.projectId && u.activeDirs.length > 0) {
              byId.set(u.projectId, u.activeDirs);
            }
          }
          if (byId.size === 0) return s;
          let changed = false;
          const nextProjects = s.workspaceProjects.map((p) => {
            if (p.kind !== "git") return p;
            const activeDirs = byId.get(p.id);
            if (!activeDirs) return p;
            const nextDirs = computeStableKnownDirs(p.knownDirs ?? [], activeDirs);
            if (!nextDirs) return p;
            changed = true;
            return { ...p, knownDirs: nextDirs };
          });
          return changed ? { workspaceProjects: nextProjects } : s;
        }),
      toggleAutoProjectCollapsed: (groupKey, collapsed) =>
        set((s) => {
          const key = groupKey.trim();
          if (!key) return s;
          const nextVal = collapsed ?? !s.autoProjectCollapsed[key];
          const entries = Object.entries(s.autoProjectCollapsed).filter(([k]) => k !== key);
          entries.push([key, nextVal]);
          const bounded =
            entries.length > AUTO_PROJECT_COLLAPSED_CAP
              ? entries.slice(entries.length - AUTO_PROJECT_COLLAPSED_CAP)
              : entries;
          return { autoProjectCollapsed: Object.fromEntries(bounded) };
        }),

      // v21: layout / focus mode
      viewMode: "split",
      setViewMode: (m) => set({ viewMode: m }),
      lastActivePane: "chat",
      setLastActivePane: (p) => set({ lastActivePane: p }),

      // v22: multi-tab terminal (round-75)
      // tabs[] is initialised empty; migrate body fills it for version-bump
      // upgrades, and App.tsx boot self-heal creates one when rehydrated
      // state still has zero tabs (true fresh install never runs migrate —
      // zustand skips it when there's no persisted payload).
      // sessionId is runtime-only.
      terminal: { tabs: [], activeTabId: "" },
      setTerminalTabs: (tabs) =>
        set((s) => ({
          // closePaneCore(让给 sibling)/ splitPane 直接写 activePaneId,
          // 同一条不变量在这里兜住。
          shell: shellWithActiveCwd(s.shell, activePaneCwd(tabs, s.terminal.activeTabId)),
          terminal: { ...s.terminal, tabs },
        })),
      setActiveTabId: (id) =>
        set((s) => ({
          shell: shellWithActiveCwd(s.shell, activePaneCwd(s.terminal.tabs, id)),
          terminal: { ...s.terminal, activeTabId: id },
        })),
      renameTab: (tabId, title) =>
        set((s) => ({
          terminal: {
            ...s.terminal,
            tabs: s.terminal.tabs.map((t) => {
              if (t.id !== tabId) return t;
              // F12(2026-09-02 review):64 字符截断双保险 —— TabStrip
              // rename input 有 maxLength={64},这里挡直接调 store 的
              // 路径(超长标题撑爆 tab strip 布局)。R2-G3:截断走
              // normalizeCustomTitle(code point 安全,不切孤代理)。
              const trimmed = normalizeCustomTitle(title);
              if (!trimmed) {
                // 空串 = 清除自定义名(回落 pane 标题);整块删字段,
                // 不留 customTitle: ""(有效名判定与持久化都更干净)。
                const { customTitle: _dropped, ...rest } = t;
                return rest;
              }
              return { ...t, customTitle: trimmed };
            }),
          },
        })),
      // v51:项目标签下沉 pane 级 —— 与 renameTab 同构:归一化后非空写
      // project,空串/空白整块删字段(不留 project: "")。
      setPaneProject: (paneId, project) =>
        set((s) => ({
          terminal: {
            ...s.terminal,
            tabs: s.terminal.tabs.map((t) => {
              const pane = t.panes[paneId];
              if (!pane) return t;
              const trimmed = normalizeProject(project ?? "");
              const nextPane = trimmed
                ? { ...pane, project: trimmed }
                : (() => {
                    const { project: _dropped, ...rest } = pane;
                    return rest;
                  })();
              return { ...t, panes: { ...t.panes, [paneId]: nextPane } };
            }),
          },
        })),
      setPaneLastAgentId: (paneId, agentId) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.panes[paneId] !== undefined);
          if (idx === -1) return s;
          const tab = s.terminal.tabs[idx]!;
          const pane = tab.panes[paneId]!;
          if ((pane.lastAgentId ?? "") === agentId) return s;
          const newTabs = [...s.terminal.tabs];
          newTabs[idx] = {
            ...tab,
            panes: { ...tab.panes, [paneId]: { ...pane, lastAgentId: agentId } },
          };
          return { terminal: { ...s.terminal, tabs: newTabs } };
        }),
      // round-99 (D1 follow-up): Terminal.tsx mount effect calls this
      // after createShellSession returns with the measured cols/rows.
      // Flips the pane from status="pending" (added by createTab) to
      // status="alive" with the new sessionId. Idempotent — a second
      // call with the same sessionId is a no-op.
      //
      // round-131 (2026-07-20, review F3 — document-only): shellAlive=true
      // 在这里无条件翻。round-130 prewarm 之后,隐藏 tab 的 D1 也会走
      // 到这里 —— 已知放大:active pane EOF(shellAlive=false)后,后台
      // prewarm 完成会把 shellAlive 刷回 true,用户盯着 dead pane 时
      // Composer 却是可用的(wrong-true 方向,影响轻微:Chat 走独立
      // subprocess 仍可用,dead pane 有 reconnect 按钮)。刻意不修成
      // "仅 active pane 才翻":那会把用户推进 R4-C 的 wrong-false 方向
      // (切到 prewarm 好的 alive pane,shellAlive 却卡 false,Composer
      // 全局禁用 —— 严格更糟)。正确的全修需要 activation 时 derive
      // shellAlive,但那只 false→true 转换会触发 Terminal.tsx 的
      // prevAliveRef wipe effect(清全部已 mount xterm),必须先给该
      // effect 加 active-tab 守卫 —— 单列 follow-up,需要真机验证。
      // (注:"active EOF → 切到已 alive 的 pane,shellAlive 不恢复"
      // 在 master 上 pre-round-130 就存在,prewarm 只是提高命中频率。)
      //
      // 2026-08-20 (C2 review):上述 follow-up 已以另一种方式落地 ——
      // Terminal.tsx 的 wipe effect 不再监听全局 shellAlive false→true,
      // 改为按本 pane 的 sessionId 前后对比(sessionId 被替换才 wipe 本
      // pane),天然具备 active-pane 级守卫:prewarm 翻 shellAlive 不再
      // 清其它 tab 的显示层 scrollback。derive-on-activation 的
      // wrong-false 修复仍按 round-131 注释保持不做的决定。
      //
      // v31: 按 paneId 寻址(内部遍历 tabs 找 pane)。
      setPaneSessionId: (paneId, sessionId) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.panes[paneId] !== undefined);
          if (idx === -1) return s;
          const tab = s.terminal.tabs[idx]!;
          const pane = tab.panes[paneId]!;
          if (pane.sessionId === sessionId) return s;
          const newTabs = [...s.terminal.tabs];
          newTabs[idx] = {
            ...tab,
            panes: {
              ...tab.panes,
              [paneId]: { ...pane, sessionId, status: "alive" as const },
            },
          };
          return { terminal: { ...s.terminal, tabs: newTabs }, shellAlive: true };
        }),
      // v31: pane 标题(OSC 0/2 hook)。skip-no-op 同 setPaneCwdById。
      setPaneTitle: (paneId, title) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.panes[paneId] !== undefined);
          if (idx === -1) return s;
          const tab = s.terminal.tabs[idx]!;
          const pane = tab.panes[paneId]!;
          if (pane.title === title) return s;
          const newTabs = [...s.terminal.tabs];
          newTabs[idx] = { ...tab, panes: { ...tab.panes, [paneId]: { ...pane, title } } };
          return { terminal: { ...s.terminal, tabs: newTabs } };
        }),
      // v31: pane 前台进程标记(zsh preexec/precmd hook)。runtime-only。
      setPaneHasForeground: (paneId, v) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.panes[paneId] !== undefined);
          if (idx === -1) return s;
          const tab = s.terminal.tabs[idx]!;
          const pane = tab.panes[paneId]!;
          if (pane.hasForeground === v) return s;
          const newTabs = [...s.terminal.tabs];
          newTabs[idx] = {
            ...tab,
            panes: { ...tab.panes, [paneId]: { ...pane, hasForeground: v } },
          };
          return { terminal: { ...s.terminal, tabs: newTabs } };
        }),
      // v31: 切换 tab 内聚焦 pane。pane 不属于该 tab 时 no-op。
      setActivePaneId: (tabId, paneId) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.id === tabId);
          if (idx === -1) return s;
          const tab = s.terminal.tabs[idx]!;
          const pane = tab.panes[paneId];
          if (pane === undefined) return s;
          // 后台 tab 内的 pane 切换是该 tab 的私有状态,不污染 active cwd。
          const shell =
            s.terminal.activeTabId === tab.id ? shellWithActiveCwd(s.shell, pane.cwd) : s.shell;
          if (tab.activePaneId === paneId) return shell === s.shell ? s : { shell };
          const newTabs = [...s.terminal.tabs];
          newTabs[idx] = { ...tab, activePaneId: paneId };
          return { shell, terminal: { ...s.terminal, tabs: newTabs } };
        }),
      // v31: 拖动分隔条更新 split ratio。setSplitRatio 找不到 splitId
      // 时原样返回(同引用),这里据引用相等跳过 set 实现 skip-no-op。
      setSplitRatioAction: (tabId, splitId, ratio) =>
        set((s) => {
          const idx = s.terminal.tabs.findIndex((t) => t.id === tabId);
          if (idx === -1) return s;
          const tab = s.terminal.tabs[idx]!;
          const layout = setSplitRatio(tab.layout, splitId, ratio);
          if (layout === tab.layout) return s;
          const newTabs = [...s.terminal.tabs];
          newTabs[idx] = { ...tab, layout };
          return { terminal: { ...s.terminal, tabs: newTabs } };
        }),

      // round-98: terminal font size in px. Default matches the
      // pre-round-98 hardcoded value in Terminal.tsx so users who never
      // press Cmd+= get the same UI as before. setFontSize clamps to
      // [FONT_SIZE_MIN, FONT_SIZE_MAX] to keep xterm.js within its
      // working range (very small font makes the canvas unreadable;
      // very large font overflows the pane on small windows).
      fontSize: FONT_SIZE_DEFAULT,
      setFontSize: (size) => {
        // round-98 (review): NaN-poison guard. `Math.max(MIN, Math.min(MAX, NaN))`
        // returns NaN, so a corrupt localStorage `fontSize: null` (JSON.stringify
        // of NaN) or a future caller passing NaN would leave the store in a
        // broken state where the hotkey chain produces "Font: NaN" toasts
        // indefinitely. Detect NaN / non-finite and fall back to FONT_SIZE_DEFAULT
        // (same value the migrate body uses for missing / non-number inputs).
        if (!Number.isFinite(size)) {
          set({ fontSize: FONT_SIZE_DEFAULT });
          return;
        }
        const clamped = Math.max(FONT_SIZE_MIN, Math.min(FONT_SIZE_MAX, size));
        set({ fontSize: clamped });
      },

      // v20: locale 字段。undefined = LocaleProvider 需要 boot 检测系统 locale;
      // 用户在 Settings 选过语言后变为 "zh-CN" | "en",持久化进 localStorage。
      locale: undefined,
      setLocale: (l) => set({ locale: l }),

      envCache: null,
      setEnvCache: (c) => set({ envCache: c }),
      clearEnvCache: () => set({ envCache: null }),

      debugCapture: false,
      setDebugCapture: (v) => set({ debugCapture: v }),

      // round-89: terminal scrollback persistence. Default true so
      // most users get the expected "my scrollback survives Cmd+Q"
      // behavior. Per-tab logs live in ~/.kaya/terminal/<tabId>.log.
      scrollbackPersistence: true,
      setScrollbackPersistence: (v) => set({ scrollbackPersistence: v }),
    }),
    {
      name: "kaya",
      // v4: llm 多了 thinking / reasoningModel,AppState 多了 shellAlive,
      //     ToolCall 多了 outputFull / outputTruncated,默认值改了 model 名
      // v5: ShellConfig 多了 cwd 字段,默认 ~/.kaya(spec A 安全护栏)
      // v6: ShellConfig 多了 terminalRetention 字段(默认 "5min"),AppState
      //     多了 setTerminalRetention 异步 mutator
      // v7: AppState 多了 scrubLevel 字段(默认 "aggressive")+ setScrubLevel mutator
      //     —— 用户在 Settings 选 secret 脱敏严格度,run_shell 输出进 LLM 前过滤
      // v8: scrubLevel 字段加入 partialize(否则用户改的 strict / balanced 在 reload 后丢回 aggressive)
      // v9: AppState 多了 abortController + setAbortController + abortRun
      //     —— chat 流式停止按钮所需,运行期唯一,不进 partialize
      //     [v13 review 清理] Rust LLM 后端接管 abort (llm_abort),
      //     AbortController 链全死代码,字段 + mutator + 测试一起删。
      // v10: AppState 多了 chatSessionId + chatSessionStartedAt + startNewChatSession
      //      —— audit trail 按 session 归档,chatSessionId 进 partialize
      // v11: ShellConfig 删 terminalRetention 字段 + AppState 删 setTerminalRetention mutator
      //      —— v7 之后 getTerminalRecentForInjection 恒返 disabled,这条链全死代码;
      //      Settings 下拉 / Tauri wrapper / Rust CleanedHistory 全部同步清理。
      //      顺带 drop shell.mode(同期 LineGuard 删 shell 一起下,死字段不删会
      //      永久污染 localStorage)
      // v12: AppState 多了 debugCapture: boolean + setDebugCapture mutator
      //      —— 调试抓取开关,Settings → Debug tab 用。进 partialize(否则 reload 后
      //      toggle 复位 false,v8 scrubLevel 教训)。SettingsDebug tab 整体由
      //      import.meta.env.DEV 守卫,生产 build 看不到入口;但 store 字段保留,
      //      避免 reload 之间反复重置。
      // v13: defaultLLM.reasoningModel 从 "deepseek-reasoner" 改为
      //      "deepseek-v4-flash" —— 用户 2026-06-17 决定的默认切换。
      //      migrate 同步把"老默认 = deepseek-reasoner"覆盖到新默认(用户
      //      没主动在 Settings 改过才覆盖;但 llm.reasoningModel 进了
      //      partialize,只能从持久化值判断 —— 唯一一种合理 heuristic:
      //      持久化值 = "deepseek-reasoner"(老默认) → 改成新默认;
      //      持久化值是其他字符串(用户主动改过)→ 保留)。
      // v14: messages + currentConversationId 进 partialize
      //      —— session 跨 reload 端到端恢复(UI messages + Rust conv
      //      上下文 + audit session id 三个真相自洽)。
      //      同步 drop orphan chatSessionId(v13 持久化过 chatSessionId
      //      但 messages 字段不存在,默认空,这种"幽灵 session"会让
      //      升级用户在 audit 里看到 4 天前的 session 仍持续收新事件)。
      //      messages 经 sanitizeForPersist 处理:strip reasoning / outputFull,
      //      output > 30KB 截断。详细见 messagesPersist.ts + spec §3.1。
      // v15: **前端 store 的 `Message`**(本文件 interface Message) + `UserInputEvent`
      //      加 `redactions?: ScrubRedaction[]` 字段(可选)。注意:这里
      //      说的 Message 是 UI 用的 store Message,**不是** Rust 端
      //      `src-tauri/src/llm/types.rs::Message`(LLM 上下文历史,没有
      //      这些字段),也不是 `src/lib/llmTypes.ts::Message`(TS 镜像,
      //      同样没有)。旧 v14 持久化 payload 经 sanitizeForPersist 后
      //      redactions 字段为 undefined —— UI 显示 badge 走
      //      `m.redactions?.length > 0`,对 undefined 安全。migrate
      //      body 是 no-op,只 bump 版本号让 zustand 重新触发 persist
      //      hydrate。spec: 2026-06-18-user-input-truncation-and-scrub。
      // v16: **前端 store 的 `Message`** 加可选 `kind?: "warning" | "error" | "info"`
      //      字段(2026-06-18,搭配 P0 stream idle timeout + P2 UI banner)。
      //      当 Rust emit chat_finished 时 finish_reason ∈ {"tool_limit",
      //      "idle_timeout"},llmEventListener 会 pushMessage 携带
      //      `kind: "warning"` 让 UI 渲染明显的 banner(替代之前的
      //      「LLM 出错了: hit MAX_TOOL_STEPS=12」普通文本)。旧 v15
      //      持久化 payload 没 kind 字段,UI 走 undefined 默认分支
      //      (普通 markdown content)。migrate body 是 no-op,只 bump
      //      版本号让 zustand 重新触发 persist hydrate 让新字段进
      //      partialize shape。
      //
      // migrate 策略:保留旧版本的字段,只补默认(新字段)。不要 return {} ——
      // 那会清掉用户已经配好的 LLM / shell,体验极差(已踩过坑,见 2026-06-11 chat.spec.ts 回归)
      // v18: hard-overwrite scrubLevel to "aggressive" (round-54 /
      // 2026-06-25, privacy-first). Background: pre-round-54 the
      // Rust `frontend_name_to_scrub_level` default was "balanced"
      // and the unknown-string fallback was also `Balanced`. A user
      // who never opened Settings (or who had explicitly picked
      // "balanced" / "strict") would have core-secret redaction
      // silently downgraded — pre-round-54 the core-secret set
      // (AWS keys, PEM, GitHub PATs, JWT, etc.) was split across
      // "Balanced" and "Strict" levels, so a "strict" UI user
      // wouldn't get the dedicated core patterns. Round-54 lifted
      // all of them to Tier 0 (every level) and flipped the
      // default to "aggressive". This migration backfills the
      // "aggressive" value for every existing user so the new
      // privacy-first default applies retroactively. CLI users
      // are NOT affected (CLI config.toml respects explicit
      // writes — only the default value changed).
      //
      // v17: lastDismissedError 进 partialize(round-38) — tracks
      // the most recently dismissed persist-error string so the
      // boot effect in App.tsx can avoid resurrecting the banner
      // on cold start. The migrate body is a no-op (the new field
      // is optional; pre-v17 payloads default to null). The version
      // bump forces zustand to re-persist with the new shape.
      //
      // v19: add searchProviders array (Tavily integration, round-58).
      // v20: add optional locale field (zh-CN | en). Missing field on
      //      upgrade → undefined so LocaleProvider triggers detect_system_locale
      //      on next boot (graceful first-run experience for existing users).
      //      Migrate body is a no-op for state; only the version bump forces
      //      re-persist with the new shape (locale joins partialize).
      // v21: viewMode + lastActivePane 两个字段进 partialize
      //      —— 3 态布局切换 (split / chat-focused / terminal-focused),
      //      当前入口为顶栏三态直达 / ⌘⇧F / 综合菜单「聚焦」。
      //      lastActivePane 持久化是 reload 后折叠方向仍正确的 UX 保险。
      //      migrate body 是 no-op(只 bump 版本号让 zustand 重新
      //      触发 persist hydrate),新字段默认值 (split / chat)
      //      自动套用到 v20 升级用户。
      //      spec: 2026-07-06-collapsible-panes-design.md
      // v22: shell.sessionId 替换为 terminal.tabs[] + terminal.activeTabId。
      //      每个 Tab 有独立的 PTY session, sessionId 在运行时分配,不持久化。
      //      migrate: 若 persisted shell.sessionId 非空,包装为第一个 Tab;
      //      若为空(新安装),创建一个 Tab。旧的 shell.sessionId 从 shape 中删除。
      //      spec: 2026-07-06-multi-tab-terminal-design.md
      //
      // v25 (round-91): 持久化 terminal.tabs[].status(round-91 Frontend
      // H2 fix),让 reload 后 dead tab 仍然是 dead(之前 v24
      // partialize strip 掉 status,reload 后所有 tab 变回 alive,
      // xterm 重新跑 zsh init,UX 变差)。version 25 migration
      // 主要是 forward-compatible:新 partialize 会写 status,旧
      // persisted 状态没 status 字段,migrate body 给 pre-v25 tabs
      // 补 'alive'(老 user 升级不会突然看到一堆 dead tab)。CLI
      // users 走 config.toml,不走这条 migration。
      //
      // v26 (round-98): terminal font size (Cmd+= / Cmd+- / Cmd+0
      // hotkey). Pre-v26 users have no persisted fontSize — migrate
      // body defaults to FONT_SIZE_DEFAULT (12.5) so they get the
      // pre-round-98 hardcoded value. No out-of-range clamp needed
      // here because the only way to set fontSize is via setFontSize
      // which already clamps [MIN, MAX].
      // v29 (2026-08-09): lastUpdateCheckAt 进 partialize(更新检测 24h
      // 节流,跨重启生效)。migrate body 无需改动 —— 新字段在
      // PersistedAppState 是 optional,旧 payload 缺它时 zustand merge
      // 保留初始值 null(= 从未检查,下次启动立即检查一次)。
      // v30 (2026-08-10 安全审查 Task 4): partialize 剔除 llm.apiKey /
      // searchProviders[].apiKey(持久化位置 localStorage → OS keychain,
      // 见 src/lib/secrets.ts)。migrate body 无需改动 —— 旧 payload 的
      // 明文 apiKey 仍经 spread 进内存,由 initSecretsFromKeychain()
      // 一次性迁进 keychain 后清内存;version bump 强制 zustand 用新
      // partialize 重写 localStorage(scrub)。
      // v31 (2026-08-11 tab 内多窗格分屏): TerminalTab 新 shape ——
      // title/cwd/sessionId/hasForeground/status 下沉到 pane;tab 只剩
      // { id, layout, panes, activePaneId, createdAt }。migrate 把旧
      // tab 包成单 pane tab(tab.id === pane.id,layout 单子叶);
      // dead→dead、其余→pending 的归一化语义逐字沿用 v27(round-100)。
      // spec: docs/superpowers/specs/2026-08-11-terminal-panes-design.md
      // v32 (2026-08-13 任务清单): 新增 tasks: Task[] 持久化字段。
      // migrate body 补 []（旧 payload 缺字段）；partialize 加入 tasks；
      // 运行时字段 taskPanelOpen 不持久化。
      // v33 (2026-08-17 coding 模式): 新增 codingMode 持久化字段,缺省 false。
      // v34 (2026-08-19 merge 冲突并号): migrate 校验 terminal.activeTabId 成员资格
      // —— closeTab 路径先写 tabs 再写 activeTabId, 两次 persist 写之间
      // 进程被 kill → 盘上 activeTabId 悬空 → boot 后无 active tab →
      // D1 全部 fit-bail(display:none 量到 0×0) → shellAlive 恒 false、
      // Settings 重连报 "no pane to reconnect"。悬空时回退 tabs[0].id。
      // 用户报告: 「一直无法连接 shell, 重连失败: no pane to reconnect」。
      // (注: master #21 与本分支各自独立占用过 v33,merge 时并号为 v34,
      // 两个 v33 都未发布,迁移幂等,无线上 payload 兼容问题)
      // v35 (2026-08-19 任务文件夹): 新增 taskFolders: TaskFolder[] 持久化
      // 字段(折叠状态跨会话保留);Task 增加可选 folderId,旧条目无该字段
      // 天然视为未分组,不需要迁移 tasks 本体。
      // v36 (2026-08-20 任务「进行中」状态): Task 增加可选 inProgress
      // (item-level optional,同 v35 folderId 先例 —— 旧条目无该字段天然
      // 视为 false,migrate body 无需改动);version bump 强制 zustand 用
      // 新 partialize 重写 localStorage。
      // v37 (2026-08-21 IM channel): 新增渠道配置五件套(channelEnabled /
      // channelKind / channelAppId / channelBotId / channelAllowlist),
      // migrate body 逐字段补默认值;secret 不进 store,走 OS keychain
      // (src/lib/secrets.ts SECRET_KEY_CHANNEL_*)。
      // v38 (2026-08-22 飞书镜像): 新增 channelMirrorEnabled(桌面聊天 →
      // 飞书镜像开关,opt-in 默认 false),migrate body 补默认值。
      // v39 (2026-08-29 模型一级公民): 新增 modelProfiles + activeModelId,
      // 从迁移后的 llm 派生(byok 痕迹 → byok profile;yunhou 但有痕迹 →
      // byok 备用条目);已有列表(降版再升版残留)原样保留并做防御修复。
      // v40 (2026-09-02 tab 重命名 + 定时任务): 新增 schedules 持久化字段
      // (migrate body 补 []);TerminalTab 增 item-level 可选 customTitle
      // (旧条目天然缺省,同 v35 folderId / v36 inProgress 先例,不加迁移行)。
      // v41 (2026-09-02 定时任务次数上限 + schedule_manage 授权卡片):
      // ScheduledTask 增 item-level 可选 maxRuns / runCount(旧条目天然
      // 缺省,同上先例,不加迁移行);Message 增可选 scheduleRequest
      // (会话内消息卡片字段,messages 条目级可选,同样天然缺省)。
      // v42 (2026-09-04 使用情况统计): 新增 analyticsEnabled 心跳上报
      // 开关,默认开(隐私路线 A),migrate body 补默认 true(用
      // `!== false` 保留用户显式关闭,与 channelEnabled 的 `=== true`
      // 默认关模式相反);进 partialize。
      // v43 (2026-09-10 统一模型库): modelProfiles 从持久化字段降级为
      // **运行时镜像**(单一事实源 = ~/.kaya/model-library.json),partialize
      // 不再写它;新增 legacyChatProfiles 作为上推重试来源(只装 byok 子集,
      // 未同步时才落盘)与 modelLibrarySynced 一次性上推旗标(旧 payload 缺
      // 字段 → false)。v42 及更早的 payload 在这里把 byok profile 抄进
      // legacyChatProfiles,boot 时 migrateChatProfilesToLibrary() 取走逐条
      // 上推(幂等,靠旗标)。
      // v44 (2026-09-14 上游拒绝自愈): Message 增 item-level 可选 `action`
      // (旧条目天然缺省,同 v35 folderId / v36 inProgress / v40 customTitle
      // 先例,不加迁移行)。
      // v45 (2026-09-14 运行中 agent 状态栏): 新增 agentsSidebarOpen 持久化
      // 字段(侧栏开合跨会话记住),缺省 false,migrate 补 `?? false`;
      // 进 partialize。
      // v46 (2026-09-19 项目标签 + 任务归档): TerminalTab 增 item-level
      // 可选 project、Task 增 item-level 可选 archived —— 两个都是
      // item-level 可选字段(旧条目天然缺省,同 v35 folderId /
      // v36 inProgress / v40 customTitle 先例),共用本次 bump,
      // migrate 无需迁移本体。
      // v47(2026-09-19 任务队列):新增顶层 taskQueue slice,旧 payload
      // 缺省,迁移行在返回对象里(`?? []`,同 v45 agentsSidebarOpen 先例)。
      // v48(2026-09-19 状态栏持久显示):agentsSidebarOpen 语义翻转为
      // 默认显示,迁移一律置 true(详见返回对象里的迁移行注释)。
      // v49(2026-09-21 全局 Todo):tasks / taskQueue / taskFolders 三 key
      // 合一为 todos —— 合并迁移(仅开发机停留,未发布)。
      // v50(2026-09-21 跨 Agent ToDoList 重设计):v49 的 todos 拆回
      // tasks/taskFolders(还原 v48 形状)+ todoList(跨 Agent 可执行
      // 条目)—— 三源迁移在返回对象前的 migrated* 计算里:v48 及更早的
      // taskQueue 映射进 todoList,v49 的 todos 按 target 有无拆分,
      // v50+ passthrough;旧 key(taskQueue/todos)不落回(返回对象
      // 逐字段显式构造,天然不带)。
      // v51(2026-09-21 项目标签下沉 pane 级):TerminalTab.project →
      // TerminalPane.project(同 tab 双窗格必须能各自命名)。item-level
      // 可选字段,无迁移本体;v31+ tab 重建分支负责:v46-50 的 tab 级
      // project 摊开写进每个尚无 project 的 pane,pane 级 project 经
      // revivePane 带回(均过 normalizeProject)。
      // v52(2026-09-22 快速决策层):llm 子对象新增 decisionEnabled
      // (Settings 全局开关,默认 true)。旧 payload 缺省,迁移行在
      // 返回对象的 llm 重建处(`?? true`,同 v45 agentsSidebarOpen
      // 的 `?? false` 先例,注意默认方向相反)。
      // v53(2026-09-25 总指挥角色):新增顶层 commanderConfirmMode
      // ("ask"|"auto",默认 "ask"),迁移行在返回对象里(`?? "ask"`,
      // 同 v45 agentsSidebarOpen 先例);AgentTodo 增 item-level 可选
      // reflection / autoRetriedAfterReflect(旧条目天然缺省,同
      // v35 folderId 先例,无迁移行)。
      // v54(2026-09-28 内置模型选择器):新增顶层 builtinChatModel
      // (模型 id,"" = 跟随默认),迁移行在返回对象里(`?? ""`,
      // 同 v53 commanderConfirmMode 先例)。
      // v57(2026-10-04 Chat 使用技巧):新增顶层 tips* 四字段
      // (开关 / 展示计数 / 当前条目 / 轮换时间戳),迁移行在返回
      // 对象里(`?? 默认值`)。
      // v58(2026-10-10 任务队列感知底座):todoList 支持第四态 done
      // (completedAt/verdictSummary/evidence)与 failed 的 failCause ——
      // 均为 item-level 可选字段,旧条目天然缺省,无迁移行;done 条目不
      // 进 LLM 快照(queueSnapshotItems 过滤)。v48/v49 历史链
      // (mapV48QueuedToAgentTodo / mapV49TodoToAgentTodo)维持丢弃旧
      // done 不动(历史数据不 resurrect,spec §7)。
      // v59(2026-10-16 跨机协同 Task 9 断线语义):AgentTodo 增 item-level
      // 可选 remoteLink({ deviceId, linkState, downSince? })—— 旧条目
      // 天然缺省,无迁移行(同 v35 folderId 先例);bump 只为让新字段
      // 随 partialize 落盘。
      // v60(2026-10-18 发版 review C1/I1):AgentTodo 增 item-level 可选
      // remoteTaskId(本轮远程派发 wire task_id;旧条目天然缺省回落条目
      // id);migrate 顺带清存量 failed/done 条目上可能残留的 remoteLink
      // (终态不挂「重连中」、不锁行操作;新代码在转终态时即清)。
      // v61(2026-10-20 跨机对话回执丢失修复):AppState 增顶层切片
      // peerHostRequests(跨机在途请求台账)—— 旧实现把台账放在
      // peerHostChat.ts 的模块级 Map,HMR 重求值 / 页面重载即清空,
      // 对端回执回来查不到条目被静默丢弃,占位消息永远停在「等待回复…」。
      // 搬进 store 后随 localStorage 落盘,rehydrate 即恢复;旧 payload
      // 缺该字段,migrate 补空对象(见下方迁移行)。
      // v62(2026-10-21 通用 Agent 配置优化):AppState 增布尔字段
      // configOptimizePromptDismissed(「装完 agent 要不要分析配置?」引导
      // 的一次性关闭位)—— 旧 payload 缺该字段,migrate 补 false。
      // v63(2026-10-22 配置优化内联进设置页):Message 增 item-level 可选
      // hiddenInChat(设置页 inline 回合的消息不进 Chat 屏)与
      // ConfigOptimizeProposal.origin(提案来源入口 = "settings")——
      // 均为条目级可选字段,旧条目天然缺省,**无迁移行**(同 v35
      // folderId / v44 action 先例)。已持久化的 item-level 字段由
      // messages 迁移路径的 sanitizeForPersist 全字段透传带回(它只剥
      // images / reasoning / retryText / outputFull,不碰这两个字段),
      // 无需额外处理;configOptimizeInline 是运行时态(不进 partialize),
      // 不迁移。
      // 精确恢复锚是Message可选元数据：旧条目缺省不猜配；migrate的
      // sanitizeForPersist与同版本merge保留它，不新增顶层持久切片。
      // v65(2026-11-08 Agent 恢复):TerminalPane 增 lastAgentId,只记录
      // 最近观察到的本机 Agent 类型;migrate 与同版本 merge 均校验 id 形状。
      // v66(2026-11-03 协调权威迁移):AgentTodo 增 item-level 可选
      // everDispatched。新条目明确 false，派发/接管后永久 true；历史条目
      // 缺省表示未知，迁移按可能已投递处理，retry 不清执行史。
      // v67(2026-11-26 预发布更新通道):新增顶层 updateChannel 持久化字段
      // (stable | beta | alpha,默认 stable);缺失或非法旧值在 migrate 与同版本
      // merge 中一律回退 "stable"。updateInfo 仍为运行时字段,不进 partialize。
      // v68(2026-11-30 项目维度 Agent 列表):新增顶层 workspaceProjects 与
      // autoProjectCollapsed 持久化字段;旧 payload 缺省补 [] / {},migrate 与
      // 同版本 merge 均做形状清洗与容量裁剪(并兼容历史双 v67 schema)。
      // v69(2026-12-01):Codex Chat 运行时总开关语义翻转为默认开启(同 v48 先例),
      // pre-v69 升级统一置 true 且不从 pre-v67 或旧关闭态复活残留 codex 会话;
      // v69+ 显式关闭持久保留 false,缺省补 true,非布尔脏值 fail-closed 为 false。
      // 同版本 merge 均做形状清洗与容量裁剪。
      // v69(2026-11-30 单脑 + 远程节点 v2):移除废弃的 peerHostRequests 台账切片。
      // v70：合并两种 v69 的 schema，显式保留已配置的 Codex 开关和偏好。
      // v71：丢弃旧记忆偏好，不向系统 Codex 导入 localStorage 配置。
      // v72：待首发的线程绑定随会话持久化，旧版本没有精确恢复意图。
      version: 72,
      migrate: (persistedState, version): PersistedAppState => {
        const p = (persistedState ?? {}) as Partial<AppState>;
        // v41(2026-09-02):schedules 条目新增 maxRuns / runCount 可选字段,
        // Message 新增可选 scheduleRequest —— 均为条目级可选,旧条目天然
        // 缺省(同 v35 folderId / v36 inProgress / v40 customTitle 先例),
        // 故无对应迁移行;同版本 rehydrate 混入的脏 maxRuns 由 isDue
        // fail-closed 兜底(schedules.ts R5-K1 同款)。
        // v44(2026-09-14):Message 新增可选 action —— 条目级可选,同上
        // 先例,无迁移行。
        // v45(2026-09-14):agentsSidebarOpen 顶层新字段,旧 payload 缺省,
        // 迁移行在返回对象里(`?? false`)。
        // v47(2026-09-19 任务队列):新增顶层 taskQueue slice,旧 payload
        // 缺省,迁移行在返回对象里(`?? []`,同 v45 先例)。
        // v46(2026-09-19):TerminalTab 增可选 project、Task 增可选
        // archived —— 均为条目级可选,旧条目天然缺省(同 v35 folderId /
        // v36 inProgress / v40 customTitle 先例),无迁移行;但 v31+ tab
        // 重建分支必须把已持久化的 project 带回(同 customTitle)。
        // 显式 drop pendingMarkers —— zustand 默认 shallow merge 会保留旧字段
        // v50(2026-09-21 跨 Agent ToDoList 重设计):任务相关五 key 一并
        // 显式摘出 —— 下方返回对象有 `...rest` 回铺,不摘出来旧 key
        // (taskQueue/todos)会原样带回新 payload;tasks/taskFolders/
        // todoList 由下方 migrated* 三源迁移显式产出。
        // v67(2026-11-28 双运行时 Chat):pendingHandoffSummary / pendingCodexConvReset
        // 均为运行时态,显式摘出以防篡改 payload 经 `...rest` 回铺进 state。
        const { pendingMarkers: _drop, tasks: _legacyTasks, taskQueue: _legacyQueue, taskFolders: _legacyFolders, todos: _legacyTodos, todoList: _legacyTodoList, memoryReviewBadge: _dropReviewBadge, memoryBootConsolidate: _dropBootConsolidate, pendingHandoffSummary: _dropPendingHandoffSummary, pendingHandoffId: _dropPendingHandoffId, pendingCodexConvReset: _dropPendingCodexConvReset, codexTurnPhase: _dropCodexTurnPhase, codexRuntimeStatus: _dropCodexRuntimeStatus, codexPermissionMode: _dropCodexPermissionMode, codexCollaborationMode: _dropCodexCollaborationMode, codexReasoningEffort: _dropCodexReasoningEffort, codexAllowExternalEcosystem: _dropCodexAllowExternalEcosystem, peerHostRequests: _dropPeerHostRequests, ...rest } = p as Partial<AppState> & { pendingMarkers?: unknown; tasks?: unknown; taskQueue?: unknown; taskFolders?: unknown; todos?: unknown; todoList?: unknown; memoryReviewBadge?: unknown; memoryBootConsolidate?: unknown; pendingHandoffSummary?: unknown; pendingCodexConvReset?: unknown; peerHostRequests?: unknown };
        const pendingPeerHostIds = collectUnfinalizedPeerHostMessageIds(
          _dropPeerHostRequests,
        );
        // v11 同批下掉 shell.terminalRetention + shell.mode(LineGuard 同期删 shell 一起下)
        // —— destructure 跟上面 pendingMarkers 走同一种 pattern,不用 `delete` 改输入
        const { terminalRetention: _tr, mode: _mode, ...cleanShell } = (rest.shell ?? {}) as Partial<AppState["shell"]> & { terminalRetention?: unknown; mode?: unknown };
        const persistedShell = cleanShell as Partial<AppState["shell"]>;
        const persistedLLM = (rest.llm ?? {}) as Partial<AppState["llm"]>;
        // v13: 持久化的 reasoningModel 是老默认("deepseek-reasoner") → 覆盖成新默认。
        // 关键 invariant:只覆盖"老默认"这个特定字符串,不能粗暴地
        // `persistedLLM.reasoningModel ?? defaultLLM.reasoningModel` —— 那会
        // 把用户主动在 Settings 改过的任何值(比如 o1-mini)擦回新默认。
        // 旧默认 = "deepseek-reasoner" 是 v13 之前的全局唯一出厂值,所以这个
        // 字符串本身就是"老用户没主动改过"的可靠信号。
        const migratedReasoningModel =
          persistedLLM.reasoningModel === "deepseek-reasoner"
            ? defaultLLM.reasoningModel
            : persistedLLM.reasoningModel ?? defaultLLM.reasoningModel;

        // v28 provider 迁移纯函数:老值 "openai-compatible"(v1–v27 恒值)
        // 按配置痕迹重判(全默认 → yunhou 开箱即用);"yunhou" 保留;
        // 异常历史值 clamp 到 union(有痕迹 → openai-compatible)。
        //
        // ⚠️ 版本门控(review round-1):启发式重判只针对 v27 及以前的
        // payload —— v28 起 provider 就是用户权威选择(用户可能在
        // Settings 显式选「自备 API Key」但留全默认配置,这是合法组合)。
        // 没有门控的话,未来任何 version bump(v29+)都会重跑启发式,
        // 把这类用户的显式选择静默翻回 yunhou。
        function migrateProvider(
          persisted: string | undefined,
          hasCustom: boolean,
          fromVersion: number,
        ): "yunhou" | "openai-compatible" {
          if (fromVersion >= 28) {
            // v28+ payload:保留用户选择;字段缺失/异常(损坏)回落到
            // 出厂默认 yunhou(与新装一致)。
            return persisted === "openai-compatible" ? "openai-compatible" : "yunhou";
          }
          if (persisted === "openai-compatible") {
            return hasCustom ? "openai-compatible" : "yunhou";
          }
          if (persisted === "yunhou") {
            return "yunhou";
          }
          return hasCustom ? "openai-compatible" : "yunhou";
        }
        // v14: drop orphan chatSessionId(v13 用户有 chatSessionId 但没 messages)。
        // 真实"幽灵 session"—— 升级后让 App.tsx 走 startNewChatSession
        // 开新 session,audit id 切到新值,旧 session 留磁盘可 evaluate。
        const persistedMessages = (rest as Partial<AppState>).messages ?? [];
        const hasRealMessages = persistedMessages.length > 0;
        const persistedChatSessionId = (rest as Partial<AppState>).chatSessionId;
        const dropOrphan =
          !!persistedChatSessionId && !hasRealMessages;
        // v28: provider 字段自 v1 起就是 "openai-compatible" 单 literal,
        // 且 partialize 全量序列化 llm —— 真实老 payload 恒含该值,不能
        // 用「字段缺失」判断。按「已配置痕迹」回填:apiKey 非空 /
        // baseUrl 非默认 / model 非「已知出厂默认」说明用户自备过 key,
        // 保持 openai-compatible;全默认(没配置过)→ 内置 yunhou,
        // 让老用户也获得开箱即用能力。
        //
        // ⚠️ model/reasoningModel 判据必须用「出厂默认集合」而非
        // 「≠ 当前默认」:2026-06-10 之前出厂默认 model 是
        // "deepseek-chat"(2026-06-10-shell-recovery-and-ux-overhaul-design
        // 切到 deepseek-v4-flash),reasoningModel 出厂默认曾为
        // "deepseek-reasoner"(v13 migrate 改写)。这批老用户 payload 是
        // model="deepseek-chat" / reasoningModel="deepseek-reasoner"——
        // 用 ≠ 判断会误判为自定义配置,空 key 老用户继续 401。
        // 出厂默认集合硬编码在此:未来出厂默认变更时必须同步本数组
        // (否则新默认会被误判为「用户自定义」)。
        const FACTORY_MODELS = ["deepseek-chat", "deepseek-v4-flash"];
        const FACTORY_REASONING_MODELS = ["deepseek-reasoner", "deepseek-v4-flash"];
        // baseUrl 判据是精确字符串比较(非归一化):用户手填
        // `https://api.deepseek.com`(无 /v1,Rust 侧会补)会被判为
        // 「自定义配置」保持 openai-compatible —— 方向保守(不误伤
        // 自备 key 用户),代价是这类老用户失去「开箱即用切 yunhou」
        // 的迁移福利,无功能破坏,接受。
        const hasCustomLLMConfig = !!(
          (persistedLLM.apiKey && persistedLLM.apiKey.trim() !== "") ||
          (persistedLLM.baseUrl && persistedLLM.baseUrl !== defaultLLM.baseUrl) ||
          (persistedLLM.model && !FACTORY_MODELS.includes(persistedLLM.model)) ||
          (persistedLLM.reasoningModel &&
            !FACTORY_REASONING_MODELS.includes(persistedLLM.reasoningModel))
        );
        // v39(2026-08-29 模型一级公民):新增 modelProfiles + activeModelId。
        // 已有持久化列表(正常 v39+ payload,或降版再升版残留)原样保留并做
        // 防御修复(内置补首位、active 损坏回落);否则从迁移后的 llm 派生:
        //   - provider=yunhou 且有配置痕迹 → byok 作备用条目,active 仍内置;
        //   - thinking/maxContextMessages 归属:active 是哪一个就进哪一条
        //     (yunhou → 内置条目;byok → byok 条目),另一条拿默认。
        const persistedProfiles = (rest as Partial<AppState>).modelProfiles;
        const persistedActiveId = (rest as Partial<AppState>).activeModelId;
        // v43 R11(评审修复):v43 及以后的 payload 不再持久化 modelProfiles,
        // 上推重试来源是**专用字段** legacyChatProfiles。它存在即说明
        // 「已经升过 v43」—— 那时绝不能回到「从 llm 快照派生 profile」那条
        // 路(每次 boot 都会造出一个新随机 id 的幽灵 byok 条目,并把
        // activeModelId 指过去),镜像交给 boot 的 loadModelLibraryIntoStore。
        const persistedLegacyRaw = (rest as { legacyChatProfiles?: unknown })
          .legacyChatProfiles;
        const hasLegacyField = Array.isArray(persistedLegacyRaw);
        const migratedProvider = migrateProvider(
          persistedLLM.provider,
          hasCustomLLMConfig,
          version,
        );
        let migratedProfiles: ModelProfile[];
        let migratedActiveId: string;
        // v43(2026-09-10 统一模型库):旧 payload 里内置条目的可编辑字段
        // (thinking / maxContextMessages)随 modelProfiles 一起持久化过 ——
        // 镜像不再落盘后必须单独捞出来(见下方 builtinModelSettings)。
        let persistedBuiltin: ModelProfile | null = null;
        // v43:已同步过统一库的用户,库是唯一事实源 —— 这里不再从 llm 派生
        // profile(那会造出 id 不同的幽灵条目并把 activeModelId 指向它);
        // 镜像由 boot 的 loadModelLibraryIntoStore 从库填充,activeModelId
        // 与 llm 快照原样保留。
        const librarySynced =
          (rest as Partial<AppState>).modelLibrarySynced === true;
        if (librarySynced || hasLegacyField) {
          migratedProfiles = [builtinModelProfile()];
          migratedActiveId = persistedActiveId || "builtin";
        } else if (Array.isArray(persistedProfiles) && persistedProfiles.length > 0) {
          const builtinHit = persistedProfiles.find((x) => x && x.id === "builtin");
          persistedBuiltin = builtinHit ?? null;
          const byoks = persistedProfiles.filter((x) => x && x.kind === "byok");
          migratedProfiles = [builtinHit ?? builtinModelProfile(), ...byoks];
          migratedActiveId =
            persistedActiveId &&
            migratedProfiles.some((x) => x.id === persistedActiveId)
              ? persistedActiveId
              : "builtin";
        } else {
          const llmThinking = persistedLLM.thinking ?? defaultLLM.thinking;
          const llmMaxCtx =
            persistedLLM.maxContextMessages ?? defaultLLM.maxContextMessages;
          const builtin =
            migratedProvider === "yunhou"
              ? builtinModelProfile(llmThinking, llmMaxCtx)
              : builtinModelProfile();
          if (hasCustomLLMConfig || migratedProvider === "openai-compatible") {
            const byok: ModelProfile = {
              id: genModelProfileId(),
              kind: "byok",
              name: "",
              baseUrl: persistedLLM.baseUrl ?? defaultLLM.baseUrl,
              model: persistedLLM.model ?? defaultLLM.model,
              reasoningModel: migratedReasoningModel,
              thinking: llmThinking,
              maxContextMessages: llmMaxCtx,
              // R2 评审修复(2026-08-29):只有迁移派生的 byok 才有 legacy
              // `llm_api_key` 回落资格 —— 旧单 key 正是从这份旧单例 llm
              // 配置来的,回落语义成立;新建 profile 不得回落(否则旧 key
              // 被绑到无关 endpoint)。已有持久化列表(上方 if 分支)原样
              // 保留,不补标。
              legacyKeyFallback: true,
            };
            migratedProfiles = [builtin, byok];
            migratedActiveId =
              migratedProvider === "openai-compatible" ? byok.id : "builtin";
          } else {
            migratedProfiles = [builtin];
            migratedActiveId = "builtin";
          }
        }
        // v50(2026-09-21 跨 Agent ToDoList 重设计,spec §4):任务相关
        // 三 key 的三源迁移 —— 读 p(rest 里五 key 已显式摘出)。
        //   version < 49:既有链产物 tasks/taskFolders 原样带回(旧 payload
        //     缺省 ?? []),taskQueue 映射进 todoList(done 丢弃);
        //   version === 49:todos 按 target 有无拆分 —— 无 target → tasks,
        //     有 target → todoList;folderId/taskFolders v49 已丢不可恢复,
        //     folders 回空数组,不报错;
        //   version ≥ 50:passthrough,缺字段 ?? []。
        const rawTasks = (p as { tasks?: unknown }).tasks;
        const rawTaskFolders = (p as { taskFolders?: unknown }).taskFolders;
        const rawTaskQueue = (p as { taskQueue?: unknown }).taskQueue;
        const rawTodos = (p as { todos?: unknown }).todos;
        const rawTodoList = (p as { todoList?: unknown }).todoList;
        let migratedTasks: Task[];
        let migratedTaskFolders: TaskFolder[];
        let migratedTodoList: AgentTodo[];
        if (version === 49) {
          const legacyTodos = (
            (Array.isArray(rawTodos) ? rawTodos : []) as unknown[]
          ).filter((x): x is LegacyTodo => !!x && typeof x === "object");
          migratedTasks = legacyTodos.filter((t) => !t.target).map(mapV49TodoToTask);
          migratedTaskFolders = [];
          migratedTodoList = legacyTodos.flatMap((t) => {
            const mapped = mapV49TodoToAgentTodo(t);
            return mapped ? [mapped] : [];
          });
        } else if (version >= 50) {
          migratedTasks = (Array.isArray(rawTasks) ? rawTasks : []) as Task[];
          migratedTaskFolders = (
            Array.isArray(rawTaskFolders) ? rawTaskFolders : []
          ) as TaskFolder[];
          migratedTodoList = (
            Array.isArray(rawTodoList) ? rawTodoList : []
          ) as AgentTodo[];
        } else {
          migratedTasks = (Array.isArray(rawTasks) ? rawTasks : []) as Task[];
          migratedTaskFolders = (
            Array.isArray(rawTaskFolders) ? rawTaskFolders : []
          ) as TaskFolder[];
          const legacyQueue = (
            (Array.isArray(rawTaskQueue) ? rawTaskQueue : []) as unknown[]
          ).filter((x): x is LegacyQueuedTask => !!x && typeof x === "object");
          migratedTodoList = legacyQueue.flatMap((q) => {
            const mapped = mapV48QueuedToAgentTodo(q);
            return mapped ? [mapped] : [];
          });
        }
        // v60(2026-10-18 发版 review I1):存量 failed/done 条目清掉可能
        // 残留的 remoteLink(含 linkState "down")—— 终态行操作不再被
        // linkDown 闸藏死(新代码在转终态时即清,这里是升级路径补课)。
        migratedTodoList = migratedTodoList.map((t) =>
          t.state === "failed" || t.state === "done"
            ? { ...t, remoteLink: undefined }
            : t,
        );
        return {
          ...rest,
          // llm:spread defaultLLM 兜底,确保 thinking/reasoningModel 等新字段不丢
          llm: {
            ...defaultLLM,
            ...persistedLLM,
            reasoningModel: migratedReasoningModel,
            // provider 三目抽成纯函数(migrate 可读性 + 单测可锁定):
            // 老值 "openai-compatible" 按配置痕迹重判;新值 "yunhou"
            // 保留;异常历史值 clamp 到 union。v39 起复用上方已算出的
            // migratedProvider(profile 派生也要用,避免调两次)。
            provider: migratedProvider,
            // v52(2026-09-22 快速决策层):显式迁移行(不只靠 spread
            // defaultLLM 兜底)—— 缺省补 true(默认开),显式 false
            // 保留(用户关过的开关不能被升级冲掉)。
            decisionEnabled: persistedLLM.decisionEnabled ?? true,
          } as LLMConfig,
          // v43(2026-09-10 统一模型库):modelProfiles 仍是运行时镜像,但
          // partialize 只在「尚未同步到统一库」时落盘 —— 它是上推失败后的
          // 重试来源(单一事实源是 ~/.kaya/model-library.json)。同步完成后
          // 下一次 persist 就把它从 localStorage 移除。
          modelProfiles: migratedProfiles,
          activeModelId: migratedActiveId,
          removedChatModelId: (rest as Partial<AppState>).removedChatModelId === migratedActiveId
            ? migratedActiveId
            : null,
          modelLibrarySynced: (rest as Partial<AppState>).modelLibrarySynced === true,
          // v43 R11:上推重试来源 —— 只装 byok(内置条目从不进库)。已同步
          // 或已升过 v43 时沿用/清空,首次升级时从旧 payload 的 byok 子集抄
          // 一份(modelProfiles 之后会被 boot 的库派生镜像整批换掉,抄出来的
          // 这份才是上推失败后还能重试的素材)。
          legacyChatProfiles: librarySynced
            ? []
            : hasLegacyField
              ? (persistedLegacyRaw as ModelProfile[]).filter(
                  (x) => x && x.kind === "byok",
                )
              : migratedProfiles.filter((x) => x.kind === "byok"),
          builtinModelSettings: (() => {
            const raw = (rest as { builtinModelSettings?: unknown })
              .builtinModelSettings;
            const obj = (raw && typeof raw === "object" ? raw : {}) as {
              thinking?: unknown;
              maxContextMessages?: unknown;
            };
            // 旧 payload 没有该字段:active 是内置条目时从 llm 快照带入
            // (用户上次的设置就在那里),否则取默认。
            const fromLLM = migratedActiveId === "builtin";
            const fallbackThinking = fromLLM
              ? typeof persistedLLM.thinking === "boolean"
                ? persistedLLM.thinking
                : defaultLLM.thinking
              : defaultLLM.thinking;
            const fallbackMaxCtx = fromLLM
              ? typeof persistedLLM.maxContextMessages === "number" &&
                Number.isFinite(persistedLLM.maxContextMessages)
                ? persistedLLM.maxContextMessages
                : defaultLLM.maxContextMessages
              : defaultLLM.maxContextMessages;
            return {
              // 优先旧持久化列表里的内置条目(active 不是它时也能带出设置)
              thinking:
                typeof obj.thinking === "boolean"
                  ? obj.thinking
                  : typeof persistedBuiltin?.thinking === "boolean"
                    ? persistedBuiltin.thinking
                    : fallbackThinking,
              maxContextMessages:
                typeof obj.maxContextMessages === "number" &&
                Number.isFinite(obj.maxContextMessages)
                  ? obj.maxContextMessages
                  : typeof persistedBuiltin?.maxContextMessages === "number"
                    ? persistedBuiltin.maxContextMessages
                    : fallbackMaxCtx,
            };
          })(),
          // shell:spread defaultShell 兜底,确保 shell/sessionId 等字段不丢
          shell: {
            ...defaultShell,
            ...persistedShell,
            cwd: persistedShell.cwd ?? "~/.kaya",
          } as ShellConfig,
          // v18: hard-overwrite to "aggressive" regardless of
          // prior value. Pre-v18 the `?? "aggressive"` only filled
          // the undefined case; round-54's privacy-first flip
          // requires that even a user who explicitly picked
          // "balanced" / "strict" gets upgraded. CLI users are
          // unaffected (CLI config.toml is a separate code path).
          scrubLevel: "aggressive",
          debugCapture: (rest as Partial<AppState>).debugCapture ?? false,
          scrollbackPersistence:
            (rest as Partial<AppState>).scrollbackPersistence ?? true,
          chatSessionId: dropOrphan
            ? ""
            : (rest as Partial<AppState>).chatSessionId ||
                "s_" +
                  Array.from(crypto.getRandomValues(new Uint8Array(4)))
                    .map((b) => b.toString(16).padStart(2, "0"))
                    .join(""),
          chatSessionStartedAt: dropOrphan
            ? 0
            : (rest as Partial<AppState>).chatSessionStartedAt || Date.now(),
          // v14: messages 进 partialize 持久化(经 sanitizeForPersist 走
          // partialize 那侧)。review 修复:这里对 persistedMessages 也跑
          // sanitizeForPersist —— partialize 只管写盘,rehydrate 的 migrate
          // 路径(旧 payload / 手工篡改的 localStorage)之前原样透传,超
          // 30KB 的 output 会进内存直到下一次 persist 才被裁。空数组是
          // 新装默认值。
          messages: sanitizeForPersist(
            finalizeLegacyPeerHostMessages(
              Array.isArray(persistedMessages) ? persistedMessages : [],
              pendingPeerHostIds,
              p.locale,
            ),
          ),
          // v14: currentConversationId 进 partialize —— Rust conv store
          // 也有文件持久化(commit 31a52d2),reload 后 Rust 端
          // ConversationStore::new_persistent 自动加载 c_*.json 恢复 conv。
          // 前端的 currentConversationId 跟 Rust 的 conv 是一一对应,持久化
          // 同一 id 即可让 reload 后 LLM 上下文不丢。
          currentConversationId:
            (rest as Partial<AppState>).currentConversationId ?? "",
          // v19: add searchProviders array (Tavily integration, round-58).
          // Fresh installs get []; existing users' providers are added
          // via the Settings UI (not migrated from anywhere).
          searchProviders: (rest as Partial<AppState>).searchProviders ?? [],
          // v50 (2026-09-21 跨 Agent ToDoList 重设计): 三源迁移结果
          // (上方按 version 分路计算;旧 key taskQueue/todos 已显式摘出
          // 不落回)。
          tasks: migratedTasks,
          taskFolders: migratedTaskFolders,
          todoList: migratedTodoList,
          // v40:定时任务列表。customTitle 是 item-level 可选字段(旧条目
          // 天然缺省),按 v35 先例不加迁移行。
          // F3(2026-09-02 review):类型防御对齐 channelAllowlist 先例 ——
          // 脏 payload(非数组 / 元素缺 id/prompt/kind)会让
          // SettingsSchedules .map 崩溃、调度器每 60s unhandled rejection。
          // 注意:此 filter 只管【迁移路径】(version bump 的 migrate
          // body);同版本 rehydrate 走 zustand merge 浅合并、不过滤 ——
          // 与 channelAllowlist 先例一致(运行时写入路径自带校验)。
          // R2-G5(2026-09-02):滤出的元素再收口两个字段 —— enabled 归一
          // === true(脏真值如 "yes" fail-closed 不 fire,UI checkbox 也
          // 拿到真 boolean);createdAt 非有限 number 补 Date.now()
          // (isDue 的 interval 基准,脏值会让任务永不 due 或立即 due)。
          // R3-H7(2026-09-02):剩余三字段同款收口 —— intervalMinutes /
          // lastRunAt 非有限 number、dailyTime 非 string 一律删字段
          // (消费端 isDue 已 fail-closed,这是归一化对称性:持久化 shape
          // 不留脏字段)。
          // R4-J2(2026-09-02):归一化之后再做条目级收口 —— 永不可 fire
          // 的僵尸任务整条滤掉:interval 缺/非法 intervalMinutes(非有限
          // number 或 <1)、daily 缺/非法 dailyTime(非 string 或
          // parseDailyTime 为 null,如「25:00」)。fire 侧(isDue)本就
          // fail-closed,但留在列表里 UI 会显示「每  分钟」/「每天  」
          // 残句且用户无从得知是死配置。parseDailyTime 复用
          // ./dailyTime(零依赖小模块;schedules.ts import 本模块,
          // 不能反向 import 防成环)。
          schedules: (() => {
            const raw = (rest as { schedules?: unknown }).schedules;
            if (!Array.isArray(raw)) return [];
            return raw
              .filter((x): x is ScheduledTask => {
                if (typeof x !== "object" || x === null) return false;
                const t = x as Partial<ScheduledTask>;
                return (
                  typeof t.id === "string" &&
                  typeof t.prompt === "string" &&
                  // R5-K5(2026-09-02):空 prompt(含全空白)任务每个
                  // 周期 fire 空 host 回合白白消耗配额,整条滤掉。
                  t.prompt.trim().length > 0 &&
                  (t.kind === "interval" || t.kind === "daily")
                );
              })
              .map((t) => {
                const cleaned: ScheduledTask = {
                  ...t,
                  enabled: t.enabled === true,
                  createdAt:
                    typeof t.createdAt === "number" &&
                    Number.isFinite(t.createdAt)
                      ? t.createdAt
                      : Date.now(),
                };
                if (
                  cleaned.intervalMinutes !== undefined &&
                  (typeof cleaned.intervalMinutes !== "number" ||
                    !Number.isFinite(cleaned.intervalMinutes))
                ) {
                  delete cleaned.intervalMinutes;
                }
                if (
                  cleaned.lastRunAt !== undefined &&
                  (typeof cleaned.lastRunAt !== "number" ||
                    !Number.isFinite(cleaned.lastRunAt))
                ) {
                  delete cleaned.lastRunAt;
                }
                if (
                  cleaned.dailyTime !== undefined &&
                  typeof cleaned.dailyTime !== "string"
                ) {
                  delete cleaned.dailyTime;
                }
                return cleaned;
              })
              .filter((t) =>
                t.kind === "interval"
                  ? typeof t.intervalMinutes === "number" &&
                    Number.isFinite(t.intervalMinutes) &&
                    t.intervalMinutes >= 1
                  : typeof t.dailyTime === "string" &&
                    parseDailyTime(t.dailyTime) !== null,
              );
          })(),
          // v33 (2026-08-17 coding 模式): 旧 payload 无 codingMode 字段,
          // 补 false;严格等 true 防脏数据(字符串 "yes" 等 → false)。
          codingMode: rest.codingMode === true,
          // v37 (2026-08-21 IM channel): 旧 payload 无渠道配置字段,逐字段
          // 补默认值;channelKind 异常值 clamp 到 union(同 codingMode 思路)。
          // 2026-08-23 review:布尔/数组/字符串字段补类型防御,脏数据
          // (手工篡改的 localStorage:字符串 "yes"、非数组 allowlist 等)
          // 不再原样透传,对齐 codingMode === true 的风格。
          channelEnabled: (rest as Partial<AppState>).channelEnabled === true,
          // 2026-09-20 Slack(Task 6):union 含 slack,clamp 同样放行
          //(persist 版本未 bump,本分支只在旧版本 payload 迁移时跑到)。
          channelKind: (rest as Partial<AppState>).channelKind === "wecom"
            ? "wecom"
            : (rest as Partial<AppState>).channelKind === "slack"
              ? "slack"
              : "feishu",
          channelAppId:
            typeof (rest as Partial<AppState>).channelAppId === "string"
              ? (rest as Partial<AppState>).channelAppId!
              : "",
          channelBotId:
            typeof (rest as Partial<AppState>).channelBotId === "string"
              ? (rest as Partial<AppState>).channelBotId!
              : "",
          channelAllowlist: Array.isArray(
            (rest as Partial<AppState>).channelAllowlist,
          )
            ? // 元素级防御(2026-08-23 review):数组里混进的非 string
              // 脏数据(如 [42, null])逐元素滤掉,否则原样透传会上
              // wire 打到 Rust channel_start(期望 Vec<String>)。
              (
                (rest as Partial<AppState>).channelAllowlist! as unknown[]
              ).filter((id): id is string => typeof id === "string")
            : [],
          // v38 (2026-08-22 镜像):旧 payload 无镜像开关,补默认 false。
          channelMirrorEnabled:
            (rest as Partial<AppState>).channelMirrorEnabled === true,
          // v42 (2026-09-04):旧 payload 无统计开关,默认开(路线 A)。
          analyticsEnabled: (rest as Partial<AppState>).analyticsEnabled !== false,
          // v45 (2026-09-14 运行中 agent 状态栏):旧 payload 无开合字段,
          // 补默认 false。
          // v48 (2026-09-19 状态栏持久显示):语义翻转为「默认显示,手动收起
          // 才记住」—— 迁移一律置 true。旧的 false 绝大多数是 v45 默认值而
          // 非主动收起(旧版 rail 随 chat 面板消失,不存在「持久显示」语境),
          // 误伤到的主动收起者再点一次 ‹ 即可,之后照常持久化。
          // 2026-09-21 全局 Todo fix round(T12 review Important):版本门控
          // —— 「一律置 true」只针对 v47 及更早(payload 还没有 v48 语义);
          // v48 及以后的 payload 保留用户已存值(缺省才补 true),否则 v48
          // 时代显式收起的用户每次 version bump(如 v49)都被重置一次
          // (v28 provider 门控同类教训,见上方 migrateProvider 注释)。
          agentsSidebarOpen:
            version >= 48
              ? ((rest as Partial<AppState>).agentsSidebarOpen ?? true)
              : true,
          // v53(2026-09-25 总指挥角色,spec §4):旧 payload 缺省补 "ask"
          // (默认询问;同 v45 agentsSidebarOpen `?? false` 先例)。
          commanderConfirmMode:
            (rest as Partial<AppState>).commanderConfirmMode ?? "ask",
          // v54(2026-09-28 内置模型选择器):旧 payload 缺省补 ""
          //(跟随默认;同 v53 commanderConfirmMode `?? "ask"` 先例)。
          builtinChatModel: (rest as Partial<AppState>).builtinChatModel ?? "",
          // v20: locale is optional; pre-v20 users have no persisted
          // value, so we leave it undefined → LocaleProvider detects on boot.
          // Migrating to a concrete default here would surprise users who
          // speak a language we don't support (e.g. fr-FR would silently
          // become en instead of letting the OS detection decide).
          locale: (rest as Partial<AppState>).locale,
          // v21: layout fields default to "split" / "chat" on v20→v21 migration.
          // No-op for the case where state already has them (fresh install).
          viewMode: (rest as Partial<AppState>).viewMode ?? "split",
          lastActivePane: (rest as Partial<AppState>).lastActivePane ?? "chat",
          // v22 → v23 (round-89): terminal tabs. v22 users have persisted
          // terminal.tabs (multi-tab model) — preserve them and add
          // cwd to each (v22→v23 round-89 migration). Pre-v22 users
          // (still on shell.sessionId singular model) get the same
          // wrap-as-first-tab treatment as the original v21→v22
          // migration. Fresh installs get one empty tab.
          terminal: (() => {
            const oldSid = (persistedShell as any)?.sessionId ?? "";
            const oldCwd = (persistedShell as any)?.cwd ?? "~/.kaya";
            const persistedTerminal = (rest as any)?.terminal;
            // v31: 单 pane tab 构造器 —— 三条路径共用。tab.id === pane.id
            // (单 pane 简化性质),layout 是单子叶。
            const wrapSinglePaneTab = (
              id: string,
              title: string,
              cwd: string,
              status: TabStatus,
              createdAt: number,
            ): TerminalTab => ({
              id,
              layout: { kind: "leaf", paneId: id },
              panes: {
                [id]: {
                  id,
                  sessionId: "", // runtime-only, re-assigned at boot
                  title,
                  cwd,
                  hasForeground: false,
                  status,
                  createdAt,
                  lastAgentId: "",
                },
              },
              activePaneId: id,
              createdAt,
            });
            // I4 (2026-08-20 review):tab id 生成 helper —— 与下方
            // fresh-install 路径同一约定("tab_" + 8 hex)。损坏 payload
            // 缺 t.id 时用新 id 兜底,避免产出 id: undefined 的 pane
            // (layout/panes 引用悬空,Terminal 挂载/寻址全部失效)。
            const genTabId = () =>
              "tab_" +
              Array.from(crypto.getRandomValues(new Uint8Array(4)))
                .map((b) => b.toString(16).padStart(2, "0"))
                .join("");
            if (
              persistedTerminal &&
              Array.isArray(persistedTerminal.tabs) &&
              persistedTerminal.tabs.length > 0
            ) {
              // v22→v23: preserve the user's existing tab list and add
              // cwd to each. The cwd field is new in v23; pre-v23 tabs
              // lack it, so we default to oldCwd (the previous shell.cwd).
              //
              // Round-91 (Frontend H2): pre-v25 persisted tabs 没
              // `status` 字段(老 partialize strip 掉了)。hydrate 时
              // 显式补 'alive' 让 reload 行为跟"老 user 的 tab 变回
              // alive"一致 —— 老 user 不会因为升级看到一堆 dead tab。
              // 之后 round-25 之后 reload 的 user 会保留真 status。
              //
              // round-99: a "pending" tab on disk means a tab that was
              // added by createTab but whose PTY was never born
              // (app crashed / killed between createTab and the
              // Terminal mount effect's createShellSession). On
              // reload the PTY is unrecoverable, so normalize to
              // "dead" — the TabStrip shows the dead state and the
              // user can reconnect explicitly from Settings. sessionId
              // is also runtime-only and isn't persisted, so on
              // reload the tab always has sessionId="" and the
              // App.tsx boot path's existing null-sessionId guard
              // already handles "no live session" correctly.
              //
              // v27 (round-100, 2026-07-09): boot path now also uses D1
              // — App.tsx::boot no longer calls createShellSession
              // directly, it leaves tabs as `status: "pending"` and
              // lets Terminal.tsx::mount effect create the PTY at
              // MEASURED cols/rows. This closes the 200×50 fallback
              // window where Claude Code (and any TUI reading
              // `process.stdout.columns` at startup) would format for
              // 200 cols in a 185-col pane. User-reported 2026-07-09:
              // "这条线的layout 还是换行了, 看来修的还是不彻底" — the
              // wrapping was the OLD content rendered at 200 cols
              // before mount-fit could resize the PTY.
              //
              // Migration: any non-dead tab flips to "pending" so D1
              // takes over. "dead" stays "dead" — the user explicitly
              // killed it, don't auto-revive on boot (explicit reconnect
              // lives in Settings — the 「立即重连」 button).
              //
              // v31: 旧 tab(v22-30 shape:title/cwd/status/createdAt 在
              // tab 上)逐项包成单 pane tab —— pane 继承旧 tab 的
              // id/title/cwd/status/createdAt,status 归一化语义不变。
              //
              // v32 (2026-08-14 修复): v31+ shape 的 tab 已带 layout/panes
              // (可能是 split 多 pane)——layout/activePaneId 原样保留,只对
              // 每个 pane 做 rehydrate 归一化(runtime 字段清空 + status
              // 非 dead → pending,与 v27 D1 语义一致,boot 时各 pane 的
              // Terminal mount 重建自己的 PTY)。v31 存量 payload 在
              // version==31 时不走 migrate、从未进过这个分支;04b9aac 升
              // v32 后第一次有 v31 payload 进来,此前的 wrap 逻辑会把
              // split layout 错包成单 pane、丢掉其余 pane(e2e
              // panes.spec.ts "boot 还原持久化双 pane tab" 捕获)。
              const revivePane = (
                paneId: string,
                pane: any,
                fallbackCreatedAt: number,
              ): TerminalPane => ({
                id: paneId,
                sessionId: "", // runtime-only,re-assigned at boot
                title: pane?.title ?? "shell",
                cwd: pane?.cwd ?? oldCwd,
                hasForeground: false, // runtime-only
                status: pane?.status === "dead" ? "dead" : "pending",
                createdAt: pane?.createdAt ?? fallbackCreatedAt,
                lastAgentId: normalizeLastAgentId(pane?.lastAgentId),
                // v51:pane 级 project 是持久化字段,重建必须带回并过
                // 同一套归一化(64 上限 / 空白删字段)—— 防下次 version
                // bump 改写本分支时静默丢掉项目标签(同 customTitle 先例)。
                ...(typeof pane?.project === "string"
                  ? (() => {
                      const pj = normalizeProject(pane.project);
                      return pj ? { project: pj } : {};
                    })()
                  : {}),
              });
              // I4 (2026-08-20 review):先归一化每个 tab 的 id(缺省/非
              // string 时生成新 id),tabs 与 activeTabId 都基于归一化结果
              // —— 损坏 payload(缺 t.id)不再产出 id: undefined 的 pane。
              const mappedTabs = persistedTerminal.tabs.map((t: any) => {
                const tabId =
                  typeof t?.id === "string" && t.id.length > 0
                    ? t.id
                    : genTabId();
                if (t && typeof t === "object" && t.layout && t.panes) {
                  const paneEntries = Object.entries(
                    t.panes as Record<string, unknown>,
                  );
                  const panes: Record<string, TerminalPane> = {};
                  for (const [paneId, pane] of paneEntries) {
                    panes[paneId] = revivePane(
                      paneId,
                      pane,
                      t.createdAt ?? Date.now(),
                    );
                  }
                  const fallbackPaneId = paneEntries[0]?.[0] ?? tabId;
                  return {
                    id: tabId,
                    layout: t.layout,
                    panes,
                    activePaneId:
                      t.activePaneId && panes[t.activePaneId]
                        ? t.activePaneId
                        : fallbackPaneId,
                    createdAt: t.createdAt ?? Date.now(),
                    // v40: 自定义 tab 名是持久化字段,重建时必须带回 ——
                    // 否则下一次 version bump 会静默丢掉用户的重命名。
                    // R2-G2(2026-09-02):重建是第三条写入路径,同样过
                    // normalizeCustomTitle —— 脏 payload 的 10k 字符
                    // customTitle 不能原样复活(F12 的 64 上限在此也生效)。
                    // R3-H9(2026-09-02):此归一化只管【迁移路径】(version
                    // bump 的 migrate body);同版本 rehydrate 走 zustand
                    // merge 浅合并、不过滤 —— 与 channelAllowlist / F3
                    // schedules filter 同款取舍(migrate body 的 F3 注释,
                    // 运行时写入路径 renameTab 自带归一化)。
                    ...(typeof t.customTitle === "string"
                      ? (() => {
                          const ct = normalizeCustomTitle(t.customTitle);
                          return ct ? { customTitle: ct } : {};
                        })()
                      : {}),
                    // v51(2026-09-21 项目标签下沉 pane 级):v46-50 的
                    // tab 级 project 不回落 tab,摊开写进每个尚无 project
                    // 的 pane(此前 tab 内所有 pane 都显示它,摊开保显示
                    // 一致;之后用户可按 pane 各自改名)。同样过归一化。
                    ...((): Partial<TerminalTab> => {
                      if (typeof t.project !== "string") return {};
                      const pj = normalizeProject(t.project);
                      if (!pj) return {};
                      for (const [pid, pane] of Object.entries(panes)) {
                        if (!pane.project) panes[pid] = { ...pane, project: pj };
                      }
                      return {};
                    })(),
                  } as TerminalTab;
                }
                return wrapSinglePaneTab(
                  tabId,
                  t.title ?? "shell",
                  t.cwd ?? oldCwd,
                  t.status === "dead" ? "dead" : "pending",
                  t.createdAt ?? Date.now(),
                );
              });
              const mappedTabIds = new Set(mappedTabs.map((t: TerminalTab) => t.id));
              const persistedActiveTabId = persistedTerminal.activeTabId;
              return {
                tabs: mappedTabs,
                // v34: activeTabId 校验成员资格(同上面 activePaneId 的
                // 同款校验)。`?? tabs[0].id` 只挡 null/undefined, 挡不住
                // 悬空 id(closeTab 两次 persist 写之间进程被 kill 的残留)
                // 和 ""(nullish 不挡空串) —— 悬空 activeTabId 会让 boot
                // 后没有任何 active tab, D1 全部 fit-bail, shellAlive 恒
                // false, reconnect 报 "no pane to reconnect"。
                // I4: 成员资格基于归一化后的 tab id,损坏 payload(缺 id /
                // 悬空 activeTabId)回退到 mappedTabs[0].id 而非 undefined。
                activeTabId:
                  typeof persistedActiveTabId === "string" &&
                  mappedTabIds.has(persistedActiveTabId)
                    ? persistedActiveTabId
                    : mappedTabs[0]!.id,
              };
            }
            if (oldSid) {
              // v21→v22: wrap the singular sessionId as the first tab.
              // v27 (round-100): status="pending" so D1 creates the PTY
              // at measured cols/rows (same as fresh install below).
              // v31: tab.id === pane.id === oldSid(单 pane 简化性质)。
              return {
                tabs: [wrapSinglePaneTab(oldSid, "shell", oldCwd, "pending", Date.now())],
                activeTabId: oldSid,
              };
            }
            // Fresh install: one empty tab (PTY created by D1 at boot)
            const tabId = genTabId();
            return {
              tabs: [wrapSinglePaneTab(tabId, "shell", oldCwd, "pending", Date.now())],
              activeTabId: tabId,
            };
          })(),
          // v26: fontSize — pre-v26 users have no persisted value,
          // default to FONT_SIZE_DEFAULT (12.5) so they keep the
          // pre-round-98 hardcoded value. The live setFontSize clamps
          // to [MIN, MAX] on every mutation, so the migrate body only
          // needs to validate "is this a number" (NaN / non-finite
          // values fall through to the default; out-of-range numbers
          // would only arrive from a partialize bug, which the next
          // setFontSize call would catch and clamp — duplicating the
          // clamp here is the kind of "defense in depth" that drifts
          // out of sync per round-98 review).
          fontSize: Number.isFinite(
            (rest as Partial<AppState>).fontSize as number,
          )
            ? ((rest as Partial<AppState>).fontSize as number)
            : FONT_SIZE_DEFAULT,
          // v57 (2026-10-04 Chat 使用技巧): 旧 payload 无 tips* 四字段,
          // 补默认值(默认开、空计数、空当前条目、未轮换)。
          tipsEnabled: p.tipsEnabled ?? true,
          tipsShown: p.tipsShown ?? {},
          tipsCurrentId: p.tipsCurrentId ?? "",
          tipsLastRotateAt: p.tipsLastRotateAt ?? 0,
          // v62(2026-10-21 通用 Agent 配置优化):装完 agent 的「要分析配置
          // 吗?」引导一次性关闭位 —— 旧 payload 缺该字段 → 补 false(仍会
          // 弹一次);已有值(用户关过)原样保留。
          configOptimizePromptDismissed:
            p.configOptimizePromptDismissed ?? false,
          // 缺失或非法旧值一律回退 "stable"。
          updateChannel: normalizeUpdateChannel(p.updateChannel),
          // 桌面 Codex 工作区只能从 v71 的显式选择恢复。
          chatWorkspace: version < 71 ? null : parseChatWorkspace(p.chatWorkspace),
          pendingChatThread: version < 72 ? null :
            parsePendingChatThread(p.pendingChatThread, p.chatSessionId ?? "", p.currentConversationId ?? ""),
          // v68(2026-11-30 项目维度 Agent 列表):用户项目与自动分组折叠态。
          workspaceProjects: sanitizeWorkspaceProjects(p.workspaceProjects),
          autoProjectCollapsed: sanitizeAutoProjectCollapsed(p.autoProjectCollapsed),
        } as PersistedAppState;
      },
      // 持久化:llm + shell 配置 + scrubLevel + debugCapture + chatSessionId +
      // chatSessionStartedAt + messages (sanitized) + currentConversationId + searchProviders。
      // messages 走 sanitizeForPersist:strip reasoning / outputFull,
      // output > 30KB 截断。reasoning 仍然在 audit JSONL 是真正落盘的地方。
      // currentConversationId 跟 Rust conv 是一一对应,持久化后 reload
      // 让 LLM 上下文不丢。
      partialize: (s) => ({
        // v30 (安全审查 Task 4):apiKey 不落 localStorage —— 持久化位置
        // 迁到 OS keychain(src/lib/secrets.ts),内存态保留、UI 行为不变,
        // 这里写 "" 让旧 payload 在下一次 persist 时被 scrub。
        llm: { ...s.llm, apiKey: "" },
        // v43 (2026-09-10 统一模型库): modelProfiles 彻底移出 partialize
        // —— 单一事实源是 ~/.kaya/model-library.json(API key 在 keychain,
        // key 名 `llm_api_key_<entryId>`),store 里那份只是 boot 时填充的
        // 运行时镜像,落盘只会把库派生结果覆盖回旧数据。上推失败时的重试
        // 素材是专用字段 legacyChatProfiles(R11 评审修复:早先用
        // modelProfiles 兼任重试来源,镜像被 boot 换掉后素材就没了)。
        ...(s.modelLibrarySynced ? {} : { legacyChatProfiles: s.legacyChatProfiles }),
        activeModelId: s.activeModelId,
        removedChatModelId: s.removedChatModelId,
        // v43: 旧 chat profile 上推旗标 + 内置条目可编辑字段(不进库)
        modelLibrarySynced: s.modelLibrarySynced,
        builtinModelSettings: s.builtinModelSettings,
        // v22: drop shell.sessionId (per-tab now in terminal.tabs[].sessionId)
        shell: { shell: s.shell.shell, cwd: s.shell.cwd },
        scrubLevel: s.scrubLevel,
        debugCapture: s.debugCapture,
        // round-89: scrollback persistence toggle. Persisted so the
        // user's preference survives Cmd+Q. When false, the Rust-side
        // per-session append flag stays off (passed at
        // createShellSession, flipped live via
        // syncScrollbackPersistence) and boot skips the per-tab
        // replay read.
        scrollbackPersistence: s.scrollbackPersistence,
        chatSessionId: s.chatSessionId,
        chatSessionStartedAt: s.chatSessionStartedAt,
        // Round-38: persist the last-dismissed persist-error
        // string so the boot effect in App.tsx can avoid
        // resurrecting the banner on cold start. Cleared by the
        // Rust side when a new successful write is reported
        // (the boot effect's `setPersistError(null)` clears the
        // corresponding Zustand `lastDismissedError` via
        // the Composer.tsx re-fetch).
        lastDismissedError: s.lastDismissedError,
        // v29: 更新检查节流时间戳。updateInfo 是运行时字段,刻意不进。
        lastUpdateCheckAt: s.lastUpdateCheckAt,
        // v67: 更新通道偏好(stable | beta | alpha)。
        updateChannel: s.updateChannel,
        // 审查修复 Task 5(性能):messages 数组引用未变时复用上次 sanitize
        // 结果;引用变了(流式 delta)由 messagesPersist 的逐条 WeakMap
        // 缓存兜底,未变消息不再重算(见文件头注释)。
        messages: sanitizeForPersistCached(s.messages),
        currentConversationId: s.currentConversationId,
        pendingChatThread: s.pendingChatThread,
        chatWorkspace: s.chatWorkspace,
        // v19: searchProviders (Tavily integration, round-58)
        // v30 (安全审查 Task 4):apiKey 同 llm.apiKey 处理 —— 不落盘,
        // 条目本身(provider / 开关)保留。
        searchProviders: s.searchProviders.map((p) => ({ ...p, apiKey: "" })),
        // v50 (2026-09-21 跨 Agent ToDoList 重设计): 任务清单(含文件夹)
        // 与跨 Agent todoList 随 store 持久化;v49 的 todos 不再写出。
        tasks: s.tasks,
        taskFolders: s.taskFolders,
        todoList: s.todoList,
        // v40 (2026-09-02 定时任务): 定时任务列表随 store 持久化。
        schedules: s.schedules,
        // v57 (2026-10-04 Chat 使用技巧): 技巧开关 / 展示计数 / 当前条目 /
        // 轮换时间戳仍随 partialize 原样读写,仅为兼容旧持久字段(UI 不展示技巧)。
        tipsEnabled: s.tipsEnabled,
        tipsShown: s.tipsShown,
        tipsCurrentId: s.tipsCurrentId,
        tipsLastRotateAt: s.tipsLastRotateAt,
        // v62(2026-10-21 通用 Agent 配置优化):引导关闭位(纯布尔,无内容)
        configOptimizePromptDismissed: s.configOptimizePromptDismissed,
        // v33: coding 模式开关(coding 模式 Task 3)
        codingMode: s.codingMode,
        // v37 (2026-08-21 IM channel): 渠道配置五件套。secret 刻意不在
        // store/partialize 里 —— 直接经 secret_set 写 OS keychain。
        channelEnabled: s.channelEnabled,
        channelKind: s.channelKind,
        channelAppId: s.channelAppId,
        channelBotId: s.channelBotId,
        channelAllowlist: s.channelAllowlist,
        // v38 (2026-08-22 镜像开关): 桌面 → 飞书镜像 opt-in 随 store 持久化。
        channelMirrorEnabled: s.channelMirrorEnabled,
        // v42 (2026-09-04 使用情况统计): 心跳上报开关随 store 持久化。
        analyticsEnabled: s.analyticsEnabled,
        // v45 (2026-09-14 运行中 agent 状态栏): 侧栏开合随 store 持久化。
        agentsSidebarOpen: s.agentsSidebarOpen,
        // v68 (2026-11-30 项目维度 Agent 列表): 用户定义项目与自动分组折叠态。
        workspaceProjects: s.workspaceProjects,
        autoProjectCollapsed: s.autoProjectCollapsed,
        // v53 (2026-09-25 总指挥角色): 指令确认模式随 store 持久化。
        commanderConfirmMode: s.commanderConfirmMode,
        // v54 (2026-09-28 内置模型选择器): 内置模型选择随 store 持久化
        //(id 而非 display_name;"" = 跟随默认)。
        builtinChatModel: s.builtinChatModel,
        // v20: locale (zh-CN | en). Persist across reloads so users
        // who manually switched languages don't lose the preference.
        locale: s.locale,
        // v21: layout / focus mode (round-74 collapsible panes)
        viewMode: s.viewMode,
        lastActivePane: s.lastActivePane,
        // round-98: terminal font size. Persisted so the user's
        // Cmd+= / Cmd+- choice survives Cmd+Q. Migrate body adds
        // FONT_SIZE_DEFAULT for pre-v26 users.
        fontSize: s.fontSize,
        // v23: multi-tab terminal — persist cwd per tab so each tab
        // reopens in its actual working directory (round-89). Pre-v23
        // Round-91 (Frontend H2): 持久化时只 strip runtime 字段
        // (sessionId / hasForeground),但保留 `status`。如果不
        // 保留,user 在 app 运行期间把 pane 弄死(zsh crash、EOF
        // 触发)后退出,reload 时所有 pane 变回 `alive`,xterm 重
        // 新跑 zsh init 脚本,失去 "dead" 状态,UX 变差(用户
        // 看到死的 pane 复活,需要手动 reconnect)。
        //
        // 之前 v22 partialize 设计把 `status` 标为 runtime-only
        // 是错的:user 期望 dead pane 在 reload 后仍然是 dead
        // (重连是 explicit 操作,不是隐式)。
        //
        // sessionId 仍然不持久化(每次启动 createShellSession 重新
        // 分配);hasForeground 也不持久化(zsh preexec 重新设)。
        //
        // v31: tab 新 shape —— title/cwd/status 下沉到 pane,按
        // pane strip runtime 字段;layout / activePaneId 直接持久化。
        terminal: {
          tabs: s.terminal.tabs.map(t => ({
            id: t.id,
            layout: t.layout,
            panes: Object.fromEntries(
              Object.entries(t.panes).map(([pid, p]) => [pid, {
                id: p.id,
                title: p.title,
                createdAt: p.createdAt,
                cwd: p.cwd ?? "~/.kaya",
                status: p.status,
                lastAgentId: p.lastAgentId ?? "",
                // v51: 项目标签下沉 pane 级,随 pane 持久化。
                project: p.project,
              }]),
            ),
            activePaneId: t.activePaneId,
            createdAt: t.createdAt,
            // v40: 用户自定义 tab 名要持久化(与 initialCommand 相反,
            // 后者是 runtime-only 被排除)。
            customTitle: t.customTitle,
          })),
          activeTabId: s.terminal.activeTabId,
        },
      }),
      // 审查修复 Task 5(性能):rehydrate 后 messages 超上限裁剪。
      // 必须放在 merge(而不是 migrate):旧 app 版本写出的超上限 payload
      // 与当前版本号相同(上限是本版才加的),同版本 rehydrate 不走
      // migrate,只有 merge 一定执行。行为 = zustand 默认浅 merge +
      // messages 裁剪 + pane lastAgentId 形状闸;迁移路径同样经过这里。
      merge: (persistedState, currentState) => {
        // 同版本恢复也丢弃已移除的跨机聊天台账和记忆设置。
        const { peerHostRequests: _dropPeerHostRequests, memoryReviewBadge: _dropReviewBadge,
          memoryBootConsolidate: _dropBootConsolidate, codexRuntimeEnabled: _enabled,
          sessionRuntime: _runtime, chatRuntimePreference: _preference, pendingCodexConvReset: _reset, ...persisted } =
          (persistedState ?? {}) as Partial<AppState> & { peerHostRequests?: unknown; memoryReviewBadge?: unknown; memoryBootConsolidate?: unknown; codexRuntimeEnabled?: unknown; sessionRuntime?: unknown; chatRuntimePreference?: unknown; pendingCodexConvReset?: unknown };
        const pendingPeerHostIds = collectUnfinalizedPeerHostMessageIds(
          _dropPeerHostRequests,
        );
        const merged = {
          ...currentState,
          ...persisted,
        };
        return {
          ...merged,
          chatWorkspace: parseChatWorkspace(merged.chatWorkspace),
          pendingChatThread: parsePendingChatThread(persisted.pendingChatThread, merged.chatSessionId, merged.currentConversationId),
          removedChatModelId: merged.removedChatModelId === merged.activeModelId ? merged.removedChatModelId : null,
          pendingHandoffSummary: null,
          pendingHandoffId: null,
          codexTurnPhase: null,
          codexRuntimeStatus: null,
          codexPermissionMode: "ask_workspace",
          codexCollaborationMode: "default",
          codexReasoningEffort: "auto",
          codexAllowExternalEcosystem: false,
          terminal: (() => {
            const term =
              merged.terminal && typeof merged.terminal === "object" && !Array.isArray(merged.terminal)
                ? merged.terminal
                : currentState.terminal;
            const rawTabs = Array.isArray(term.tabs) ? term.tabs : currentState.terminal.tabs;
            return {
              ...term,
              tabs: rawTabs
                .filter((tab): tab is TerminalTab => Boolean(tab && typeof tab === "object"))
                .map((tab) => {
                  const rawPanes =
                    tab.panes && typeof tab.panes === "object" && !Array.isArray(tab.panes)
                      ? tab.panes
                      : {};
                  return {
                    ...tab,
                    panes: Object.fromEntries(
                      Object.entries(rawPanes).map(([paneId, pane]) => [
                        paneId,
                        { ...pane, lastAgentId: normalizeLastAgentId(pane?.lastAgentId) },
                      ]),
                    ),
                  };
                }),
            };
          })(),
          configOptimizePromptDismissed:
            merged.configOptimizePromptDismissed ?? false,
          builtinChatModel: sanitizeBuiltinModelId(merged.builtinChatModel),
          updateChannel: normalizeUpdateChannel(merged.updateChannel),
          workspaceProjects: sanitizeWorkspaceProjects(merged.workspaceProjects),
          autoProjectCollapsed: sanitizeAutoProjectCollapsed(merged.autoProjectCollapsed),
          messages: capMessages(
            finalizeLegacyPeerHostMessages(
              resolvePendingInteractionNotices(
                expirePendingGrantRequests(merged.messages),
              ),
              pendingPeerHostIds,
              merged.locale,
            ),
          ),
        };
      },
      storage: (() => {
        // round-114 review fix (P0): capture the wrapped storage into
        // the module-level `persistedStorage` ref so `flushPersistedState()`
        // below can drain the pending write on app-quit / between tests.
        // The pre-fix code passed `createDebouncedStorage(...)` straight
        // to zustand, so the ref stayed `null` and every close path
        // silently dropped the trailing localStorage write.
        //
        // Task 9: base 改用 createPreSerializedStorageBoundary —— 与
        // createJSONStorage 同契约的对象级 PersistStorage(返回
        // `PersistStorage<S, unknown> | undefined`),但 setItem 会先按
        // 对象引用消费 debouncedStorage flush 刚算好的那份 JSON
        // (takePreSerialized,一次性 slot),一次真实落盘只 stringify
        // 一次;未命中时回落标准 createJSONStorage 行为。fallback 语义
        // 与之前一致:取不到真实存储时退回 no-op createJSONStorage。
        const realBase = createPreSerializedStorageBoundary<PersistedAppState>(
          () => localStorage,
        );
        hasRealPersistStorage = realBase !== undefined;
        const base =
          realBase ??
          createJSONStorage<PersistedAppState>(() => ({
            getItem: () => null,
            setItem: () => undefined,
            removeItem: () => undefined,
          }))!;
        // 500ms trailing-edge: long enough to coalesce a thinking-mode
        // burst (Rust batches at 50ms → ~20 events/sec), short enough that
        // a user who stops typing within half a second sees their state
        // persisted. Round-114 P0-A lock-in.
        // v2.1.14: 写爆配额 → chat warning banner(见 notifyPersistQuotaFailure)。
        const wrapped = createDebouncedStorage<PersistedAppState>(base, 500, {
          onPersistFailure: notifyPersistQuotaFailure,
          onPersistSuccess: notifyPersistQuotaRecovered,
        });
        persistedStorage = wrapped;
        return wrapped;
      })(),
    },
  ),
);

// “在聊天中继续”只授权当前会话和工作区。离开后即使重新恢复同一会话也需重新选择。
useStore.subscribe((next, prev) => {
  if ((next.chatSessionId !== prev.chatSessionId || next.chatWorkspace !== prev.chatWorkspace)
      && selectedThreadWorkContext(prev.chatSessionId)) {
    selectThreadWorkContext(prev.chatSessionId, null);
  }
});

/**
 * round-114 (P0-A): drain any pending debounced persist write to
 * localStorage synchronously. Production callers invoke this from
 * the App-quit hook (App.tsx::installWindowCloseIntercept, the ⌘W +
 * close path) so the trailing set() during a ⌘Q doesn't lose its
 * write. Tests invoke this from `beforeEach` so each test starts
 * from a deterministic on-disk state.
 *
 * The `persistedStorage` reference is assigned as a side effect
 * inside the `persist` config's `storage:` factory at module-load
 * time. If `flushPersistedState()` is called BEFORE the store
 * module finishes initializing (HMR race, a test that imports
 * this function without triggering store creation, etc.), the
 * reference is still `null` and `.flush()` would throw
 * `TypeError: Cannot read properties of null`. Guard so the
 * function is a no-op in that state — losing the drain is
 * recoverable (the debounce timer will fire on its own), but
 * throwing during app-quit would leave the user with a
 * window that won't close.
 */
export function flushPersistedState(): void {
  persistedStorage?.flush();
}

/**
 * 同步刷写并返回是否明确写入真实持久化存储（localStorage）；
 * 处于无真实存储回退、无待落盘写入或写入抛错时一律返回 false。
 */
export function flushPersistedStateDurable(opts?: { requirePending?: boolean }): boolean {
  if (!hasRealPersistStorage || !persistedStorage) return false;
  return persistedStorage.flushDurable({ requirePending: opts?.requirePending ?? true });
}
