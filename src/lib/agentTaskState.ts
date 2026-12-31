// agent 安装/更新/卸载任务状态(2026-10-12 设置页重设计 Task 2,从
// AgentsPanel 组件内 state 提升为模块级常驻 store)。
//
// 背景:AgentsPanel 时代组件常驻挂载(open 只控制显隐),installState 与
// Tauri 事件监听因此天然常驻。并入设置页「编程 Agent」tab 后,组件随 tab
// 切换真正 unmount —— 若状态留在组件内,2026-10-06/10-07 两轮 review 建起
// 的语义全部回退:unmount 期间错过 Done(卡片重挂后状态丢失)、迟到 Log
// 的 tombstone 守卫随组件销毁、失败诊断(attempts/output_tail)跨 tab 丢失。
// 所以状态与监听收进本模块(同 runningAgents.ts / interactionNotices 的
// 模块级事实状态范式):listener 常驻注册(进程级幂等),状态跨 mount 存活。
//
// toast 不在本模块:Done 的 toast 由「tab 可见时」的组件经 onAgentTaskDone
// 订阅发出(等价旧 openRef 门控),不可见时由全局 agentInstallNotices 兜底
// (与旧设计同:面板可见期间两处 toast 双份是既有接受设计)。

import { listen } from "@tauri-apps/api/event";
import type { InstallAttempt, InstallEvent } from "./agents";

/** InstallEvent 的 done 变体(serde tag = kind 判别 union 提取)。 */
export type InstallDoneEvent = Extract<InstallEvent, { kind: "done" }>;

export type AgentTaskAction = "install" | "update" | "uninstall";

/** 安装/更新/卸载任务的卡片内联状态,key = agent id。 */
export interface AgentTaskState {
  /** 安装请求尚未拿到操作 ID 时，两个入口也能跟踪同一个本地任务。 */
  identity: symbol;
  awaitingStart?: boolean;
  running: boolean;
  line: string;
  success?: boolean;
  error?: string | null;
  action: AgentTaskAction;
  operationId?: string;
  /** Rust 实际执行的命令(InstallStarted.command,首个尝试方式);失败时终端
   *  兜底优先用 attempts 末条命令(2026-10-07 review P2),本字段是无 attempts
   *  时的兜底。 */
  command?: string;
  /** 子进程输出尾部(Done 事件携带,失败诊断用) */
  outputTail?: string[];
  /** 2026-09-17 方式降级链:全部尝试的报告(Done 事件携带,失败详情用) */
  attempts?: InstallAttempt[];
  /** 渲染侧隐藏(2026-10-07 round-2):成功条目在面板重开时、失败条目在
   *  dismiss 时置位 —— 条目本体保留作 tombstone,Done 之后迟到的 Log
   *  仍命中 `prev.success !== undefined` 终态守卫,不会重建幻影 running
   *  条目(删条目会绕过守卫,卡片永久卡「安装中」)。 */
  hidden?: boolean;
}

let tasks: Record<string, AgentTaskState> = {};
type PendingOperationEvents = {
  action: AgentTaskAction;
  log?: Extract<InstallEvent, { kind: "log" }>;
  done?: InstallDoneEvent;
};
const localStarts = new Map<string, { ticket: symbol; events: Map<string, PendingOperationEvents> }>();
const PENDING_OPERATION_LIMIT = 8;
const completedOperations = new Set<string>();
const COMPLETED_OPERATION_LIMIT = 256;
let version = 0; // useSyncExternalStore 快照版本号
const subscribers = new Set<() => void>();
/** Done 事件的组件侧订阅(toast / 刷新列表);组件 unmount 时退订,
 *  不可见期间的事件不补发(状态已落定,重挂时直接读快照)。 */
const doneListeners = new Set<(evt: InstallDoneEvent, action: AgentTaskAction) => void>();

export function subscribeAgentTasks(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

/** React useSyncExternalStore 的 getSnapshot:必须返回稳定值。 */
export function agentTasksVersion(): number {
  return version;
}

/** 当前任务表(只读视图;key = agent id)。记录不可就地改写,全部经本模块
 *  的 action 函数整体替换后 notify。 */
export function agentTasksSnapshot(): Record<string, AgentTaskState> {
  return tasks;
}

/** Done 事件订阅(组件挂在可见 tab 期间注册;返回退订函数)。 */
export function onAgentTaskDone(
  fn: (evt: InstallDoneEvent, action: AgentTaskAction) => void,
): () => void {
  doneListeners.add(fn);
  return () => {
    doneListeners.delete(fn);
  };
}

function setTasks(next: Record<string, AgentTaskState>): void {
  tasks = next;
  version++;
  for (const fn of Array.from(subscribers)) fn();
}

/** 用户点了安装/更新/卸载/修复:立即占 running 位(不等首个 Log 事件)。 */
export function startAgentTask(agentId: string, action: AgentTaskAction): symbol | null {
  if (tasks[agentId]?.running) return null;
  const ticket = Symbol();
  localStarts.set(agentId, { ticket, events: new Map() });
  setTasks({ ...tasks, [agentId]: { identity: ticket, awaitingStart: true, running: true, line: "", action } });
  return ticket;
}

/** invoke 返回后回填 Rust 实际执行的命令(失败时终端兜底用)。 */
export function setAgentTaskCommand(agentId: string, ticket: symbol, command: string, operationId: string): void {
  const prev = tasks[agentId];
  const start = localStarts.get(agentId);
  if (!prev || start?.ticket !== ticket) return;
  localStarts.delete(agentId);
  setTasks({ ...tasks, [agentId]: { ...prev, awaitingStart: false, command, operationId } });
  const events = start.events.get(operationId);
  if (events?.action !== prev.action) return;
  if (events.log) handleInstallEvent(events.action, events.log);
  if (events.done) handleInstallEvent(events.action, events.done);
}

/** invoke 本身 reject(任务根本没起跑):落定失败终态。 */
export function failAgentTask(agentId: string, ticket: symbol, error: string): void {
  const prev = tasks[agentId];
  const start = localStarts.get(agentId);
  if (!prev || start?.ticket !== ticket) return;
  localStarts.delete(agentId);
  if (!prev.running || prev.operationId) return;
  setTasks({
    ...tasks,
    [agentId]: { identity: ticket, running: false, line: "", success: false, error, action: prev.action },
  });
  // 同时从别的入口启动的实际任务可能赢得后端单任务闸，恢复其事件和进度。
  for (const events of start.events.values()) {
    if (events.log) handleInstallEvent(events.action, events.log);
    if (events.done) handleInstallEvent(events.action, events.done);
  }
}

/** 关掉某张卡片的失败状态块(纯前端状态,不影响任何 Rust 侧记录;app_log
 *  的失败痕迹仍在)。2026-10-07 round-2:置 hidden 而非删条目 —— 条目留作
 *  tombstone,Done 后迟到的 Log 仍被终态守卫拦下(删条目会让迟到 Log
 *  重建幻影 running)。 */
export function dismissAgentTask(agentId: string): void {
  const prev = tasks[agentId];
  if (!prev || prev.hidden) return;
  setTasks({ ...tasks, [agentId]: { ...prev, hidden: true } });
}

/** 面板打开(mount)时的成功块清理(2026-10-07 round-1):已完成的成功条目
 *  置 hidden(渲染侧隐藏);失败块保留(可 dismiss,且带诊断信息)。
 *  round-2:隐藏而非删除 —— tombstone 护住迟到 Log 的终态守卫。 */
export function hideSucceededAgentTasks(): void {
  let changed = false;
  const next = { ...tasks };
  for (const [k, v] of Object.entries(tasks)) {
    if (!v.running && v.success === true && !v.hidden) {
      next[k] = { ...v, hidden: true };
      changed = true;
    }
  }
  if (changed) setTasks(next);
}

// ─── 常驻 Tauri 事件监听 ───────────────────────────────────────────────

function handleInstallEvent(action: AgentTaskAction, evt: InstallEvent): void {
  const prev = tasks[evt.agent_id];
  if (evt.operation_id && completedOperations.has(evt.operation_id)) return;
  const start = localStarts.get(evt.agent_id);
  if (start && evt.operation_id) {
    // 命令回包可能晚于事件。保存每个候选的最后一行和终态，确认操作 ID 后再归属。
    let events = start.events.get(evt.operation_id);
    if (!events) {
      if (start.events.size >= PENDING_OPERATION_LIMIT) return;
      events = { action };
      start.events.set(evt.operation_id, events);
    }
    if (events.action !== action || events.done) return;
    if (evt.kind === "done") events.done = evt;
    else events.log = evt;
    return;
  }
  if (prev?.running && prev.operationId && evt.operation_id && prev.operationId !== evt.operation_id) return;
  if (prev?.awaitingStart && prev.action !== action) return;
  if (evt.kind === "log") {
    // 2026-08-21 review:孙进程占管道 → reader 超时排空,Done 之后
    // 仍可能收到迟到 Log;终态以 Done 为准,迟到行不得打回 running。
    if (prev && prev.success !== undefined && !evt.operation_id) return;
    setTasks({
      ...tasks,
      [evt.agent_id]: {
        ...(prev?.running ? prev : undefined),
        identity: prev?.running ? prev.identity : Symbol(),
        running: true, line: evt.line, action, operationId: evt.operation_id ?? prev?.operationId,
      },
    });
    return;
  }
  if (evt.operation_id) {
    completedOperations.add(evt.operation_id);
    if (completedOperations.size > COMPLETED_OPERATION_LIMIT) {
      const oldest = completedOperations.values().next().value;
      if (oldest !== undefined) completedOperations.delete(oldest);
    }
  }
  setTasks({
    ...tasks,
    [evt.agent_id]: {
      identity: prev?.running ? prev.identity : Symbol(),
      awaitingStart: prev?.running ? prev.awaitingStart : undefined,
      running: false,
      line: prev?.line ?? "",
      success: evt.success,
      error: evt.error ?? null,
      action,
      operationId: evt.operation_id ?? prev?.operationId,
      command: prev?.running ? prev.command : undefined,
      outputTail: evt.output_tail,
      attempts: evt.attempts,
    },
  });
  for (const fn of Array.from(doneListeners)) fn(evt, action);
}

let ensurePromise: Promise<void> | null = null;

/** 注册 agents-install / agents-update / agents-uninstall 三个事件的常驻监听。
 *  进程级幂等(App boot 与 SettingsAgents mount 两处调用,后者兜测试与
 *  单组件直挂场景)。返回的 Promise 仅供测试/调用方等待注册完成。
 *  2026-10-12 发版 review round-1 F2:注册失败时清掉缓存再抛 —— 此前
 *  rejected promise 被永久缓存,后续调用永远拿到同一个 rejection
 *  (监听终身丢失),且 mount 侧不接 catch 每次产生 unhandled
 *  rejection;现在失败可自愈,下次调用自然重试。 */
export function ensureAgentTaskListener(): Promise<void> {
  if (!ensurePromise) {
    let listening = true;
    const receive = (action: AgentTaskAction) => ({ payload }: { payload: InstallEvent }) => {
      if (listening) handleInstallEvent(action, payload);
    };
    ensurePromise = Promise.allSettled([
      listen<InstallEvent>("agents-install", receive("install")),
      listen<InstallEvent>("agents-update", receive("update")),
      listen<InstallEvent>("agents-uninstall", receive("uninstall")),
    ]).then(async (registrations) => {
      const failure = registrations.find((registration) => registration.status === "rejected");
      if (!failure) return;
      listening = false;
      // Tauri 的注销函数实际异步执行。注销完成前复用同一个在途 Promise。
      await Promise.allSettled(registrations.map(async (registration) => {
        if (registration.status === "fulfilled") await registration.value();
      }));
      throw failure.reason;
    }).catch((e) => {
      ensurePromise = null;
      throw e;
    });
  }
  return ensurePromise;
}

/** 测试专用:清空任务表 / 订阅 / 幂等缓存(用例间隔离;listenMock 每例
 *  重置,ensure 缓存不跟着清的话后续用例永远拿不到新 handler)。 */
export function __resetAgentTaskStateForTests(): void {
  tasks = {};
  localStarts.clear();
  completedOperations.clear();
  version++;
  subscribers.clear();
  doneListeners.clear();
  ensurePromise = null;
}
