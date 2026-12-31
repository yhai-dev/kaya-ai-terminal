import { registerQueueTurnIdentity } from "./queueTurnIdentity";
// 2026-09-21(跨 Agent ToDoList 重设计,Task 5,spec §5/§6):派发引擎重做。
// 状态机收敛为 pending/running/failed 三态 —— done 不是状态,验收 pass
// 直接 removeAgentTodo + done toast;运行内 phase(dispatch/verify)只存
// activeTurn 运行时,不落盘。自动派发全部删除(dispatchMode/auto 分支、
// scheduleQueuedResweep、flipWatchedPreconditions 的 state 写入、
// setPreconditionMet 调用),时机改为「watcher busy→idle 边沿 或
// chat_finished 后 sweepTimingAsks → host 回合问用户 → 用户明确同意 →
// task_queue dispatch → dispatchAgentTodoNow」。
// settle 三钩子:chat_finished / stopAgent(llm.ts)/ runAgent 非 started
// 返回值(本模块自己消费)+ 各阶段 5min 超时。挂在 App.tsx 的
// tui:interaction 分发链(onTuiInteraction 是单例,禁止自行 listen)。
// T4 评审交接条款(强制):① 派发前核对目标 pane 的 agentId,防把
// kimi-code 的任务派给 codex 的 pane;② transition→running 前 paneId
// 必须已落定在 target 上(hasInFlight 按 paneId 判定)—— 由 store 的
// markAgentTodoRunning 原子完成;缺 target.paneId 的条目先经
// runningAgents 注册表解析,解析不到按 blocked 处理。
// 2026-09-22(决策链闭环 Task 6,spec 2026-09-22-todolist-decision-chain
// §3/§4):第三种回合 phase observe —— busy/idle 事件的 excerpt 记入
// 活动台账(activityLedger),观察回合(observe 起火入口,覆盖该 pane
// 全部未观察 pending 条目)让 LLM 对照台账判定 done/doing/unrelated;
// 结论经观察受理入口回填(done 核销 + toast,doing/unrelated 落
// observedByItem 不迁状态 —— 2026-10-10 起改经 notifyPerceiveVerdict
// 五值路由)。观察不迁状态、不烧 attempts / 派发冷却。
// 2026-09-22(Task 7,spec §5):台账下游消费接线 —— 时机决策包装
// maybeObserveOrAsk(doing 抑制 → 未观察先观察 → 观察过才问)取代
// askExecutionImpl 成为 sweepTimingAsks 与 busy→idle 边沿的入口;
// dispatchAgentTodoNow 过闸后读账(doing 拦截 toast)+ 兜底观察
// (未观察且台账有证据 → 先观察,派发挂 deferredDispatches 待 drain)。

// 2026-09-22(Task 8,spec §6):派发顺带授权 —— 点「派发」目标 pane 未授权
// terminal_write 时不再只 toast 拒绝:主动弹授权卡(controlGrantRequest)
// 并登记 pendingDispatchByPane,批准后 controlGrants.respondGrantRequest
// 分流回本引擎重走完整派发(断层 3 修复:裸补回合孤儿路径封死 —— 它会把
// 任务写进 pane 执行而队列停留 pending 无验收)。
// 2026-09-25(总指挥角色 Task 7,spec §4/§6):auto 直派 + reflect phase。
// maybeObserveOrAsk 末尾按 commanderConfirmMode 分流:auto 直派
// dispatchAgentTodoNow(全量闸序不变,no_grant 仍弹授权卡),ask 维持
// 时机询问。验收 fail / 上限未收敛触发反思回合(phase "reflect",覆盖
// failed 条目,读屏归因经 task_queue reflect 落账);auto 模式且非
// task_unclear 自动重试一次(autoRetriedAfterReflect 单发上限)。
// 验收 idle 闸收口(验收回合入口 busy/waiting 不发不烧)同日在
// 前一提交完成(2026-10-10 起该入口被 perceive 统一感知回合取代)。
// 2026-09-26(实时感知,spec 2026-09-26-todo-adopt-realtime-design):
// 接管 adopt —— pending → running 的第二条路径。kaya 没派发但观测到目标
// pane 在忙(terminal_write 直发等绕行派发的路径)时,create 落库后与
// busy 边沿两入口调 maybeAdoptAgentTodo 认领条目:不烧 attempts、回填
// paneId、记 adoptedFrom 触发来源、挂验收兜底;agent 退出归位对 adopted
// 条目不 +1;真实派发(markAgentTodoRunning)清接管标记升级为普通派发。
// 2026-10-10(感知底座,spec 2026-10-09-todo-perception-foundation
// §3/§4):verify/observe 合并为统一感知回合 perceive —— 一个回合同时
// 覆盖该 pane 的 running 条目 + 未观察 pending 条目;verdict 收敛为五值
// (completed/in_progress/failed/uncertain/unrelated),受理闸按**条目
// 状态**路由(notifyPerceiveVerdict);旧的验收次数硬上限随合并废止 ——
// 感知不收敛(uncertain / 无结论)由内存态 sensingStuck
// (SENSING_STUCK_MAX=5 / SENSING_STUCK_WINDOW_MS=30min,注入时钟)收敛
// 为 failed(sensing_failed),busy→idle 新证据边沿清零;环境阻断(无
// key / auth / 无付费)连续超 ENV_BLOCKED_WINDOW_MS → failed
// (env_blocked);completed 落 done 留痕(completeAgentTodo,推翻
// 「pass 即删」);reflect 触发点只剩 failed(agent_failed) 一类。
// 2026-10-15(跨机协同 Task 8,spec 2026-10-15-cross-device-coordination
// §4):派发目标解析跨机化 —— AgentTodo.target.deviceId 有值 = 远程目标。
// resolveDispatchGate 远程分支:device online(peerSync 设备缓存)∧ 目标
// agent 在该设备 hello 清单内 ∧ 有 remote: 实例(或 hello 清单兜底,
// tabId 缺省由执行端 failed 回帧收口);新闸因 device_offline /
// device_no_agent。dispatchAgentTodoNow 远程分支不弹本机授权卡、不走
// agentCommand / runAgent —— 直接 peerDispatch,执行态经 task_state 帧
// 回流(notifyPeerTaskState,注册在 peerSync 的 onPeerTaskState 单槽):
// denied → 回 pending 不烧 attempts;failed / agent_exited →
// failed(agent_failed);verdict 五值路由进 notifyPerceiveVerdict(远程
// 条目豁免「perceive 回合在途」受理闸 —— 感知发生在执行端)。
// handleQueueInteraction 不消费远程事件(结构保证 + 防御性 guard)。
// 2026-10-16(跨机协同 Task 9,断线语义):AgentTodo.remoteLink 记录与执行
// 设备的链路观测(up/down + downSince)。三条链路:① 设备离线(peerSync
// bye 路径,含 Rust 合成的 presence-离线/本端断连 bye)→
// markDeviceTodosLinkDown(running 条目标 down,state 不动,UI 显示
// 「重连中」);② hello 到达 → reconcileDeviceTodos 对该设备 link down 的
// 条目逐条发 task_control query 对账:回 running/idle/dispatched → 恢复
// running + link up(**不重新 dispatch**,防重复执行);回 pending_grant
// (授权待决、文本未写入,2026-10-16 I-3b)→ 保持 pending、仅恢复 link
// up,绝不 restore running;回 agent_exited/failed → failed(target_gone)
// 死 pane 归途;超时/发送失败
// → 保持 down 等下一轮;③ boot 归一(reconcileTodoList):远程 running
// 不再无条件报废归 pending —— 标 down + 归 pending 后立即发 query 对账,
// 对端不在线则滞留 pending+down。query 应答经 peerSync task_state 单槽的
// waiter 优先消解(不回放进正常 task_state 路由,防 target_gone 被错记
// agent_failed;**带 verdict 的帧例外放行** —— task_state 无 correlation
// id,对账窗口内对端恰好收工的结论帧不是 query 应答,吞掉会让完成结论
// 永远落不了 done,fix round 1 Major 1)。对账窗口内(link down 起
// ≤ PEER_QUERY_TIMEOUT_MS 或 query 在飞)禁止重派 —— 闸因 reconciling,
// 防双执行,超时自动解除(fix round 1 Major 2)。
// 2026-10-16(fix round 2):① Important 1 —— pending_grant 对账链的
// dispatched 接力帧对 pending 远程条目走 restoreRemoteRunning 同款恢复
// (修「授权批准后条目滞留 pending 可重派 → 双执行」);② Important 2 ——
// link down→up 自愈只覆盖 running 条目(pending+down 只由 reconcile 决策
// 翻 up,迟到帧不得绕过 reconciling 闸);同 taskId 并发 query 复用在飞
// promise,不再覆盖 waiter。

import i18n from "i18next";
import {
  flushPersistedState,
  flushPersistedStateDurable,
  matchesRemoteDispatchSnapshot,
  remoteAttemptsEqual,
  useStore,
  type AgentTargetBinding,
  type AgentTodo,
  type AgentTodoRemoteAttempt,
  type AgentTodoState,
  type AgentTodoFailCause,
  type RemoteTodoDispatchSnapshot,
} from "./store";
import {
  agentStatusSnapshot,
  controlGrantRequest,
  appendAppLog,
  taskRepoDigest,
  agentCommand,
  type TuiInteractionPayload,
} from "./tauri";
import {
  beginAgentStatusSnapshot,
  getRunningAgent,
  listRunningAgents,
  parseRemotePaneId,
  type RunningAgentInfo,
} from "./runningAgents";
import { getPtyHostStatus } from "./ptyHostState";
import { isTerminalOnlyAgent } from "./antigravity";
import {
  isGranted,
  invalidateGrantMirror,
  hasPendingGrantRequest,
  healGrantMirrorFromRust,
  handleControlGrantRequest,
  type PeerGrantResolvedPayload,
} from "./controlGrants";
import { entitlementFriendlyText, isEntitlementError, useAuth, snapshotHasPaidAccess } from "./auth";
import { hasUsableChatCredential } from "./modelStatus";
import { toast } from "./toast";
import { peerAgentWrite, PEER_WRITE_TEXT_MAX_BYTES, type PeerErrorCode } from "./peer";
import { listPeerDevices, onPeerLiveAgentEvent, onPeerRemotePaneExit, peerDeviceLabel } from "./peerSync";
import { formatAgentLabel } from "./agentIdentity";
import { LEGACY_WRITE_DENIED, requireLegacySchedulingWriter, requireRemoteTodoWriter } from "./legacySchedulingGate";
import { applyUserInputGuard } from "./userInputGuard";
import {
  DISPATCH_COOLDOWN_MS, MAX_ATTEMPTS, VERIFY_SETTLE_DELAY_MS,
  DISPATCHED_RECONCILE_MS, DISPATCH_SETTLE_TIMEOUT_MS,
  SENSING_STUCK_MAX, SENSING_STUCK_WINDOW_MS, ENV_BLOCKED_WINDOW_MS,
  PERCEIVE_MIN_INTERVAL_MS, PERCEIVE_SETTLE_TIMEOUT_MS,
  OBSERVED_DOING_TTL_MS, REFLECT_SETTLE_TIMEOUT_MS,
  hasInFlight, dispatchBlockReason, findLocalDispatchAgent,
  buildDispatchPrompt, buildPerceivePrompt, buildReflectPrompt,
  buildReportPrompt, REPORT_SELF_REPORT_TIMEOUT_MS,
  type DispatchBlockReason,
} from "./handoffQueueCore";
import {
  recordActivity, ledgerEntries, clearPaneLedger, __resetActivityLedgerForTests,
} from "./activityLedger";

export interface ActiveQueueTurn {
  paneId: string;
  itemId: string;
  conversationId: string;
  phase: "dispatch" | "perceive" | "reflect" | "report";
}

let activeTurn: (ActiveQueueTurn & {
  wroteOk: boolean;
  grantRequested: boolean;
  /** fire 前的绑定快照:settle(成功路径)时还原(实现注)。 */
  prevBinding: AgentTargetBinding | null;
  /** fire 前的便签快照:与 prevBinding 同快照同还原(2026-09-21 R2)。 */
  prevNote: string | null;
  settleTimer: ReturnType<typeof setTimeout> | null;
  /** perceive 回合覆盖的条目集合(2026-10-10,原 observeItemIds):
   *  非 perceive 回合置 []。 */
  perceiveItemIds: string[];
  /** 本轮已给过任意 verdict 的条目(2026-10-10):settle 时对没给结论的
   *  running 条目补记一次 stuck,给了(哪怕非法组合被路由忽略)不重复记。 */
  perceiveSettled: Set<string>;
  /** report 回合覆盖的 pane 集合(2026-10-10,spec §6):settle 时逐个触发
   *  perceive(§4.1 触发③);非 report 回合置 []。 */
  reportPaneIds: string[];
  /** 本地旧调度回合捕获的 legacy writer_epoch，跨 await/settle/verdict 防 ABA 写穿。 */
  writerEpoch?: number;
}) | null = null;
registerQueueTurnIdentity(() => activeTurn);
const lastDispatchAt = new Map<string, number>();
// 延迟派发(2026-09-21 发版 R3 F1/F2):LLM 在确认回合内调 task_queue
// dispatch / 用户在流式中点「派发」时,runAgent 必返 busy(回合在飞),
// 旧行为静默回滚且瞬态 running 清掉 askedAt → settle 立即重新询问,
// 「确认 → 回滚 → 重问」死循环。改为 busy 时登记、settleQueueTurn 收尾
// 后 drain;登记期间条目不动(仍在 pending、askedAt 保留),不会重问。
const deferredDispatches = new Set<string>(), autoDeferred = new Set<string>(), perceiveSnap = new WeakMap<object, Map<string, string>>(), autoPendingDispatch = new Map<string, string>(), autoGrantIds = new Set<string>(), autoTurns = new WeakSet<object>();
// drain 重登记的 toast 抑制(2026-10-10 round 2 review Minor #4):
// settle 的 drain 撞回合占位(本 settle 刚起火的 reflect 等)时条目
// 重新登记 deferred —— 登记理由与此前完全相同,同一 settle 内不再
// 重复 toast dispatchDeferred(纯噪音,下一轮 settle 自愈)。仅 drain
// 循环的同步窗口内非空(dispatchAgentTodoNow 的 busy 分支在首个
// await 之前同步执行,必然落在这个窗口里)。
let drainSuppressToast: ReadonlySet<string> | null = null;
// 测试隔离代际(v2.3.4 review2 复盘):reset 递增;在途 fireTurn 链在
// 下一个 await 检查点发现代际变了即静默放弃并回滚 —— 否则上一用例
// settle 排的迟到兜底会在下一用例窗口里继续走闸、记冷却、调 runAgent,
// 污染新用例。生产路径代际永不变,成本是一次整数比较。
let dispatchEpoch = 0;
// 感知兜底定时器(每条目一对):5s 直验(pane 当前 idle 才挂,B-6:
// waiting 是干到一半停在确认画面,不触发)+ 2 分钟 reconcile 长兜底。
const verifyReconcileTimers = new Map<string, ReturnType<typeof setTimeout>>();
const verifyDirectTimers = new Map<string, ReturnType<typeof setTimeout>>();

export type PerceiveVerdict = "completed" | "in_progress" | "failed" | "uncertain" | "unrelated";

// 感知不收敛记账(2026-10-10,spec §3.2):uncertain / 无结论回合累计,
// 内存态(与旧 verifyAttempts 同生命周期先例),达 5 次或首 stuck 起 30min
// → failed(sensing_failed);busy→idle 新证据边沿清零(新一轮感知)。
const sensingStuckByItem = new Map<string, { count: number; firstStuckAt: number }>();
// 环境阻断计时(spec §3.3):perceive 回合连续被环境闸(无 key / auth)
// 拦回,首阻断起超 ENV_BLOCKED_WINDOW_MS → failed(env_blocked);回合真
// 发出即清。
const envBlockedSinceByItem = new Map<string, number>();
// 感知防抖(perceive 吸收原 observe 防抖职责):paneId → ts。
const lastPerceiveAt = new Map<string, number>();
// 乱序早到的跨机 Todo 授权终态缓存（先于 peerAgentWrite NeedGrant 返回到达）：
// 按完整五元组 (grant_id, device_id, pane_id, agent_id, generation) 建键，有界短 TTL。
const EARLY_TODO_GRANT_LIMIT = 128;
const EARLY_TODO_GRANT_TTL_MS = 60_000;
const earlyResolvedTodoGrants = new Map<
  string,
  { payload: PeerGrantResolvedPayload; deviceId: string; recordedAt: number }
>();

function earlyTodoGrantKey(
  grantId: string,
  deviceId: string,
  paneId: string,
  agentId: string,
  generation: string,
): string {
  return JSON.stringify([grantId, deviceId, paneId, agentId, generation]);
}

function pruneEarlyResolvedTodoGrants(now = queueNow()): void {
  for (const [key, entry] of earlyResolvedTodoGrants) {
    if (now - entry.recordedAt > EARLY_TODO_GRANT_TTL_MS) {
      earlyResolvedTodoGrants.delete(key);
    }
  }
}

function recordEarlyResolvedTodoGrant(payload: PeerGrantResolvedPayload): void {
  const now = queueNow();
  pruneEarlyResolvedTodoGrants(now);
  const key = earlyTodoGrantKey(
    payload.grant_id,
    payload.device_id,
    payload.pane_id,
    payload.agent_id,
    payload.generation,
  );
  const existing = earlyResolvedTodoGrants.get(key);
  if (
    existing &&
    existing.payload.resolution.status !== "approved" &&
    payload.resolution.status === "approved"
  ) {
    return;
  }
  if (existing) earlyResolvedTodoGrants.delete(key);
  while (earlyResolvedTodoGrants.size >= EARLY_TODO_GRANT_LIMIT) {
    const oldest = earlyResolvedTodoGrants.keys().next().value;
    if (oldest === undefined) break;
    earlyResolvedTodoGrants.delete(oldest);
  }
  earlyResolvedTodoGrants.set(key, {
    payload,
    deviceId: payload.device_id,
    recordedAt: now,
  });
}

function takeEarlyResolvedTodoGrant(
  grantId: string,
  deviceId: string,
  paneId: string,
  agentId: string,
  generation: string,
): PeerGrantResolvedPayload | undefined {
  pruneEarlyResolvedTodoGrants();
  const key = earlyTodoGrantKey(grantId, deviceId, paneId, agentId, generation);
  const entry = earlyResolvedTodoGrants.get(key);
  if (!entry) return undefined;
  earlyResolvedTodoGrants.delete(key);
  return entry.payload;
}

function formatPromptPaneRef(paneId: string): string {
  const parsed = parseRemotePaneId(paneId);
  return parsed ? `${parsed.tabId} (device_id=${parsed.deviceId})` : paneId;
}
// 注入时钟(时序三反模式 §1):stuck/env_blocked 阈值断言由时钟推导,
// 不写绝对墙钟。null = 复位回 Date.now。注意必须是惰性包装
// (() => Date.now())—— 直接捕获 Date.now 会在 vi.useFakeTimers()
// 替换 Date 后仍指向模块加载时的真实时钟。
let queueNow: () => number = () => Date.now();
export function __setQueueClockForTests(now: (() => number) | null): void {
  queueNow = now ?? (() => Date.now());
}
// 感知不明徽标数据源(TodoDock 用):版本号 + 订阅,照 runningAgents 范式。
let sensingVersion = 0;
const sensingSubscribers = new Set<() => void>();
export function subscribeQueueSensing(fn: () => void): () => void {
  sensingSubscribers.add(fn);
  return () => { sensingSubscribers.delete(fn); };
}
export function queueSensingVersion(): number {
  return sensingVersion;
}
export function sensingStuckCount(itemId: string): number {
  return sensingStuckByItem.get(itemId)?.count ?? 0;
}
function bumpSensingVersion(): void {
  sensingVersion += 1;
  for (const fn of [...sensingSubscribers]) fn();
}
// 时机询问 dedup:itemId → 询问 ts。条目离开 pending(派发 / 失败 /
// 删除 / retry 经 failed)时由下方 store 订阅清除 —— retry 后重新获得
// 一次询问机会。
const askedAt = new Map<string, number>();
// busy 电平(2026-09-21 fix round 1 语义保留):边沿判定不看相邻事件
// kind(kimi-code 工作中 context% 变化推 StatusUpdate 且同轮先于 Idle,
// busy→status_update*→idle 是生产常态),而看 busy 电平是否被 idle 收口。
// busy 置 true;idle 且电平 true → busy→idle 边沿;agent_exited 清 false
// (退出前的 busy 不与复活后的 idle 拼假边沿);waiting / resolved /
// status_update / agent_appeared 不动电平。只读事件 kind,不读屏。
const busyLevelByPane = new Map<string, boolean>();
// 自报 adopt 抑制(2026-10-10 round 7 I-3):fireProgressReport 写自报
// 指令前登记 paneId;busy 边沿的 adopt 循环跳过 Set 内 pane(自报是
// kaya 自己制造的活动,不是「工作已在进行」);idle / agent_exited 事件
// 解除(见 handleQueueInteraction 电平记账点),写自报失败立即解除。
const selfReportSuppress = new Set<string>();
// 观察落账(2026-09-22 spec §4.3):itemId → 观察结论与「本轮已观察」标记。
// 内存态,条目离开 pending 由下方 store 订阅连带清除。
const observedByItem = new Map<string, { state: "doing" | "unrelated"; ts: number }>();
const observeDoneAt = new Map<string, number>();
// 授权顺带派发登记(spec §6.2,Task 8 接线):paneId → itemId。写入点:
// dispatchAgentTodoNow 的 no_grant 分支与 settleTurnOutcome 的
// grantRequested 分支;消费点:controlGrants.respondGrantRequest 分流
// (takePendingDispatch / clearPendingDispatch);pane 死亡由
// normalizeTodoListOnAgentExit 连带清;条目离开队列由下方 store 订阅
// 按值连带清(2026-09-23 终审 I-1)。
const pendingDispatchByPane = new Map<string, string>();
// 反思登记(2026-09-25 commander spec §6.1;2026-10-10 起触发点只剩
// failed(agent_failed) 一类):failed 结论到达时 perceive 回合仍占
// activeTurn,不能当场起火 —— 登记后由 settleQueueTurn 收尾
// (drain 之前)逐个取出。
// 2026-10-10 review Minor #1:单槽改 FIFO 队列(去重)—— 一个 perceive
// 回合覆盖多条目时,后到的 failed verdict 不再覆盖先到的登记;settle
// 逐个消费,activeTurn 互斥决定每个 settle 至多起火一个 reflect,其余
// 挂回队列由后续 settle 消费。
const pendingReflectItems: Array<{ itemId: string; writerEpoch?: number }> = [];
function enqueueReflect(itemId: string, writerEpoch?: number): void {
  if (!pendingReflectItems.some((e) => e.itemId === itemId)) {
    pendingReflectItems.push({ itemId, writerEpoch });
  }
}

// 时机询问 dedup 与观察落账的生命周期跟随条目状态:离开 pending 即清
// (模块级订阅;Map 小,遍历成本可忽略)。条目被删除时感知侧两个 Map
// 一并清(2026-09-21 R2 Nit:removeAgentTodo 不经引擎,运行时记账
// 此前残留到会话结束)。
useStore.subscribe((s, prev) => {
  if (
    askedAt.size === 0 && observedByItem.size === 0 && observeDoneAt.size === 0 &&
    sensingStuckByItem.size === 0 && envBlockedSinceByItem.size === 0 &&
    pendingDispatchByPane.size === 0 && pendingReportPanes.size === 0
  ) return;
  for (const t of s.todoList) if (t.state === "running" && prev.todoList.find((p) => p.id === t.id)?.state !== "running" && sensingStuckByItem.delete(t.id)) bumpSensingVersion(); for (const map of [askedAt, observedByItem, observeDoneAt]) {
    for (const id of [...map.keys()]) {
      const item = s.todoList.find((t) => t.id === id);
      if (!item || item.state !== "pending") map.delete(id);
    }
  }
  for (const map of [sensingStuckByItem, envBlockedSinceByItem]) {
    for (const id of [...map.keys()]) {
      if (!s.todoList.some((t) => t.id === id)) map.delete(id);
    }
  }
  // 授权顺带派发登记按值清(2026-09-23 终审 I-1):登记后条目离开
  // pending(观察核销 / 手动删除 / 经其它路径先行派发)时登记即失效 ——
  // 否则批准分流(takePendingDispatch)拿到死 id,dispatchAgentTodoNow
  // 对不存在 / 非 pending 条目静默 return,裸补回合也被跳过,「点了
  // 允许,什么回合都没起」。
  for (const [paneId, itemId] of [...pendingDispatchByPane]) {
    const item = s.todoList.find((t) => t.id === itemId);
    if (!item || item.state !== "pending") pendingDispatchByPane.delete(paneId);
  }
  // 授权顺带汇报登记按 pane 清(2026-10-10 round 2 review Important #1,
  // 与上行派发登记同款):授权卡未决策期间该 pane 的 pending/running 条目
  // 全部离场(删除 / 核销 / unpin)时登记即失效 —— 否则悬挂登记会被后续
  // 同 tab 无关授权卡的批准误消费(takePendingReport 命中 → 补跑汇总,
  // coding 开且已授权时把「请汇报进展」写进用户 agent 输入行)。
  for (const paneId of [...pendingReportPanes]) {
    const hasItem = s.todoList.some(
      (t) => t.target.paneId === paneId && (t.state === "pending" || t.state === "running"),
    );
    if (!hasItem) pendingReportPanes.delete(paneId);
  }
});

// coding 关闭边沿 → 主动汇总(spec §6 触发②):prev true → curr false 且
// 存在 pending/running 条目时触发一次;顶栏 / 菜单(及任何直写
// setCodingMode(false) 的路径)都收敛到 store.codingMode 翻转,
// 一处订阅全覆盖。
let prevCodingModeForReport = useStore.getState().codingMode;
useStore.subscribe((s) => {
  if (prevCodingModeForReport && !s.codingMode) {
    const hasWork = s.todoList.some((t) => t.state === "pending" || t.state === "running");
    if (hasWork) {
      // .catch(round 11):占位前段的极端 reject 不冒 unhandled 噪音
      // (回合本体已在 fireReportTurn 内 try/catch)。
      void fireProgressReport("coding_off")
        .catch((e) => console.error("[queue] progress report failed", e));
    }
  }
  prevCodingModeForReport = s.codingMode;
});

export function getActiveQueueTurn(): ActiveQueueTurn | null {
  return activeTurn
    ? { paneId: activeTurn.paneId, itemId: activeTurn.itemId, conversationId: activeTurn.conversationId, phase: activeTurn.phase }
    : null;
}

// 首次 authority await 前同步占位；与 running 持久状态共同保护远程目标。
const remoteDispatchOwners = new Map<string, string>();

/** cutover 不能跨过在飞的旧任务回合、自报或远程派发（含回滚与在途发送）。 */
export function legacySchedulingBusy(): boolean {
  return (
    activeTurn !== null ||
    reportGuardOwner !== null ||
    remoteDispatchOwners.size > 0 ||
    useStore.getState().todoList.some((t) => t.remoteAttempt?.status === "sending")
  );
}

export function __resetTimingAskForTests(): void {
  askedAt.clear();
}

/** 测试钩子:当前挂起的 reflect 登记队列(FIFO,R2 三态化的挂回/丢弃
 *  断言用)。 */
export function __pendingReflectForTests(): string[] {
  return pendingReflectItems.map((e) => e.itemId);
}

export function __resetHandoffDispatchForTests(): void {
  if (activeTurn?.settleTimer) clearTimeout(activeTurn.settleTimer);
  activeTurn = null;
  remoteDispatchOwners.clear();
  lastDispatchAt.clear();
  busyLevelByPane.clear();
  selfReportSuppress.clear();
  sensingStuckByItem.clear();
  envBlockedSinceByItem.clear();
  lastPerceiveAt.clear();
  queueNow = () => Date.now();
  askedAt.clear();
  deferredDispatches.clear(); autoDeferred.clear(); autoPendingDispatch.clear(); autoGrantIds.clear();
  observedByItem.clear();
  observeDoneAt.clear();
  pendingDispatchByPane.clear();
  pendingReflectItems.length = 0;
  earlyResolvedTodoGrants.clear();
  pendingReportPanes.clear();
  reportDeferredUnsub?.();
  reportDeferredUnsub = null;
  reportDeferred = null;
  reportGuardOwner = null;
  __resetActivityLedgerForTests();
  for (const t of verifyReconcileTimers.values()) clearTimeout(t);
  verifyReconcileTimers.clear();
  for (const t of verifyDirectTimers.values()) clearTimeout(t);
  verifyDirectTimers.clear();
  dispatchEpoch += 1;
}

/** 授权批准分流(controlGrants.respondGrantRequest 用,2026-09-22 Task 8):
 *  取出并清除该 pane 的待派发条目。 */
export function takePendingDispatch(paneId: string): string | undefined {
  const id = pendingDispatchByPane.get(paneId); pendingDispatchByPane.delete(paneId); if (id && autoPendingDispatch.get(paneId) === id) { autoPendingDispatch.delete(paneId); autoGrantIds.add(id); } return id;
}

/** 授权拒绝分流(controlGrants.respondGrantRequest 用):只清登记,条目
 *  保持 pending 等用户手动处理。 */
export function clearPendingDispatch(paneId: string): void {
  pendingDispatchByPane.delete(paneId); autoPendingDispatch.delete(paneId);
}

/** 登记待派发(spec §6.2):同 pane 已有不同条目的登记 = 覆盖,toast 告知
 *  原承诺被替换(2026-09-23 发版 review m-1:静默覆盖会让用户看到的
 *  「授权后自动派发」承诺无声落空)。 */
function registerPendingDispatch(paneId: string, itemId: string, auto = false): void { const prev = pendingDispatchByPane.get(paneId); if (prev && prev !== itemId) toast.info(i18n.t("chat:queue.grantReplaced")); pendingDispatchByPane.set(paneId, itemId); if (auto) autoPendingDispatch.set(paneId, itemId); else autoPendingDispatch.delete(paneId); }

/** tool_call_completed 观察钩子:join 自 listener 的 pendingToolCallMeta。 */
export function noteQueueToolCall(toolName: string | null, ok: boolean, expectedTurn?: object | null): void {
  if (expectedTurn !== undefined && activeTurn !== expectedTurn) return;
  if (activeTurn && toolName === "terminal_write" && ok) activeTurn.wroteOk = true;
}

/** 队列回合内弹出授权卡(B-8):本轮派发判未落定 —— settle 回 pending
 *  且不烧 attempts;卡片本身照常,批准后经 respondGrantRequest 解除。 */
export function noteQueueGrantRequested(paneId: string): void {
  if (activeTurn && activeTurn.paneId === paneId) activeTurn.grantRequested = true;
}

/** App.tsx 与 peerSync 实时交互事件共用分发链挂点。 */
export async function handleQueueInteraction(evt: TuiInteractionPayload): Promise<void> {
  const paneBusy = busyLevelByPane.get(evt.tab_id) === true;
  if (evt.kind === "busy") {
    busyLevelByPane.set(evt.tab_id, true);
  } else if (evt.kind === "agent_exited") {
    busyLevelByPane.set(evt.tab_id, false);
    // pane 死亡:自报 adopt 抑制连同清(与 busyLevel 生命周期一致)。
    selfReportSuppress.delete(evt.tab_id);
  } else if (evt.kind === "idle") {
    busyLevelByPane.set(evt.tab_id, false);
    // 自报落屏(idle)= 自报引起的 busy 已收口:解除 adopt 抑制
    // (2026-10-10 round 7 I-3)。与 busyLevel 在同一事件点更新,不另开
    // 生命周期;若 agent 始终不闲,抑制保留(adopt 保守偏严,等 idle)。
    selfReportSuppress.delete(evt.tab_id);
  }
  // waiting / resolved / status_update / agent_appeared:不动电平。
  // 活动台账(2026-09-22 spec §3):busy/idle 的 excerpt 在证据新鲜的时刻
  // 滚动落账,感知回合(firePerceiveTurn)拿它当判定输入。
  if (evt.kind === "busy" || evt.kind === "idle") {
    recordActivity(evt.tab_id, evt.kind, evt.excerpt);
  }
  // 授权镜像保守失效(B-8):agent 重启后 Rust 侧授权已随 pid 失效。
  // 只清镜像、不动 deferred resume(2026-10-23 review round-6 阻塞 1):
  // 后者是会话级锚定(在原会话里请 LLM 重试那次被暂停的写入),与 pid
  // 无关;这里改用 removeGrant 会让「回合结束后自动继续」的承诺无声作废。
  if (evt.kind === "agent_exited" || evt.kind === "agent_appeared") {
    invalidateGrantMirror(evt.tab_id);
    if (evt.kind === "agent_exited") {
      // 目标 agent 死亡时其 running 条目必须归位 —— 否则永远等不到
      // Idle、验收回合无人受理,条目永久滞留「执行中」。
      await normalizeTodoListOnAgentExit(evt.tab_id);
    }
    return;
  }
  const paneId = evt.tab_id;
  const localAgentId = parseRemotePaneId(paneId) ? undefined : (evt.agent_id || undefined);
  const st = useStore.getState();
  // 接管(2026-09-26,spec 2026-09-26-todo-adopt-realtime §4.2):busy 电平
  // 0→1 边沿时,与本 pane 相关的 pending 条目认领为 running —— kaya 没
  // 派发这份工作,但工作已在进行;状态机承认事实并接管验收生命周期
  // (adopt 后条目退出时机询问视野,idle 时走既有 running 验收路径)。
  // 自报抑制(2026-10-10 round 7 I-3):busy 来自 fireProgressReport 写入
  // 的自报指令时跳过 adopt —— 那是 kaya 自己制造的活动,接管会让未派发
  // 任务静默退出时机询问池,并被后续 perceive stuck 累积误杀
  // (sensing_failed)。抑制在写自报前登记,idle/agent_exited 解除。
  if (evt.kind === "busy" && !paneBusy && !selfReportSuppress.has(paneId)) {
    for (const item of st.todoList) {
      if (item.state !== "pending") continue;
      if (matchesTodoSignalPane(item, paneId, localAgentId)) await maybeAdoptAgentTodo(item);
    }
  }
  const current = useStore.getState();
  // 观察重判(spec §4.3 实现注 + §5.3,2026-09-22 fix round 1):busy→idle
  // 边沿清掉该 pane 覆盖条目的观察结论(observedByItem)与「本轮已观察」
  // 标记(observeDoneAt)—— 屏幕证据与台账已刷新,本轮重判。doing 抑制
  // 随之解除:抑制判定排在感知分支之前,不清结论会让一次误判 doing 把
  // 询问与手动派发压住整个 TTL(10min)。三 Map 取并集遍历:obs 在
  // notifyPerceiveVerdict 时落账、observeDoneAt 在 settle 才落,边沿可能
  // 落在两者之间。非边沿(无 busy 前导的 idle)不清,防同轮连环感知。
  // 2026-10-10 fix round 1(评审 Important #1):门与并集必须并入
  // sensingStuckByItem —— stuck 只挂在 running 条目上,而模块级订阅会把
  // 非 pending 条目的 observeDoneAt 条目随时清掉;不并入则 running 条目
  // 的 stuck 在新证据边沿永不清零,推进中的任务会被 sensing_failed 误杀。
  if (evt.kind === "idle" && paneBusy && (observeDoneAt.size > 0 || observedByItem.size > 0 || sensingStuckByItem.size > 0)) {
    for (const id of new Set([...observeDoneAt.keys(), ...observedByItem.keys(), ...sensingStuckByItem.keys()])) {
      const item = current.todoList.find((t) => t.id === id);
      if (!item) continue; // 已删除:由上方订阅清理
      if (matchesTodoSignalPane(item, paneId, localAgentId)) {
        observedByItem.delete(id);
        observeDoneAt.delete(id);
        // busy→idle 新证据到达 → 新一轮感知,清 stuck 计数(spec §3.2)。
        if (sensingStuckByItem.delete(id)) bumpSensingVersion();
      }
    }
  }
  for (const item of current.todoList) {
    // running 条目:任何 idle 事件(不要求 busy 前导)都是感知窗口(B-6
    // 只用 idle,不用 waiting)。
    if (item.state === "running" && item.target.paneId === paneId && evt.kind === "idle") {
      void firePerceiveTurn(paneId);
      continue;
    }
    // 等待派发的任务从匹配的 busy→idle 边沿进入感知或时机询问。
    if (
      item.state === "pending" &&
      evt.kind === "idle" &&
      paneBusy &&
      matchesTodoSignalPane(item, paneId, localAgentId)
    ) {
      maybeObserveOrAsk(item);
    }
  }
}

/** boot 归一(spec §6):本机进程死时回合必然中断 —— 本机条目所有
 *  running → pending,不 bump attempts(重启不算失败),并清理本机实例
 *  指针与 watchPaneId。
 *  远程条目(PR #223 #15):本机重启不影响对端执行,决不可回退为 pending +
 *  清钉(否则重启后会被自动或误点重复派发)—— 转为 failed(sensing_failed)
 *  并附明确提示文案、保留 target.deviceId / target.paneId 归属，阻断一切
 *  自动重派，待用户查看对端后决定「重新观察 / 标记完成 / 删除」。 */
export async function reconcileTodoList(opts: { normalizeOnRestart?: boolean } = {}): Promise<void> {
  if (!opts.normalizeOnRestart) return;
  const st = useStore.getState();
  const remoteUnknownReason = i18n.t("chat:queue.remoteRestartUnknownReason");
  const localHostedExitedReason = i18n.t("chat:queue.localHostedAgentExitedReason");
  const hostStatus = getPtyHostStatus();
  const hostedActive = hostStatus.mode !== "in_process";
  const survivingPanes = new Set(hostedActive ? hostStatus.live_pane_ids : []);
  const liveAgents = hostedActive ? hostStatus.live_pane_agents : {};
  const keptRunningLocal: Array<{ itemId: string; paneId: string }> = [];
  const preservedFailedPaneIds = new Set<string>();

  for (const item of st.todoList) {
    if (item.state === "running") {
      if (item.target.deviceId) {
        await st.transitionAgentTodo(item.id, "failed", remoteUnknownReason, "sensing_failed");
      } else {
        const paneId = item.target.paneId;
        if (paneId && survivingPanes.has(paneId)) {
          if (liveAgents[paneId] === item.target.agentId) {
            // 托管重启保活：目标 pane 与对应前景 Coding Agent 仍存活，保持 running 并重挂感知。
            keptRunningLocal.push({ itemId: item.id, paneId });
          } else {
            // 托管 pane 存活但 Agent 已退出前景：落 failed(sensing_failed) 并保留 target.paneId。
            await st.transitionAgentTodo(
              item.id,
              "failed",
              localHostedExitedReason,
              "sensing_failed",
            );
            preservedFailedPaneIds.add(item.id);
          }
        } else {
          await st.transitionAgentTodo(item.id, "pending");
        }
      }
    } else if (
      item.state === "pending" &&
      item.target.deviceId &&
      (item.remoteLink?.linkState === "down" || Boolean(item.remoteAttempt))
    ) {
      if (!item.target.paneId && item.remoteAttempt?.paneId) {
        await st.repinAgentTodoPane(item.id, item.remoteAttempt.paneId);
      }
      await st.transitionAgentTodo(item.id, "failed", remoteUnknownReason, "sensing_failed");
    }
  }
  const latest = useStore.getState().todoList;
  const localTargets = new Map(
    latest.filter((item) => !item.target.deviceId).map((item) => [item.id, item.target]),
  );
  if (localTargets.size > 0) {
    await st.patchAgentTodoList(
      (items) =>
        items.map((t) => {
          if (t.target.deviceId || localTargets.get(t.id) !== t.target) return t;
          const targetPane = t.target.paneId;
          const watchPane = t.watchPaneId;
          const keepTargetPane =
            t.state === "running" ||
            preservedFailedPaneIds.has(t.id) ||
            (t.state === "failed" &&
              t.failCause === "sensing_failed" &&
              targetPane !== undefined &&
              survivingPanes.has(targetPane)) ||
            (targetPane !== undefined &&
              survivingPanes.has(targetPane) &&
              liveAgents[targetPane] === t.target.agentId);
          const keepWatchPane =
            (t.state === "running" || t.state === "pending") &&
            watchPane !== undefined &&
            survivingPanes.has(watchPane) &&
            (Boolean(liveAgents[watchPane]) ||
              (t.state === "running" && watchPane === targetPane));
          return {
            ...t,
            ...(keepTargetPane ? {} : { target: { agentId: t.target.agentId } }),
            watchPaneId: keepWatchPane ? t.watchPaneId : undefined,
          };
        }),
      undefined,
      "legacy",
    );
  }
  const remoteTargets = new Map(
    useStore.getState().todoList.filter((item) => Boolean(item.target.deviceId)).map((item) => [item.id, item.target]),
  );
  if (remoteTargets.size > 0) {
    await st.patchAgentTodoList(
      (items) =>
        items.map((t) => {
          if (!t.target.deviceId || remoteTargets.get(t.id) !== t.target) return t;
          return t.watchPaneId !== undefined ? { ...t, watchPaneId: undefined } : t;
        }),
      undefined,
      "remote",
    );
  }
  flushPersistedState();

  if (keptRunningLocal.length > 0) {
    const snapshotGuard = beginAgentStatusSnapshot();
    try {
      const entries = await agentStatusSnapshot();
      if (Array.isArray(entries)) snapshotGuard.apply(entries);
    } catch {
      // 补拉失败不影响 2 分钟兜底定时器重挂
    } finally {
      snapshotGuard.cancel();
    }
    const freshList = useStore.getState().todoList;
    for (const { itemId, paneId } of keptRunningLocal) {
      const cur = freshList.find((t) => t.id === itemId);
      if (cur?.state === "running" && cur.target.paneId === paneId) {
        schedulePerceiveFallback(paneId, itemId);
      }
    }
  }
}

/** agent 退出归位(spec §6):该 pane 的 running → pending 且 attempts+1
 *  (派发回合真实消耗过资源,与 dispatch 真失败同口径;归位后达
 *  MAX_ATTEMPTS 落 failed,原因文案按死亡路径由 exitReason 区分)。
 *  由 store 的 requeueAgentTodo 承载
 *  (transitionAgentTodo 无 patch 通道,ledger Ruling)。
 *  三个实例死亡出口共用:agent_exited 事件 / 关 pane(dropPaneAgentMirrors,
 *  watcher 对 tab-gone 不发 exited)/ reconnect(close_shell_session 同样
 *  不发 exited,2026-09-21 review F1)。 */
export async function normalizeTodoListOnAgentExit(paneId: string, exitReason: string = i18n.t("chat:queue.agentExited")): Promise<void> {
  // 死键清理(2026-09-21 review Nit):busy 电平按 pane 记账,pane 死亡后
  // 残留只剩无功能影响的死键(agent_exited 路径已在事件侧置 false)。
  busyLevelByPane.delete(paneId);
  // 自报 adopt 抑制同款死键清理(2026-10-10 round 8 M-4):与 busyLevel
  // 生命周期一致,关 pane / reconnect 两条死亡路径都走本函数。
  selfReportSuppress.delete(paneId);
  // 台账与授权顺带派发登记随 pane 死亡一并清(2026-09-22 spec §3/§6.2):
  // 三个实例死亡出口(事件 / 关 pane / reconnect)共用本函数,放这里全覆盖。
  clearPaneLedger(paneId);
  pendingDispatchByPane.delete(paneId);
  // 授权顺带汇报登记同款连带清(2026-10-10 round 2 review Important #1):
  // pane 死亡时未决策的授权卡此后被批准,takePendingReport 不得再命中。
  pendingReportPanes.delete(paneId);
  const isRemotePane = Boolean(parseRemotePaneId(paneId));
  const st = useStore.getState();
  let remoteTransitioned = false;
  for (const item of st.todoList) {
    const isRemoteItem = isRemotePane || Boolean(item.target.deviceId);
    if (
      isRemoteItem &&
      item.state === "pending" &&
      item.remoteAttempt?.paneId === paneId &&
      (item.remoteAttempt.status === "sending" ||
        item.remoteAttempt.status === "pending_grant")
    ) {
      clearItemRuntime(item.id);
      const failed = await markRemoteAmbiguousFailed(
        item.id,
        item.remoteAttempt,
        i18n.t("chat:queue.remoteExitUnknownReason"),
      );
      if (!failed) {
        const latest = useStore.getState().todoList.find((t) => t.id === item.id);
        if (latest?.state === "running" && latest.target.paneId === paneId) {
          const applied = await useStore.getState().transitionAgentTodo(
            item.id,
            "failed",
            i18n.t("chat:queue.remoteExitUnknownReason"),
            "sensing_failed",
          );
          if (applied) remoteTransitioned = true;
        }
      }
      continue;
    }
    if (item.target.paneId !== paneId || item.state !== "running") continue;
    clearItemRuntime(item.id);
    if (isRemoteItem) {
      const applied = await useStore.getState().transitionAgentTodo(
        item.id,
        "failed",
        i18n.t("chat:queue.remoteExitUnknownReason"),
        "sensing_failed",
      );
      if (applied) remoteTransitioned = true;
      continue;
    }
    // adopted 条目(2026-09-26 spec §6):接管从没消耗过派发,归位不烧
    // attempts(走通用原语而非 requeueAgentTodo),保留 adopted 标记 ——
    // 下次 busy 边沿可免费再接管;杜绝从未派发的条目撞 MAX_ATTEMPTS
    // 误 failed。
    if (item.adopted) {
      await st.transitionAgentTodo(item.id, "pending");
      continue;
    }
    await st.requeueAgentTodo(item.id);
    const after = useStore.getState().todoList.find((t) => t.id === item.id);
    if (after && after.attempts >= MAX_ATTEMPTS) {
      // spec §5 表:目标已退出/已关闭 → failed(target_gone)。
      await failItem(item.id, exitReason, "target_gone");
    }
  }
  if (remoteTransitioned) flushPersistedState();
  // 死 pane 修复(2026-09-21):实例指针随退出失效 —— 清掉该 pane 的
  // target.paneId(含刚归位/failed 的条目)与 watchPaneId。远程未知/在途
  // 条目由 store.unpinAgentTodoPane 保留 target.paneId 归属。
  await st.unpinAgentTodoPane(paneId);
}

/** 接管尝试(2026-09-26,spec 2026-09-26-todo-adopt-realtime §4):解析候选
 *  pane(watchPaneId ?? target.paneId ?? agentId 兜底),注册表确认「此刻
 *  在忙」才 adopt;成功即挂验收兜底 + 落 app_log。busy 边沿与
 *  queueMutations create 落库后共用本入口。
 *  兜底门槛(拍板①):该 agent 恰好一个运行实例才接管,多实例 = 有歧义,
 *  留 pending。attribution 边界:误判代价有界(多跑一次感知验收;
 *  uncertain 仅记 stuck 计数、unrelated 只对 pending 条目落观察账,
 *  不错删不烧次数),adoptedFrom 供误判率统计与 v2 excerpt 相关性校验。 */
export async function maybeAdoptAgentTodo(item: AgentTodo): Promise<boolean> {
  if (item.state !== "pending" || isTerminalOnlyAgent(item.target.agentId)) return false;
  // 远程条目(2026-10-15,Task 8)不走本机观测接管:adopt 的语义是
  // 「本机 watcher 观测到 pane 在忙」,远程 pane 的忙闲与结果由执行端
  // task_state 帧回流承担(且 adopt 会挂本地感知兜底,对远程 pane 空转)。
  if (item.target.deviceId) return false;
  const pinned = item.watchPaneId ?? item.target.paneId;
  let paneId: string;
  let source: "pane" | "agent_fallback";
  if (pinned) {
    paneId = pinned;
    source = "pane";
  } else {
    // 2026-10-15(Task 8 fix round 1):本地条目只在本机实例里兜底
    // (!a.origin)—— 远程实例不是本机观测接管的对象(adopt 的「在忙」
    // 语义与验收兜底都只对本机 pane 成立)。
    const instances = listRunningAgents().filter(
      (a) => a.agentId === item.target.agentId && !a.origin,
    );
    if (instances.length !== 1) return false; // 0 个 = 没在跑;多实例 = 歧义
    paneId = instances[0]!.paneId;
    source = "agent_fallback";
  }
  // 自报抑制(2026-10-10 round 8 I-1):本函数有两个入口(busy 边沿循环
  // 已在调用侧挡过;queueMutations create 落库直达这里)—— 抑制窗口内
  // 统一在解析后拦截,保守不接管,留 pending 等时机询问。
  if (selfReportSuppress.has(paneId)) return false;
  const info = getRunningAgent(paneId);
  // T4 同款核对 + busy 确认:注册表有记录而 agentId 不符 → fail-closed;
  // 只有「正在忙」(running)才接管 —— waiting 是干到一半停在确认画面,
  // 此前的 busy 边沿已捕获过,不单开通道(spec §4.2)。
  if (!info || info.agentId !== item.target.agentId || info.state !== "running") {
    return false;
  }
  if (!await useStore.getState().adoptAgentTodo(item.id, paneId, source)) return false;
  // 接管即挂感知兜底:覆盖「接管后 pane 一直 idle、再无新事件」的死角
  // (spec §6);直验在 schedulePerceiveFallback 内部按 pane 当前态自查。
  schedulePerceiveFallback(paneId, item.id);
  void appendAppLog("queue", "info", {
    event: "agent_todo_adopted", itemId: item.id, paneId, source,
  }).catch(() => {});
  return true;
}

/** 派发闸结果:not_pending / 六闸之外另有 no_instance(pane 解析不到或
 *  T4 条款① agentId 核对失败)与远程两值 device_offline / device_no_agent
 *  (2026-10-15,Task 8)—— 一一映射 chat:queue.blocked.* i18n key。 */
export type DispatchGateReason = DispatchBlockReason | "no_instance" | "terminal_only";

type DispatchGate =
  | { reason: DispatchGateReason; paneId?: string }
  // 远程 hello 清单兜底(无 remote: 实例可钉)时 paneId 为 null;本地分支
  // 过闸必有 paneId(无实例早被 no_instance 拦下)。
  | { reason: null; paneId: string | null };

/** 远程目标的派发冷却键(无 remote: 实例可钉时的兜底键):与 paneId 同表
 *  (lastDispatchAt),命名空间带 `peer:` 前缀不与本地/远程 paneId 撞。 */
function remoteCooldownKey(deviceId: string, agentId: string): string {
  return `peer:${deviceId}:${agentId}`;
}

/** 派发闸的单一判定(dispatchAgentTodoNow 与 queueMutations 的 mutation
 *  dispatch 预检共用,T6):not_pending 最先(保持原闸序)→ pane 解析(缺
 *  paneId 经注册表按 agentId 找非 running 本机实例;死 pane 钉子在实例退出/
 *  关 pane/重启时已由 unpin 不变量清掉,这里拿到的 paneId 只会是「本
 *  session 未见退出的活钉」或注册表盲窗,两者都按旧语义放行)→
 *  agentId 核对(T4 条款①)→ dispatchBlockReason 六闸。
 *  远程分支(2026-10-15 跨机 Task 8,target.deviceId 有值):device online
 *  (peerSync 设备列表缓存)∧ 目标 agent 在该设备 hello 清单内 ∧ 有
 *  remote: 实例(显式钉优先,否则该设备上同 agentId 的非 running 实例;
 *  都没有则 hello 清单兜底放行,paneId=null —— 执行端对缺 tab_id 以
 *  failed 回帧收口,见 peer_inbound.rs)。授权在执行端发生
 *  (grant_request 帧回流,Task 10),远程条目不过本机 no_grant 闸;
 *  in_flight 按 (device, agent) 维度判定(无钉时 paneId 维度判不到)。 */
function resolveDispatchGate(item: AgentTodo, ownsRemoteDispatch = false): DispatchGate {
  if (item.state !== "pending") return { reason: "not_pending" };
  if (isTerminalOnlyAgent(item.target.agentId)) return { reason: "terminal_only" };
  const st = useStore.getState();
  const deviceId = item.target.deviceId;
  if (deviceId) {
    if (item.remoteAttempt) return { reason: "in_flight" };
    const device = listPeerDevices().find((d) => d.device_id === deviceId);
    if (!device || !device.online || device.incompatible_version) {
      return { reason: "device_offline" };
    }
    let chosen: RunningAgentInfo | undefined;
    const pinned = item.target.paneId;
    if (pinned) {
      const parsed = parseRemotePaneId(pinned);
      if (!parsed || parsed.deviceId !== deviceId) return { reason: "device_no_agent" };
      const pinnedInfo = getRunningAgent(pinned);
      if (!pinnedInfo || pinnedInfo.agentId !== item.target.agentId || !pinnedInfo.generation) {
        return { reason: "device_no_agent" };
      }
      chosen = pinnedInfo;
    } else {
      const candidates = listRunningAgents().filter(
        (a) =>
          a.origin?.deviceId === deviceId &&
          a.agentId === item.target.agentId &&
          Boolean(a.generation),
      );
      if (candidates.length === 0) return { reason: "device_no_agent" };
      chosen =
        candidates.find((a) => a.accessMode === "control" && a.state !== "running") ??
        candidates.find((a) => a.accessMode === "control") ??
        candidates.find((a) => a.state !== "running") ??
        candidates[0];
    }
    if (!chosen) return { reason: "device_no_agent" };
    if (chosen.accessMode !== "control") {
      return { reason: "no_grant", paneId: chosen.paneId };
    }
    const paneId = chosen.paneId;
    const inFlight =
      (remoteDispatchOwners.has(remoteCooldownKey(deviceId, item.target.agentId)) &&
        (!ownsRemoteDispatch ||
          remoteDispatchOwners.get(remoteCooldownKey(deviceId, item.target.agentId)) !== item.id)) ||
      st.todoList.some(
        (t) =>
          t.state === "running" &&
          t.target.deviceId === deviceId &&
          (t.target.paneId === paneId ||
            (!t.target.paneId && t.target.agentId === item.target.agentId)),
      );
    const reason = dispatchBlockReason(item, {
      codingMode: st.codingMode,
      granted: true,
      inFlight,
      cooldownUntil:
        (lastDispatchAt.get(paneId) ?? 0) + DISPATCH_COOLDOWN_MS,
      now: Date.now(),
    });
    return reason ? { reason, paneId } : { reason: null, paneId };
  }
  const paneId =
    item.target.paneId ??
    findLocalDispatchAgent(item.target.agentId, listRunningAgents())?.paneId;
  if (!paneId) return { reason: "no_instance" };
  // T4 条款①:注册表里有该 pane 的记录而 agentId 不符时 fail-closed ——
  // paneId 指向的可能是别家 agent 的实例(条目创建后 pane 复用)。
  const paneInfo = getRunningAgent(paneId);
  if (paneInfo && paneInfo.agentId !== item.target.agentId) {
    return { reason: "no_instance" };
  }
  const reason = dispatchBlockReason(item, {
    codingMode: st.codingMode,
    granted: isGranted(paneId),
    inFlight: hasInFlight(st.todoList, paneId),
    cooldownUntil: (lastDispatchAt.get(paneId) ?? 0) + DISPATCH_COOLDOWN_MS,
    now: Date.now(),
  });
  return reason ? { reason, paneId } : { reason: null, paneId };
}

/** mutation dispatch 预检(T6 queueMutations 用):条目不存在返回 null
 *  (调用方按 unknown_item 自行处理);其余返回被闸原因,null = 可派发。
 *  与 dispatchAgentTodoNow 共用 resolveDispatchGate,两侧闸口径不会漂移。 */
export function peekDispatchBlockReason(itemId: string): DispatchGateReason | null {
  const item = useStore.getState().todoList.find((t) => t.id === itemId);
  if (!item) return null;
  return resolveDispatchGate(item).reason;
}

/** UI「派发」/ mutation dispatch 共用入口(brief 签名:Promise<void>,
 *  被闸原因直接 toast queue.blocked.*,不再返回给调用方)。闸序见
 *  resolveDispatchGate;过闸后 markAgentTodoRunning 原子落 running
 *  (attempts+1 + 回填 paneId + dispatchedAt,T4 条款②)→ host 派发回合。 */
export async function dispatchAgentTodoNow(itemId: string, auto = false): Promise<void> { auto = auto || autoGrantIds.delete(itemId);
  const initial = useStore.getState().todoList.find((t) => t.id === itemId);
  const remoteKey = initial?.target.deviceId
    ? remoteCooldownKey(initial.target.deviceId, initial.target.agentId) : null;
  if (remoteKey) {
    if (remoteDispatchOwners.has(remoteKey)) {
      toast.warning(i18n.t("chat:queue.blocked.in_flight"));
      return;
    }
    remoteDispatchOwners.set(remoteKey, itemId);
  }
  try {
    let legacyWriterEpoch: number | undefined;
    try {
      if (initial?.target.deviceId) {
        await requireRemoteTodoWriter();
      } else {
        legacyWriterEpoch = (await requireLegacySchedulingWriter()).writer_epoch;
      }
    } catch {
      return;
    }
    const st = useStore.getState();
    const item = st.todoList.find((t) => t.id === itemId);
    if (!item || (auto && (item.target.deviceId || parseRemotePaneId(item.target.paneId ?? "") || parseRemotePaneId(item.watchPaneId ?? "")) && st.codexRuntimeStatus?.native_capabilities_enabled !== false)) return;
    const currentRemoteKey = item.target.deviceId ? remoteCooldownKey(item.target.deviceId, item.target.agentId) : null;
    if (currentRemoteKey !== remoteKey) return;
    // 回合在飞(LLM 确认回合内调 dispatch / 用户流式中点「派发」):
    // runAgent 必返 busy,旧行为静默回滚死循环(R3 F1)—— 登记延迟派发,
    // settleQueueTurn 收尾后 drain 重走完整闸序。
    if (st.llmStreaming || activeTurn) {
      if (!auto) autoDeferred.delete(itemId); if (!deferredDispatches.has(itemId)) { deferredDispatches.add(itemId); if (auto) autoDeferred.add(itemId);
        if (!drainSuppressToast?.has(itemId)) {
          toast.info(i18n.t("chat:queue.dispatchDeferred"));
        }
      }
      return;
    }
    const gate = resolveDispatchGate(item, true);
    if (gate.reason) {
      if (gate.reason === "no_grant" && gate.paneId) {
        if (item.target.deviceId) {
          toast.warning(i18n.t("chat:agentAccess.observeOnly"));
          return;
        }
        const paneId = gate.paneId;
        try {
          const outcome = await controlGrantRequest(paneId);
          await requireLegacySchedulingWriter(legacyWriterEpoch);
          if (outcome === "already_granted") { if (await healGrantMirrorFromRust(paneId)) { await requireLegacySchedulingWriter(legacyWriterEpoch); void dispatchAgentTodoNow(item.id, auto); } else toast.warning(i18n.t("chat:queue.blocked.no_grant")); return; } const current = useStore.getState().todoList.find((t) => t.id === item.id); if (current?.state === "pending") { registerPendingDispatch(paneId, item.id, auto); toast.info(i18n.t("chat:queue.grantRequested")); }
        } catch (e) {
          if (e instanceof Error && e.message === LEGACY_WRITE_DENIED) return;
          console.error("[queue] grant request failed", e);
          toast.warning(i18n.t("chat:queue.blocked.no_grant"));
        }
        return;
      }
      toast.warning(i18n.t(`chat:queue.blocked.${gate.reason}`));
      return;
    }
    const obs = observedByItem.get(item.id);
    if (obs?.state === "doing" && Date.now() - obs.ts < OBSERVED_DOING_TTL_MS) {
      toast.warning(i18n.t("chat:queue.blocked.doing"));
      return;
    }
    if (item.target.deviceId) { await fireRemoteDispatch(item, item.target.deviceId, gate.paneId, auto); return; } const localPaneId = gate.paneId; if (!localPaneId) return; if (!observeDoneAt.has(item.id) && ledgerEntries(localPaneId).length > 0 && tryFirePerceiveTurn(localPaneId, legacyWriterEpoch)) { if (!auto) autoDeferred.delete(item.id); else if (!deferredDispatches.has(item.id)) autoDeferred.add(item.id); deferredDispatches.add(item.id); return; } if (!await st.markAgentTodoRunning(item.id, localPaneId, legacyWriterEpoch)) return; await fireTurn(item.id, localPaneId, "dispatch", undefined, legacyWriterEpoch, auto);
  } catch (error) {
    console.error("[queue] dispatch authority changed", error);
    if (remoteKey) toast.warning(i18n.t("chat:queue.peerDispatchFailed"));
  } finally {
    if (remoteKey && remoteDispatchOwners.get(remoteKey) === itemId) remoteDispatchOwners.delete(remoteKey);
  }
}

let remoteAttemptSeq = 0;

function nextRemoteAttemptId(): string {
  remoteAttemptSeq += 1;
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `${crypto.randomUUID()}-${remoteAttemptSeq}`;
  }
  return `attempt-${Date.now()}-${remoteAttemptSeq}`;
}

/** 远程派发(v2 节点协议):绑定在线 (deviceId, paneId, generation) 并持久化 remoteAttempt 后
 *  调用 peerAgentWrite({ queueOnGrant: true, origin: { kind: "todo_dock", todo_id } })。
 *  - ok: 转 running、记冷却并挂 A 端感知兜底。
 *  - need_grant: 更新 remoteAttempt 为 pending_grant 并推送跨机授权卡（含早到终态即时对账）。
 *  - ambiguous / internal / 非 entitlement 异常: 转 failed(sensing_failed) 阻断重派。
 *  - 明确 pre-write 拒绝: 清除 remoteAttempt 回 pending 并给出提示。 */
async function fireRemoteDispatch(
  item: AgentTodo,
  deviceId: string,
  paneId: string | null, auto = false,
): Promise<void> {
  const parsed = paneId ? parseRemotePaneId(paneId) : null;
  const info = paneId ? getRunningAgent(paneId) : undefined;
  const generation = info?.generation;
  if (!paneId || !parsed || parsed.deviceId !== deviceId || !generation) {
    toast.warning(i18n.t("chat:queue.blocked.device_no_agent"));
    return;
  }
  const expectedTodoSnapshot: RemoteTodoDispatchSnapshot = {
    title: item.title,
    brief: item.brief,
    context: item.context,
    precondition: item.precondition,
    reflection: item.reflection,
    target: {
      agentId: item.target.agentId,
      deviceId: item.target.deviceId,
      paneId: item.target.paneId,
    },
  };
  const guardedDispatch = applyUserInputGuard(buildPeerDispatchText(item), "aggressive");
  if (
    guardedDispatch.wasTruncated ||
    new TextEncoder().encode(guardedDispatch.text).length > PEER_WRITE_TEXT_MAX_BYTES
  ) {
    toast.warning(i18n.t("chat:commands.peerForwardTooLong"));
    return;
  }
  const deviceName = peerDeviceLabel(deviceId, info?.origin?.deviceName);
  const label = formatAgentLabel(
    info?.instanceId ?? item.target.agentId,
    undefined,
    "",
    deviceName,
  );
  const sendingAttempt: AgentTodoRemoteAttempt = {
    attemptId: nextRemoteAttemptId(),
    status: "sending",
    deviceId,
    deviceName,
    paneId,
    tabId: parsed.tabId,
    agentId: item.target.agentId,
    generation,
    startedAt: queueNow(),
  };
  const persisted = await useStore.getState().setAgentTodoRemoteAttempt(
    item.id,
    sendingAttempt,
    { expectedAttempt: null, expectedTodo: expectedTodoSnapshot },
  );
  if (!persisted) return;
  // 发出任何远程写 RPC 前必须确认 remoteAttempt(sending) 已真实同步落盘，
  // 防止 QuotaExceededError 或无真实存储回退时崩溃重启丢失在途锁。
  const durableOk = flushPersistedStateDurable();
  if (!durableOk) {
    await useStore.getState().setAgentTodoRemoteAttempt(item.id, undefined, {
      expectedAttempt: sendingAttempt,
    });
    flushPersistedState();
    toast.warning(i18n.t("chat:queue.peerDispatchFailed"));
    void appendAppLog("queue", "warn", {
      event: "peer_dispatch_persist_failed",
      itemId: item.id,
      deviceId,
    }).catch(() => {});
    return;
  }
  const latestBeforeRpc = useStore.getState().todoList.find((t) => t.id === item.id);
  if (
    !latestBeforeRpc ||
    latestBeforeRpc.state !== "pending" ||
    !matchesRemoteDispatchSnapshot(latestBeforeRpc, expectedTodoSnapshot) ||
    !remoteAttemptsEqual(latestBeforeRpc.remoteAttempt, sendingAttempt) || (auto && useStore.getState().codexRuntimeStatus?.native_capabilities_enabled !== false)
  ) {
    if (latestBeforeRpc && remoteAttemptsEqual(latestBeforeRpc.remoteAttempt, sendingAttempt)) {
      await useStore.getState().setAgentTodoRemoteAttempt(item.id, undefined, {
        expectedAttempt: sendingAttempt,
      });
      flushPersistedState();
    }
    return;
  }

  let res;
  try {
    res = await peerAgentWrite({
      deviceId,
      paneId: parsed.tabId,
      agentId: item.target.agentId,
      generation,
      text: guardedDispatch.text,
      submit: true,
      queueOnGrant: true,
      origin: { kind: "todo_dock", todo_id: item.id },
    });
  } catch (e) {
    console.error("[queue] peer dispatch failed", e);
    if (isEntitlementError(e)) {
      const cleared = await useStore.getState().setAgentTodoRemoteAttempt(item.id, undefined, {
        expectedAttempt: sendingAttempt,
      });
      if (cleared) {
        flushPersistedState();
        const msg = e instanceof Error ? e.message : String(e);
        toast.warning(entitlementFriendlyText(msg));
        void appendAppLog("queue", "warn", {
          event: "peer_dispatch_failed", itemId: item.id, deviceId, error: msg,
        }).catch(() => {});
      }
      return;
    }
    const failed = await markRemoteAmbiguousFailed(item.id, sendingAttempt);
    if (failed) {
      void appendAppLog("queue", "warn", {
        event: "peer_dispatch_ambiguous", itemId: item.id, deviceId, error: String(e),
      }).catch(() => {});
    }
    return;
  }
  if (res.status === "err") {
    if (res.code === "ambiguous" || res.code === "internal") {
      const failed = await markRemoteAmbiguousFailed(item.id, sendingAttempt);
      if (failed) {
        void appendAppLog("queue", "warn", {
          event: "peer_dispatch_ambiguous", itemId: item.id, deviceId, code: res.code,
        }).catch(() => {});
      }
      return;
    }
    const cleared = await useStore.getState().setAgentTodoRemoteAttempt(item.id, undefined, {
      expectedAttempt: sendingAttempt,
    });
    if (cleared) {
      flushPersistedState();
      toastRemoteWriteError(res.code);
      void appendAppLog("queue", "warn", {
        event: "peer_dispatch_failed", itemId: item.id, deviceId, code: res.code,
      }).catch(() => {});
    }
    return;
  }
  if (res.status === "need_grant") {
    const pendingAttempt: AgentTodoRemoteAttempt = {
      ...sendingAttempt,
      status: "pending_grant",
      grantId: res.grant_id,
    };
    const grantPersisted = await useStore.getState().setAgentTodoRemoteAttempt(
      item.id,
      pendingAttempt,
      { expectedAttempt: sendingAttempt },
    );
    if (!grantPersisted) return;
    flushPersistedState();
    const grantRequestPayload = {
      tab_id: parsed.tabId,
      agent_id: item.target.agentId,
      pid: 0,
      grant_id: res.grant_id,
      device_id: deviceId,
      device_name: deviceName,
      generation,
      preview: res.preview,
      direction: "incoming" as const,
      grant_source: "todo_dock" as const,
    };
    const early = takeEarlyResolvedTodoGrant(
      res.grant_id,
      deviceId,
      parsed.tabId,
      item.target.agentId,
      generation,
    );
    if (early) {
      void handleControlGrantRequest(grantRequestPayload);
      await applyMatchedTodoPeerGrantResolution(item.id, pendingAttempt, early);
      return;
    }
    const device = listPeerDevices().find((d) => d.device_id === deviceId);
    if (!device?.online || device.incompatible_version) {
      await markRemoteAmbiguousFailed(item.id, pendingAttempt);
      return;
    }
    const live = getRunningAgent(paneId);
    if (!live || live.agentId !== item.target.agentId || live.generation !== generation) {
      const failed = await markRemoteAmbiguousFailed(
        item.id,
        pendingAttempt,
        i18n.t("chat:queue.remoteExitUnknownReason"),
      );
      if (!failed) {
        const latest = useStore.getState().todoList.find((t) => t.id === item.id);
        if (latest?.state === "running" && latest.target.paneId === paneId) {
          const applied = await useStore.getState().transitionAgentTodo(
            item.id,
            "failed",
            i18n.t("chat:queue.remoteExitUnknownReason"),
            "sensing_failed",
          );
          if (applied) flushPersistedState();
        }
      }
      return;
    }
    void handleControlGrantRequest(grantRequestPayload);
    toast.info(i18n.t("chat:queue.grantRequested"));
    return;
  }
  if (!await useStore.getState().markAgentTodoRunning(item.id, paneId, undefined, sendingAttempt)) {
    return;
  }
  flushPersistedState();
  lastDispatchAt.set(paneId, Date.now());
  schedulePerceiveFallback(paneId, item.id);
  toast.info(i18n.t("chat:queue.peerDispatched", { device: deviceName }));
  void appendAppLog("queue", "info", {
    event: "peer_dispatched", itemId: item.id, deviceId, tabId: parsed.tabId, label,
  }).catch(() => {});
}

function toastRemoteWriteError(code: PeerErrorCode): void {
  if (code === "access_denied") {
    toast.warning(i18n.t("chat:agentAccess.errors.peer_agent_denied"));
    return;
  }
  if (code === "out_of_scope" || code === "stale_instance") {
    toast.warning(i18n.t("chat:queue.blocked.device_no_agent"));
    return;
  }
  if (code === "busy") {
    toast.warning(i18n.t("chat:agentAccess.errors.peer_agent_busy"));
    return;
  }
  if (code === "ambiguous") {
    toast.warning(i18n.t("chat:agentAccess.errors.peer_agent_ambiguous"));
    return;
  }
  toast.warning(i18n.t("chat:queue.peerDispatchFailed"));
}

/** 远端写入结果为 ambiguous 或在途/待授权期间目标退出/断连时原子校验尝试身份并锁定为 failed(sensing_failed)，保留归属避免重复派发。 */
async function markRemoteAmbiguousFailed(
  itemId: string,
  expectedAttempt: AgentTodoRemoteAttempt,
  reason: string = i18n.t("chat:queue.remoteAmbiguousReason"),
): Promise<boolean> {
  const transitioned = await useStore
    .getState()
    .failAgentTodoRemoteAttempt(
      itemId,
      expectedAttempt,
      expectedAttempt.paneId,
      reason,
    );
  if (transitioned) {
    flushPersistedState();
    toastRemoteWriteError("ambiguous");
  }
  return transitioned;
}

async function applyMatchedTodoPeerGrantResolution(
  todoId: string,
  attempt: AgentTodoRemoteAttempt,
  payload: PeerGrantResolvedPayload,
): Promise<void> {
  const current = useStore.getState().todoList.find((t) => t.id === todoId);
  if (
    !current ||
    current.state !== "pending" ||
    !remoteAttemptsEqual(current.remoteAttempt, attempt)
  ) {
    return;
  }
  const deviceLabel = attempt.deviceName ?? peerDeviceLabel(attempt.deviceId);
  const status = payload.resolution.status;
  if (status === "approved_and_executed") {
    if (!await useStore.getState().markAgentTodoRunning(todoId, attempt.paneId, undefined, attempt)) {
      return;
    }
    flushPersistedState();
    lastDispatchAt.set(attempt.paneId, Date.now());
    schedulePerceiveFallback(attempt.paneId, todoId);
    toast.info(i18n.t("chat:queue.peerDispatched", { device: deviceLabel }));
    return;
  }
  if (status === "denied") {
    const cleared = await useStore.getState().setAgentTodoRemoteAttempt(todoId, undefined, {
      expectedAttempt: attempt,
    });
    if (cleared) {
      flushPersistedState();
      toast.warning(i18n.t("chat:queue.peerDenied", { device: deviceLabel }));
    }
    return;
  }
  if (status === "expired") {
    const cleared = await useStore.getState().setAgentTodoRemoteAttempt(todoId, undefined, {
      expectedAttempt: attempt,
    });
    if (cleared) {
      flushPersistedState();
      toast.warning(i18n.t("chat:queue.peerDispatchFailed"));
    }
    return;
  }
  if (status === "write_failed") {
    if (payload.resolution.code === "ambiguous" || payload.resolution.code === "internal") {
      const failed = await markRemoteAmbiguousFailed(todoId, attempt);
      if (failed) {
        void appendAppLog("queue", "warn", {
          event: "peer_dispatch_ambiguous",
          itemId: todoId,
          deviceId: attempt.deviceId,
          code: payload.resolution.code,
        }).catch(() => {});
      }
      return;
    }
    const cleared = await useStore.getState().setAgentTodoRemoteAttempt(todoId, undefined, {
      expectedAttempt: attempt,
    });
    if (cleared) {
      flushPersistedState();
      toastRemoteWriteError(payload.resolution.code);
    }
    return;
  }
  // approved（无 executed）对队列派发属于未确认执行，保守锁定为 failed(sensing_failed)。
  await markRemoteAmbiguousFailed(todoId, attempt);
}

/** 消费 peerGrants 传来的跨机授权终局结果:按五元组严格匹配并推进 Todo 状态；
 *  未匹配到当前挂起条目时暂存进 bounded earlyResolvedTodoGrants。 */
export async function handleTodoPeerGrantResolved(
  payload: PeerGrantResolvedPayload,
): Promise<void> {
  if (
    !payload ||
    typeof payload.grant_id !== "string" || !payload.grant_id ||
    typeof payload.device_id !== "string" || !payload.device_id ||
    typeof payload.pane_id !== "string" || !payload.pane_id ||
    typeof payload.agent_id !== "string" || !payload.agent_id ||
    typeof payload.generation !== "string" || !payload.generation
  ) {
    return;
  }
  const owner = useStore.getState().todoList.find(
    (t) =>
      t.state === "pending" &&
      t.remoteAttempt?.status === "pending_grant" &&
      t.remoteAttempt.grantId === payload.grant_id,
  );
  if (owner?.remoteAttempt) {
    const attempt = owner.remoteAttempt;
    if (
      attempt.deviceId !== payload.device_id ||
      attempt.tabId !== payload.pane_id ||
      attempt.agentId !== payload.agent_id ||
      attempt.generation !== payload.generation
    ) {
      return;
    }
    await applyMatchedTodoPeerGrantResolution(owner.id, attempt, payload);
    return;
  }
  recordEarlyResolvedTodoGrant(payload);
}

/** 设备离线/bye 将该设备上在途或待授权的 Todo 收敛为 failed(sensing_failed)，阻断重复派发。 */
export async function failPendingTodoGrantsForDevice(deviceId: string): Promise<void> {
  if (!deviceId) return;
  for (const [key, entry] of [...earlyResolvedTodoGrants]) {
    if (entry.deviceId === deviceId) {
      earlyResolvedTodoGrants.delete(key);
    }
  }
  const pendingWithAttempt = useStore.getState().todoList.filter(
    (t) => t.state === "pending" && t.remoteAttempt?.deviceId === deviceId,
  );
  for (const item of pendingWithAttempt) {
    const attempt = item.remoteAttempt;
    if (!attempt?.paneId) continue;
    await markRemoteAmbiguousFailed(item.id, attempt);
  }
}

/** 跨机派发的执行文本:写进对端 agent 输入行的任务本体(title + brief +
 *  可选上下文/前置/上次归因行 —— 复用 queue.dispatch* i18n 模板)。 */
function buildPeerDispatchText(item: AgentTodo): string {
  const lines = [item.title, "", item.brief];
  if (item.context) {
    lines.push("", i18n.t("chat:queue.dispatchSourceContext", { context: item.context }));
  }
  if (item.precondition) {
    lines.push(i18n.t("chat:queue.dispatchPrecondition", { precondition: item.precondition }));
  }
  if (item.reflection) {
    lines.push(i18n.t("chat:queue.dispatchReflection", {
      cause: item.reflection.cause,
      suggestion: item.reflection.suggestion,
    }));
  }
  return lines.join("\n");
}

/** 统一感知回合入口(2026-10-10,spec §4.1):busy→idle 边沿 / 派发兜底
 *  直验 / reconcile / TodoDock「重新观察」/ 汇报回合收尾 全部汇入。
 *  一个回合同时覆盖该 pane 的 running 条目 + 未观察 pending 条目。
 *  入口闸不变:确认非 idle(busy/waiting)不发不重判、重挂兜底;info
 *  缺失(死 pane)放行 —— 读屏失败无 report,stuck 到顶收敛
 *  sensing_failed 是死 pane 的新归途(取代旧「验收 N 次未收敛」)。
 *  返回是否起火(dispatchAgentTodoNow 的兜底核查据此决定挂不挂延迟队列)。 */
function tryFirePerceiveTurn(paneId: string, expectedWriterEpoch?: number): boolean {
  const st = useStore.getState();
  if (st.llmStreaming || activeTurn) {
    // 瞬态占用:不发,但给该 pane 的 running 条目补挂兜底(无待挂定时器
    // 才挂)—— reconcile 到点撞上占位被拒后直接返回会断兜底链,pane 此后
    // 一直 idle 时条目永久滞留 running(T5 评审 Important 不变量)。
    for (const t of st.todoList) {
      if (t.state === "running" && t.target.paneId === paneId && !verifyReconcileTimers.has(t.id)) {
        schedulePerceiveFallback(paneId, t.id, { skipDirectCheck: true });
      }
    }
    return false;
  }
  if (queueNow() - (lastPerceiveAt.get(paneId) ?? 0) < PERCEIVE_MIN_INTERVAL_MS) return false;
  const info = getRunningAgent(paneId);
  if (info && info.state !== "idle") {
    // busy/waiting:不发不烧,给该 pane 的 running 条目重挂兜底等下一窗口。
    for (const t of st.todoList) {
      if (t.state === "running" && t.target.paneId === paneId) {
        schedulePerceiveFallback(paneId, t.id, { skipDirectCheck: true });
      }
    }
    return false;
  }
  const items = [
    ...st.todoList.filter((t) => t.state === "running" && t.target.paneId === paneId),
    ...pendingItemsForPane(paneId).filter((t) => !observeDoneAt.has(t.id) && !((t.target.deviceId || parseRemotePaneId(t.target.paneId ?? "") || parseRemotePaneId(paneId)) && (st.codexRuntimeStatus?.native_capabilities_enabled !== false || (sensingStuckByItem.get(t.id)?.count ?? 0) >= SENSING_STUCK_MAX))),
  ];
  if (items.length === 0) return false;
  lastPerceiveAt.set(paneId, queueNow());
  void fireTurn(
    items[0]!.id,
    paneId,
    "perceive",
    items,
    expectedWriterEpoch,
  );
  return true;
}

/** 统一感知回合入口(2026-10-10,spec §4.1):busy→idle 边沿 / reconcile /
 *  TodoDock「重新观察」/ 汇报回合收尾共用;fire-and-forget 形态。 */
export function firePerceiveTurn(paneId: string, expectedWriterEpoch?: number): void {
  tryFirePerceiveTurn(paneId, expectedWriterEpoch);
}

/** 「重新观察」(spec §3.1 迁移表 failed→running 唯一入口):仅
 *  sensing_failed 条目可用 —— 回 running、清 stuck 计数、立即感知。
 *  防抖豁免(2026-10-10 fix round 1,评审 Minor #3):用户在上一 perceive
 *  起火后 30s 内点「重新观察」时,firePerceiveTurn 会被 lastPerceiveAt
 *  防抖吞掉,而 failItem→clearItemRuntime 已清定时器、settle 对 failed
 *  条目不挂兜底 —— pane 持续空闲时条目回 running 后再无任何触发点;
 *  用户显式动作豁免本轮防抖。 */
export async function reobserveAgentTodo(itemId: string): Promise<void> {
  const initial = useStore.getState().todoList.find((t) => t.id === itemId);
  if (!initial || initial.state !== "failed" || initial.failCause !== "sensing_failed") return;
  let legacyWriterEpoch: number | undefined;
  if (!initial.target.deviceId) {
    try {
      legacyWriterEpoch = (await requireLegacySchedulingWriter()).writer_epoch;
    } catch {
      return;
    }
  }
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === itemId);
  if (
    !item ||
    item.state !== "failed" ||
    item.failCause !== "sensing_failed" ||
    Boolean(item.target.deviceId) !== Boolean(initial.target.deviceId)
  ) {
    return;
  }
  // 2026-10-10 final review(Finding 1):迁移前解析 pane —— 条目失败时
  // 带的钉可能已失效(目标 pane 退出/关闭后 unpinAgentTodoPane 清掉一切
  // 非 running 条目的钉);此时直接迁移 running 会留下无钉僵尸:idle 事件
  // 永远匹配不上、tryFirePerceiveTurn 永不包含、无兜底定时器,条目永久
  // 显示「执行中」只剩删除。缺钉时照 resolveDispatchGate 先例按 agentId
  // 找唯一运行中实例(恰一个才钉,多实例歧义不钉);解析不到 toast 并
  // 不迁移,条目留 failed 等用户重派/废弃。
  let paneId = item.target.paneId;
  if (!paneId) {
    const candidates = listRunningAgents().filter(
      (a) =>
        a.agentId === item.target.agentId &&
        (item.target.deviceId ? a.origin?.deviceId === item.target.deviceId : !a.origin),
    );
    if (candidates.length !== 1) {
      toast.warning(i18n.t("chat:queue.blocked.no_instance"));
      return;
    }
    paneId = candidates[0]!.paneId;
    await st.repinAgentTodoPane(itemId, paneId, legacyWriterEpoch);
    if (useStore.getState().todoList.find((t) => t.id === itemId)?.target.paneId !== paneId) {
      return;
    }
  } else if (!item.target.deviceId) {
    // T4 条款①：保留的本机 target.paneId 若已切为其他 Agent，不得跨 Agent 占槽/改绑。
    const paneInfo = getRunningAgent(paneId);
    if (paneInfo && paneInfo.agentId !== item.target.agentId) {
      toast.warning(i18n.t("chat:queue.blocked.no_instance"));
      return;
    }
  }
  if (!await st.transitionAgentTodo(itemId, "running", undefined, undefined, legacyWriterEpoch)) {
    return;
  }
  if (sensingStuckByItem.delete(itemId)) bumpSensingVersion();
  lastPerceiveAt.delete(paneId); // 防抖豁免:用户显式「重新观察」立即起火
  firePerceiveTurn(paneId, legacyWriterEpoch);
}

/** uncertain / 无结论回合记一次 stuck;达上限或窗口超时落
 *  failed(sensing_failed)(spec §3.2 —— 感知不收敛 ≠ 任务失败,
 *  failReason 文案明确请用户人工确认)。 */
async function noteSensingStuck(itemId: string, expectedWriterEpoch?: number): Promise<void> {
  const now = queueNow();
  const cur = sensingStuckByItem.get(itemId);
  const rec = cur
    ? { count: cur.count + 1, firstStuckAt: cur.firstStuckAt }
    : { count: 1, firstStuckAt: now };
  sensingStuckByItem.set(itemId, rec);
  bumpSensingVersion();
  if (sensingStuckByItem.get(itemId) !== rec) return;
  if (rec.count >= SENSING_STUCK_MAX || now - rec.firstStuckAt >= SENSING_STUCK_WINDOW_MS) {
    await failItem(
      itemId,
      i18n.t("chat:queue.sensingFailedReason", { count: rec.count }),
      "sensing_failed",
      expectedWriterEpoch,
    );
  }
}

/** perceive 回合被环境闸拦回(无 key / auth 未落定 / 无付费)时记账;
 *  连续超窗落 failed(env_blocked)(内存计时,重启清零,spec §3.3)。 */
async function noteEnvBlocked(itemIds: string[], expectedWriterEpoch?: number): Promise<void> {
  const now = queueNow();
  const st = useStore.getState();
  for (const id of itemIds) {
    const item = st.todoList.find((t) => t.id === id);
    if (!item || item.state !== "running") continue;
    const since = envBlockedSinceByItem.get(id) ?? now;
    envBlockedSinceByItem.set(id, since);
    if (now - since >= ENV_BLOCKED_WINDOW_MS) {
      envBlockedSinceByItem.delete(id);
      await failItem(
        id,
        i18n.t("chat:queue.envBlockedReason"),
        "env_blocked",
        item.target.deviceId ? undefined : expectedWriterEpoch,
      );
    }
  }
}

/** git 摘要预采集(spec §4.2-①):not_a_repo / unavailable / IPC 失败
 *  一律归一 null(占位不阻断回合;prompt 里给占位说明)。
 *  2026-10-10 round 2 review Minor #1:branch 一并注入(Rust 采集侧已过
 *  Strict scrub),空串时跳过该行;perceive 与 report 两条 prompt 路径
 *  共用本函数,自动同时覆盖。 */
async function fetchRepoDigest(paneId: string): Promise<string | null> {
  try {
    const r = await taskRepoDigest(paneId);
    if (r.kind !== "ok") return null;
    const parts = r.branch ? [i18n.t("chat:queue.gitBranchLine", { branch: r.branch }), r.digest] : [r.digest];
    return parts.filter((p) => p.length > 0).join("\n") || null;
  } catch {
    return null;
  }
}

async function fireTurn(
  itemId: string,
  paneId: string,
  phase: "dispatch" | "perceive" | "reflect",
  perceiveItems?: AgentTodo[],
  expectedWriterEpoch?: number, auto = false,
): Promise<void> {
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === itemId);
  // 状态闸按 phase 分:dispatch 覆盖 running;perceive(2026-10-10)覆盖
  // running + pending(混合证据包);reflect 覆盖 failed。
  const need: AgentTodoState[] =
    phase === "perceive" ? ["running", "pending"] : phase === "reflect" ? ["failed"] : ["running"];
  if (!item || !need.includes(item.state)) return;
  // 同步占位(v2.3.4 review2-1):第一个 await 之前占住全局单例 ——
  // 「同一时刻全 app 只有一个队列回合在飞」必须在同步层面成立。
  if (activeTurn) {
    // 被拒的回合按环境原因回滚(不计数):dispatch 回 pending 并退回
    // attempts;perceive 无状态可退,重挂兜底链(见 rollbackTurn)。
    await rollbackTurn(itemId, paneId, phase, false, expectedWriterEpoch);
    return;
  }
  // 同一份有序快照同时生成 prompt 短引用和本回合 ID 元数据；不跟随 await 期间的队列变更。
  let perceiveBatch = phase === "perceive" ? [...(perceiveItems ?? [item])] : undefined;
  const scopedItems = perceiveBatch ?? [item];
  const remoteItems = scopedItems.filter((t) => Boolean(t.target.deviceId));
  const hasRemoteWork = remoteItems.length > 0;
  let hasLocalWork = remoteItems.length < scopedItems.length;
  const mixedPerception = perceiveBatch !== undefined && hasRemoteWork && hasLocalWork;
  const isRemotePane = Boolean(parseRemotePaneId(paneId));
  let effectiveWriterEpoch = hasLocalWork ? expectedWriterEpoch : undefined;
  const placeholder = {
    paneId, itemId, phase, conversationId: "",
    wroteOk: false, grantRequested: false,
    prevBinding: null as AgentTargetBinding | null,
    prevNote: null as string | null,
    settleTimer: null as ReturnType<typeof setTimeout> | null,
    perceiveItemIds: mixedPerception ? [] : (perceiveBatch?.map((t) => t.id) ?? []),
    perceiveSettled: new Set<string>(),
    reportPaneIds: [],
    writerEpoch: effectiveWriterEpoch,
  };
  activeTurn = placeholder; if (perceiveBatch) perceiveSnap.set(placeholder, new Map(perceiveBatch.map((t) => [t.id, `${t.state}:${t.attempts}`]))); if (auto) autoTurns.add(placeholder); const releasePlaceholder = () => { if (activeTurn !== placeholder) return; activeTurn = null; resumeCodingReportsAfterQueueTurn(); };
  // 环境闸早退统一记账(2026-10-10 spec §3.3):perceive 被环境原因拦回
  // 时给覆盖条目记 env_blocked 计时,连续超窗在 noteEnvBlocked 收敛。
  const rollbackWithEnvNote = async () => {
    if (phase === "perceive") await noteEnvBlocked(placeholder.perceiveItemIds, effectiveWriterEpoch);
    releasePlaceholder();
    await rollbackTurn(itemId, paneId, phase, false, effectiveWriterEpoch);
  };
  // 闸序照 agentActivation.fireStatusReport(apiKey → auth):环境原因
  // 静默回滚(不烧 attempts),busy 由 runAgent 返回值兜住。
  // 动态 import(同 fireStatusReport 的理由:避免静态环,也避免
  // vi.mock("../llm") 被模块级静态依赖绕过)。
  const epoch = dispatchEpoch;
  try {
    // 写权威按任务执行目标判断。观察窗格所在设备只决定读屏路由。
    if (mixedPerception) {
      const authority = await requireRemoteTodoWriter();
      if (authority.authority === "coordination") {
        perceiveBatch = remoteItems;
        hasLocalWork = false;
        effectiveWriterEpoch = undefined;
      } else {
        effectiveWriterEpoch ??= authority.writer_epoch;
      }
    }
    if (hasLocalWork && effectiveWriterEpoch === undefined) {
      effectiveWriterEpoch = (await requireLegacySchedulingWriter()).writer_epoch;
    }
  } catch {
    releasePlaceholder();
    await rollbackTurn(itemId, paneId, phase, false, effectiveWriterEpoch);
    return;
  }
  const turnItem = perceiveBatch?.[0] ?? item;
  placeholder.itemId = turnItem.id;
  if (mixedPerception && perceiveBatch) placeholder.perceiveItemIds = perceiveBatch.map((t) => t.id);
  placeholder.writerEpoch = effectiveWriterEpoch;
  const queueItemIds = phase === "perceive" ? placeholder.perceiveItemIds
    : phase === "reflect" ? [item.id] : undefined;
  const m = await import("./llm");
  if (epoch !== dispatchEpoch) {
    // 见 dispatchEpoch 注释:测试 reset 后泄漏链不得再过闸/记账/发回合。
    releasePlaceholder();
    await rollbackTurn(itemId, paneId, phase, false, effectiveWriterEpoch);
    return;
  }
  const llm = st.llm;
  // 凭据闸(Phase 3 Task 4;缺凭据 = 非内置 / 非本地 / 无 apiKey / 非
  // OAuth):回合只会换回「请配置 apiKey」的报错。OAuth 条目的 token 由
  // Rust 侧发送期解析,前端放行。
  if (!hasUsableChatCredential(llm)) {
    await rollbackWithEnvNote();
    return;
  }
  // auth 闸:快照未落定(可能 boot refresh 在飞)、未登录或订阅/试用失效均静默放弃
  // (桌面 Chat 统一要求有效订阅或 7 天试用)。
  const { snapshot, settled } = useAuth.getState();
  if (!settled || !snapshot) {
    await rollbackWithEnvNote();
    return;
  }
  if (!snapshotHasPaidAccess(snapshot)) {
    await rollbackWithEnvNote();
    return;
  }
  // 回合真发出(全部环境闸通过):perceive 覆盖条目的 env_blocked 计时
  // 复位(2026-10-10 fix round 1,评审 Important #2 —— 「连续阻断」语义:
  // 成功发出后旧起点不得复用,否则「补 key 跑过一轮再删 key」会被立即
  // 误判超窗 failed(env_blocked))。
  if (phase === "perceive") {
    for (const id of placeholder.perceiveItemIds) envBlockedSinceByItem.delete(id);
  }
  // 冷却记账点(v2.3.4 review D):全部静默闸通过、回合真的要发了才
  // 记账;闸失败(静默回滚)不耗冷却。perceive 不烧派发冷却 —— 感知防抖
  // 由 firePerceiveTurn 的 lastPerceiveAt 管(同旧 observe 口径,
  // 2026-09-22 spec §4.1)。
  if (phase !== "perceive") lastDispatchAt.set(paneId, Date.now());
  const prevBinding = st.agentTarget ?? null;
  // review round-1 F1(spec R1 B-10):bindAgentTarget 跨 tab 换绑会写一次性
  // 切换便签 pendingAgentTargetNote,该便签在 runAgent 内部才被消费清零,
  // 而 busy 闸早退 —— 回滚只还原 agentTarget 会把 stale 便签留给用户下条
  // 消息。bind 前连便签一起快照,失败路径一并还原。
  const prevNote = st.pendingAgentTargetNote ?? null;
  const info = getRunningAgent(paneId);
  const displayName = info?.displayName ?? turnItem.target.agentId;
  const promptPaneRef = formatPromptPaneRef(paneId);
  try {
    const bindLocalTarget = isRemotePane ? undefined : (await import("./chatCommands")).bindAgentTarget;
    const digest = phase === "perceive" && !isRemotePane ? await fetchRepoDigest(paneId) : null; let userText = phase === "dispatch" ? buildDispatchPrompt(item, displayName) : phase === "reflect" ? buildReflectPrompt(item, displayName, promptPaneRef, ledgerEntries(paneId)) : buildPerceivePrompt(perceiveBatch!, promptPaneRef, displayName, ledgerEntries(paneId), digest);
    // 动态 import / digest 都可能跨过 cutover；按覆盖的任务复核写权威。
    try {
      if (hasRemoteWork) await requireRemoteTodoWriter();
      if (hasLocalWork) await requireLegacySchedulingWriter(effectiveWriterEpoch);
    } catch {
      releasePlaceholder();
      await rollbackTurn(itemId, paneId, phase, false, effectiveWriterEpoch);
      return;
    }
    const autoRemDisp = phase === "dispatch" && auto && Boolean(item.target.deviceId || parseRemotePaneId(item.target.paneId ?? "") || parseRemotePaneId(item.watchPaneId ?? "")); if (autoRemDisp && useStore.getState().codexRuntimeStatus?.native_capabilities_enabled !== false) { releasePlaceholder(); await rollbackTurn(itemId, paneId, phase, false, effectiveWriterEpoch); if (deferredDispatches.size > 0 && !activeTurn && !useStore.getState().llmStreaming) void settleQueueTurn(); return; } const dropRemPerc = () => { const kept = perceiveBatch!.filter((t) => !(t.target.deviceId || parseRemotePaneId(t.target.paneId ?? "") || isRemotePane)); if (!kept.length) return false; perceiveBatch = kept; placeholder.perceiveItemIds = kept.map((t) => t.id); placeholder.itemId = kept[0]!.id; userText = buildPerceivePrompt(kept, promptPaneRef, displayName, ledgerEntries(paneId), digest); return true; }; if (phase === "perceive" && useStore.getState().codexRuntimeStatus?.native_capabilities_enabled !== false && !dropRemPerc()) { releasePlaceholder(); await rollbackTurn(itemId, paneId, phase, true, effectiveWriterEpoch, placeholder); if (deferredDispatches.size > 0 && !activeTurn && !useStore.getState().llmStreaming) void settleQueueTurn(); return; } const hasRemPerc = autoRemDisp || (phase === "perceive" && (isRemotePane || perceiveBatch!.some((t) => Boolean(t.target.deviceId || parseRemotePaneId(t.target.paneId ?? "")))));
    const binding: AgentTargetBinding = {
      tabId: paneId,
      agentId: phase === "perceive" ? (info?.agentId ?? turnItem.target.agentId) : item.target.agentId,
      displayName,
      label: info?.instanceId ?? displayName,
      ...(info?.origin
        ? {
            deviceId: info.origin.deviceId,
            deviceName: info.origin.deviceName,
            generation: info.generation,
          }
        : {}),
    };
    bindLocalTarget?.(binding);
    // 远程观察窗格可以来自另一台设备及另一种 Agent，只为本回合绑定其活体身份。
    let isoAborted = false; const outcome = await m.runAgent({ userText, displayText: (perceiveBatch?.[0] ?? turnItem).title, messageKind: "host", queueItemIds: phase === "perceive" ? placeholder.perceiveItemIds : queueItemIds, ...(hasRemPerc ? { isTargetCurrent: () => { const ok = useStore.getState().codexRuntimeStatus?.native_capabilities_enabled === false; if (!ok) isoAborted = true; return ok; } } : {}), ...(isRemotePane ? { agentTargetOverride: binding } : {}) }); if (outcome !== "started") { releasePlaceholder(); const remOnly = isRemotePane || (phase === "perceive" && !perceiveBatch!.some((t) => !(t.target.deviceId || parseRemotePaneId(t.target.paneId ?? "")))); await rollbackTurn(itemId, paneId, phase, outcome === "failed" && (!isoAborted || remOnly), effectiveWriterEpoch, placeholder); if (!isRemotePane) useStore.setState({ agentTarget: prevBinding, pendingAgentTargetNote: prevNote }); if (isoAborted && deferredDispatches.size > 0 && !activeTurn && !useStore.getState().llmStreaming) void settleQueueTurn(); return; }
  } catch (e) {
    // runAgent 的 llmNewConversation 失败会 rethrow:与 "failed" 同口径 ——
    // 真失败保留计数,绑定/便签还原。
    console.error("[queue] fire turn failed", e);
    releasePlaceholder();
    await rollbackTurn(itemId, paneId, phase, true, effectiveWriterEpoch, placeholder);
    if (!isRemotePane) useStore.setState({ agentTarget: prevBinding, pendingAgentTargetNote: prevNote });
    return;
  }
  // 回合起跑:就地补齐占位字段(不整体换对象 —— 占位期间
  // noteQueueToolCall / noteQueueGrantRequested 写的标记要留住)。
  try {
    placeholder.conversationId =
      (await import("./llmEventListener")).getCurrentTurnConversationId() ?? "";
    placeholder.prevBinding = prevBinding;
    placeholder.prevNote = prevNote;
    placeholder.settleTimer = setTimeout(
      () => void settleQueueTurn(),
      phase === "perceive" ? PERCEIVE_SETTLE_TIMEOUT_MS
        : phase === "reflect" ? REFLECT_SETTLE_TIMEOUT_MS
        : DISPATCH_SETTLE_TIMEOUT_MS,
    );
  } catch (e) {
    console.error("[queue] fire turn completion failed", e);
    releasePlaceholder();
    await rollbackTurn(itemId, paneId, phase, true, effectiveWriterEpoch, placeholder);
    if (!isRemotePane) useStore.setState({ agentTarget: prevBinding, pendingAgentTargetNote: prevNote });
  }
}

async function rollbackTurn(
  itemId: string,
  paneId: string,
  phase: "dispatch" | "perceive" | "reflect",
  countAttempt: boolean,
  expectedWriterEpoch?: number,
  turn?: { perceiveItemIds: string[]; perceiveSettled: Set<string> },
): Promise<void> {
  // reflect 无状态可回滚(2026-09-25 spec §6.2):条目本就是 failed,
  // 归因是增强不是关键路径,回合失败静默放弃、不记账不重试。
  if (phase === "reflect") return;
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === itemId);
  if (!item) return;
  if (phase === "dispatch") {
    if (item.state !== "running") return;
    const transitioned = await st.transitionAgentTodo(
      itemId,
      "pending",
      undefined,
      undefined,
      expectedWriterEpoch,
    );
    // B-5 / review D 口径:回合从未起跑(busy / 环境闸)不烧 attempts ——
    // markAgentTodoRunning 的前置 +1 在此退回;真失败(countAttempt)
    // 保留计数。
    if (transitioned && !countAttempt) await refundAttempt(itemId, expectedWriterEpoch);
    return;
  }
  // perceive 回滚(2026-10-10):无状态可退(条目本就在 running/pending,
  // 防抖记账起火前已留;env 记账在 fireTurn 闸点已做),但兜底链不能断
  // —— 占位拒收 / busy / 环境闸时定时器已自删,不重挂则 pane 此后一直
  // idle 时条目永久滞留 running(T5 评审 Important 的补挂不变量,取代
  // 旧 verify 的「退次数 + 重挂」:perceive 无次数可退,只重挂)。
  for (const t of st.todoList) {
    const inIds = countAttempt && turn?.perceiveItemIds.includes(t.id) && !turn.perceiveSettled.has(t.id) && (!turn || !perceiveSnap.has(turn) || perceiveSnap.get(turn)!.get(t.id) === `${t.state}:${t.attempts}`), isRem = Boolean(t.target.deviceId || parseRemotePaneId(t.target.paneId ?? "") || parseRemotePaneId(paneId)); if ((t.state !== "running" && !(inIds && isRem && t.state === "pending")) || (t.state === "running" && t.target.paneId !== paneId)) continue; if (inIds) { turn!.perceiveSettled.add(t.id); if (t.state === "running") await noteSensingStuck(t.id, t.target.deviceId ? undefined : expectedWriterEpoch); else { const c = sensingStuckByItem.get(t.id); sensingStuckByItem.set(t.id, { count: (c?.count ?? 0) + 1, firstStuckAt: c?.firstStuckAt ?? queueNow() }); } } const cur = useStore.getState().todoList.find((x) => x.id === t.id); if (cur?.state === "running" && (inIds || !verifyReconcileTimers.has(t.id))) schedulePerceiveFallback(paneId, t.id, inIds ? undefined : { skipDirectCheck: true });
  }
}

/** markAgentTodoRunning 的前置 attempts+1 退回(回合从未起跑的补偿)。
 *  store 无通用 patch 通道(ledger Ruling),这条单字段回退直接 setState,
 *  与 requeueAgentTodo 的「归位才 +1」互为镜像。 */
async function refundAttempt(itemId: string, expectedWriterEpoch?: number): Promise<void> {
  await useStore.getState().patchAgentTodoList((items) =>
    items.map((t) =>
      t.id === itemId && t.state === "pending" && t.attempts > 0
        ? { ...t, attempts: t.attempts - 1 }
        : t,
    ),
    expectedWriterEpoch,
  );
}

/** chat_finished / stopAgent / settle 超时三处共用的收口(spec §5)。
 *  收尾后扫一次时机询问(chat_finished 是 spec §6 的第二触发点)。 */
export async function settleQueueTurn(expectedTurn?: object | null): Promise<void> {
  if (expectedTurn !== undefined && activeTurn !== expectedTurn) return;
  const turn = activeTurn;
  if (turn) {
    activeTurn = null;
    if (turn.settleTimer) clearTimeout(turn.settleTimer);
    await settleTurnOutcome(turn);
  }
  // 反思回合先于 drain/sweep 起火(2026-09-25 commander spec §6.1):
  // 失败归因比新派发优先;且 auto 模式的自动重试(notifyReflection 在
  // reflect 回合在途时登记 deferred)要靠 reflect settle 后的 drain 消费。
  // FIFO 逐个消费(2026-10-10 review Minor #1):activeTurn 互斥决定每个
  // settle 至多起火一个 reflect,其余条目挂回队列尾,由后续 settle 续消。
  const reflectEntries = pendingReflectItems.splice(0);
  for (const entry of reflectEntries) {
    // 拒收挂回(2026-09-25 发版 review R1 Minor-1 / R2 三态化):只在瞬态
    // 占用(llmStreaming/回合在飞)时把登记放回队列,下次 settle 重评;永久
    // 不适格(条目删除/非 failed/unpin)直接丢弃,防死登记常驻。
    if (maybeFireReflectTurn(entry.itemId, entry.writerEpoch) === "busy") {
      pendingReflectItems.push(entry);
    }
  }
  // 延迟派发 drain(R3 F1/F2)必须先于 sweepTimingAsks(R4 Major):
  // fireTurn 在第一个 await 之前同步占位 activeTurn —— 先 drain 则随后
  // sweep 的时机询问看到占位直接不标记(回合互斥),不会出现「别条目
  // 的询问抢先起跑 → 已确认的派发吃 busy 静默回滚 → askedAt 被清 →
  // 下轮重问」的多条目残留死循环。drain 重走完整闸序
  // (resolveDispatchGate 各闸此时重新求值,被闸 toast 原因;离开
  // pending 的条目被闸自然拒收)。
  if (deferredDispatches.size > 0) {
    const ids = [...deferredDispatches];
    deferredDispatches.clear();
    // drain 撞占位(reflect 刚起火 / streaming 未收口)的条目会重新
    // 登记 deferred:本次 settle 内抑制重复 toast(Minor #4,闸序不变)。
    drainSuppressToast = new Set(ids);
    try {
      const autoIds = new Set(autoDeferred); autoDeferred.clear(); for (const id of ids) await dispatchAgentTodoNow(id, autoIds.has(id));
    } finally {
      drainSuppressToast = null;
    }
  }
  sweepTimingAsks();
  // deferred 汇报主动促评(2026-10-10 round 3 review M-2):本 settle 刚
  // 清 activeTurn(可能也刚止 streaming),但「清 activeTurn」不触发
  // store 订阅 —— 只等订阅会把 deferred 汇报挂到下一次无关 store 变更
  // 才补。仍占用(drain 刚起新回合 / streaming 未收口)时评估函数内部
  // 直接返回,登记保留。
  evaluateDeferredReport();
  // IM 收尾可以是 streaming false→false,占位释放也可能从未置 streaming。
  // 先让队列完成 drain/sweep 再显式唤醒汇报,保留已确认任务的起跑优先级。
  resumeCodingReportsAfterQueueTurn();
}

function resumeCodingReportsAfterQueueTurn(): void {
  void import("./codingReports")
    .then((m) => m.resumeCodingReportsAfterTurn())
    .catch((e) => console.error("[coding-reports] queue resume failed", e));
}

async function settleTurnOutcome(turn: NonNullable<typeof activeTurn>): Promise<void> {
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === turn.itemId);
  const isRemotePane = Boolean(parseRemotePaneId(turn.paneId));
  const expectedWriterEpoch = turn.writerEpoch;
  // 绑定还原(实现注):仅当当前绑定仍是本回合设置的(tabId 仍指向回合
  // pane)才还原 prevBinding;回合进行中用户手动改了绑定则保留新绑定。
  // 便签与绑定同快照同还原(2026-09-21 R2 Nit:此前失败路径两个都还原、
  // 成功路径只还原绑定 —— 用户在回合前留下的便签会被回合的换绑便签
  // 覆写后静默丢失)。
  // report 回合不换绑(跨 pane 汇总,2026-10-10):跳过还原 —— 否则用户
  // 恰好绑定在 sections[0] 的 pane 时,settle 会把用户绑定清成 null。
  if (!isRemotePane && turn.phase !== "report" && st.agentTarget?.tabId === turn.paneId) {
    useStore.setState({
      agentTarget: turn.prevBinding,
      pendingAgentTargetNote: turn.prevNote,
    });
  }
  if (turn.phase === "report") {
    // 汇报回合收尾:对覆盖 pane 各触发一次 perceive(§4.1 触发③)——
    // 汇报读屏后证据新鲜,顺带完成感知闭环。
    for (const paneId of turn.reportPaneIds) {
      firePerceiveTurn(paneId, turn.writerEpoch);
    }
    return;
  }
  if (turn.phase === "perceive") {
    // 覆盖条目记「本轮已观察」(sweep/drain 据此走询问/派发;busy→idle
    // 边沿清掉重判,同旧口径)。running 条目本轮没拿到任何 verdict =
    // 无结论(证据不足),与显式 uncertain 同口径记一次 stuck;拿到
    // verdict 的在 notifyPerceiveVerdict 已各自处理。仍在 running 的
    // 重挂兜底等下一窗口。
    const st2 = useStore.getState(), isoNow = st2.codexRuntimeStatus?.native_capabilities_enabled !== false; for (const id of turn.perceiveItemIds) { const it = st2.todoList.find((t) => t.id === id); if (!(isoNow && (isRemotePane || (it && (it.target.deviceId || parseRemotePaneId(it.target.paneId ?? "") || parseRemotePaneId(it.watchPaneId ?? "")))))) observeDoneAt.set(id, queueNow()); if (it?.state !== "running") { turn.perceiveSettled.add(id); continue; } if (!turn.perceiveSettled.has(id)) { turn.perceiveSettled.add(id); await noteSensingStuck(id, it.target.deviceId ? undefined : expectedWriterEpoch); }
      if (useStore.getState().todoList.find((t) => t.id === id)?.state === "running") {
        schedulePerceiveFallback(turn.paneId, id);
      }
    }
    return;
  }
  if (turn.phase === "reflect") {
    // reflect 不迁状态、不挂任何兜底(2026-09-25 spec §6.2):条目保持
    // failed(ask 模式)或已被 notifyReflection 重试回 pending(auto)——
    // 两者都不需要感知兜底(那只对 running 有意义)。
    return;
  }
  if (!item || item.state !== "running") return; // dispatch 路径上条目已被其它路径落定/删除
  if (turn.phase === "dispatch") {
    if (turn.grantRequested && !turn.wroteOk) {
      // 授权未落定(B-8):回 pending 不烧 attempts。仅当授权卡仍未决策
      // 才登记待派发(2026-09-23 发版 review M-1):卡片在回合在飞期间已
      // 被批准/拒绝时,消费点(批准分流 takePendingDispatch)已过,登记
      // 再无消费者 —— 悬挂死账会被该 pane 下一张无关卡的批准意外取出,
      // 在用户毫无预期下重派一个可能已完成的任务。
      const transitioned = await st.transitionAgentTodo(
        item.id,
        "pending",
        undefined,
        undefined,
        expectedWriterEpoch,
      );
      if (!transitioned) return;
      await refundAttempt(item.id, expectedWriterEpoch);
      if (hasPendingGrantRequest(turn.paneId)) {
        try {
          if (!isRemotePane) {
            await requireLegacySchedulingWriter(expectedWriterEpoch);
          }
          const cur = useStore.getState().todoList.find((t) => t.id === turn.itemId);
          if (cur?.state === "pending" && hasPendingGrantRequest(turn.paneId)) {
            registerPendingDispatch(turn.paneId, turn.itemId, autoTurns.has(turn));
          }
        } catch {
          // authority changed / ABA: do not register pending dispatch
        }
      }
    } else if (turn.wroteOk) {
      // 派发落定:条目保持 running,挂感知兜底 —— pane 当前 idle 则 5s
      // 直验,否则等 idle 边沿;2 分钟 reconcile 长兜底防永久等待。
      // 含 M-1 场景:授权在回合在飞期间批准、LLM 重试写入成功 —— 不登记、
      // 不回 pending。
      schedulePerceiveFallback(turn.paneId, item.id);
    } else {
      // 回合真实跑过但没写进去:attempts 已计(mark 时 +1),回 pending。
      await st.transitionAgentTodo(
        item.id,
        "pending",
        undefined,
        undefined,
        expectedWriterEpoch,
      );
    }
    return;
  }
}

/** 感知结论入口(2026-10-10,spec §4.3):受理闸按**条目状态**路由而非
 *  回合 phase —— perceive 回合在途 + itemId 在覆盖集内 + 条目状态与
 *  verdict 组合合法;迟到/回合外 verdict 一律忽略(不变量保留)。
 *  T6 queueMutations 的 report 路径调用。
 *  2026-10-15(跨机 Task 8):远程条目(target.deviceId 有值)在
 *  `viaPeerFrame: true`(task_state 帧回流,notifyPeerTaskState)时豁免
 *  「perceive 回合在途且覆盖」检查 —— 远程感知发生在执行端,本机永无
 *  覆盖它的 perceive 回合;五值路由与状态组合合法性检查不变。
 *  2026-10-16(fix round 1,Moderate 3):豁免**只给 peer 帧来源** ——
 *  缺省(LLM 驱动的 queueMutations report 路径)对远程条目维持
 *  fail-closed,本机 LLM 在回合外拿到远程条目 id 也不能无证据核销/
 *  判死远程任务。 */
export async function notifyPerceiveVerdict(
  itemId: string,
  verdict: PerceiveVerdict,
  summary?: string,
  evidence?: string,
): Promise<void> {
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === itemId);
  if (!item) return;
  const turn = activeTurn;
  const coveredByTurn =
    !!turn && turn.phase === "perceive" && turn.perceiveItemIds.includes(itemId);
  if (coveredByTurn) {
    // 无结论的 stuck 补记只针对「没给任何 verdict」的条目;给了(哪怕
    // 是非法组合被下方路由忽略)不再重复记。
    turn.perceiveSettled.add(itemId);
  } else {
    return;
  }
  const expectedWriterEpoch = item.target.deviceId ? undefined : turn.writerEpoch;
  if (item.state === "running") {
    if (verdict === "completed") {
      // 验收通过 → done 留痕(2026-10-10 起不再删除,spec §3.1)。
      const applied = await st.completeAgentTodo(
        itemId,
        { verdictSummary: summary, evidence },
        undefined,
        expectedWriterEpoch,
      );
      if (applied) {
        clearItemRuntime(itemId);
        toast.info(i18n.t("chat:queue.toastDone", { title: item.title }));
      }
      return;
    }
    if (verdict === "failed") {
      const reason = evidence
        ? `${summary ?? ""}(${i18n.t("chat:todo.evidenceLabel")}:${evidence})`
        : summary ?? "";
      const applied = await st.transitionAgentTodo(
        itemId,
        "failed",
        reason,
        "agent_failed",
        expectedWriterEpoch,
      );
      if (applied) {
        toast.error(i18n.t("chat:queue.toastFailed", { title: item.title }));
        enqueueReflect(itemId, expectedWriterEpoch);
        clearItemRuntime(itemId);
      }
      return;
    }
    if (verdict === "uncertain") await noteSensingStuck(itemId, expectedWriterEpoch);
    return;
  }
  if (item.state === "pending") {
    if (verdict === "completed") {
      const applied = await st.completeAgentTodo(
        itemId,
        { verdictSummary: summary, evidence },
        undefined,
        expectedWriterEpoch,
      );
      if (applied) {
        clearItemRuntime(itemId);
        toast.info(i18n.t("chat:queue.toastObservedDone", { title: item.title }));
      }
      return;
    }
    if (verdict === "in_progress") {
      observedByItem.set(itemId, { state: "doing", ts: queueNow() });
      return;
    }
    if (verdict === "unrelated") {
      observedByItem.set(itemId, { state: "unrelated", ts: queueNow() });
      return;
    }
  }
}

// — 感知回合辅助(2026-09-22 spec §4,2026-10-10 并入 perceive)—

export function __observedForTests(itemId: string): "doing" | "unrelated" | undefined {
  return observedByItem.get(itemId)?.state;
}

/** 待观察批次与实时边沿共用同一窗格归属。 */
function pendingItemsForPane(paneId: string): AgentTodo[] {
  const st = useStore.getState();
  const info = getRunningAgent(paneId);
  const localAgentId = info?.origin ? undefined : info?.agentId;
  return st.todoList.filter((t) => t.state === "pending" && matchesTodoSignalPane(t, paneId, localAgentId));
}

// — 反思回合(2026-09-25 commander spec §6,Task 7)—

/** 反思回合起火闸(spec §6.2):增强非关键路径 —— 回合在飞/流式中一律
 *  静默放弃。三态返回(2026-09-25 发版 review R2 Minor):fired=已起火;
 *  busy=瞬态占用(llmStreaming/回合在飞),settle 消费登记时挂回下次
 *  重评;ineligible=永久不适格(条目删除/非 failed/pane 已 unpin——
 *  无屏可读归因必成空转),登记直接丢弃不挂回,防死登记常驻。 */
function maybeFireReflectTurn(
  itemId: string,
  expectedWriterEpoch?: number,
): "fired" | "busy" | "ineligible" {
  const st = useStore.getState();
  if (st.llmStreaming || activeTurn) return "busy";
  const item = st.todoList.find((t) => t.id === itemId);
  if (!item || item.state !== "failed" || !item.target.paneId) return "ineligible";
  void fireTurn(
    item.id,
    item.target.paneId,
    "reflect",
    undefined,
    item.target.deviceId ? undefined : expectedWriterEpoch,
  );
  return "fired";
}

/** 反思落账后的引擎钩子(queueMutations reflect 路径调用,2026-09-25
 *  spec §6.4):受理闸与 notifyPerceiveVerdict 同款 —— 只认本条目
 *  reflect 回合在途的结论。auto 模式且非 task_unclear 自动重试一次
 *  (autoRetriedAfterReflect 单发上限;task_unclear 缺信息,自动重试
 *  只会再失败,等人补充)。 */
export async function notifyReflection(itemId: string, cause: string): Promise<void> {
  const turn = activeTurn;
  if (turn?.itemId !== itemId || turn.phase !== "reflect") return;
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === itemId);
  if (!item || item.state !== "failed") return;
  if (st.commanderConfirmMode !== "auto") return;
  if (cause === "task_unclear" || item.autoRetriedAfterReflect) return;
  const expectedWriterEpoch = item.target.deviceId ? undefined : turn.writerEpoch;
  // retry 先、单发标记后:retryAgentTodo 会清 autoRetriedAfterReflect
  // (手动重试重置上限),顺序反过来标记会被一并清掉。标记直写
  // setState(refundAttempt 同款先例,store 无通用 patch 通道)。
  await st.retryAgentTodo(itemId, expectedWriterEpoch);
  if (useStore.getState().todoList.find((t) => t.id === itemId)?.state !== "pending") return;
  await useStore.getState().patchAgentTodoList(
    (items) =>
      items.map((t) =>
        t.id === itemId ? { ...t, autoRetriedAfterReflect: true } : t,
      ),
    expectedWriterEpoch,
    item.target.deviceId ? "remote" : "legacy",
  );
  if (!useStore.getState().todoList.find((t) => t.id === itemId)?.autoRetriedAfterReflect) return;
  // reflect 回合自己占着 activeTurn → 登记延迟派发,settle 后 drain
  // 重走完整闸序(no_grant 仍弹授权卡)。
  void dispatchAgentTodoNow(itemId, true);
}

// — 汇报回合(2026-10-10,spec §6)—

// 授权顺带汇报登记:paneId 集合(与 pendingDispatchByPane 同先例);
// 批准后 controlGrants.respondGrantRequest 分流 takePendingReport 重跑。
const pendingReportPanes = new Set<string>();

/** 授权批准分流(controlGrants.respondGrantRequest 用):取出并清除该
 *  pane 的待汇报登记,返回是否取到。 */
export function takePendingReport(paneId: string): boolean {
  return pendingReportPanes.delete(paneId);
}

/** 授权拒绝分流(controlGrants.respondGrantRequest 用,2026-10-10
 *  round 2 review Important #1):只清登记,与 clearPendingDispatch 对称 ——
 *  拒绝后残留会被后续同 tab 无关授权卡的批准误消费。 */
export function clearPendingReport(paneId: string): void {
  pendingReportPanes.delete(paneId);
}

/** 汇总进展的触发来源:手动按钮 / coding 关闭边沿 / 授权批准补跑。 */
type ReportTrigger = "manual" | "coding_off" | "grant_resume";

/** 测试钩子:当前挂起的 deferred 汇报 trigger(2026-10-10 round 4
 *  I-1 re-defer 与 M-1 归并断言用)。 */
export function __reportDeferredForTests(): string | null {
  return reportDeferred;
}

/** 边沿/分流触发的 busy 语义是「入队等空」(与用户手动点击的 toast 区分,
 *  spec §6):回合在飞 / 流式中登记一次,quiet 后补发。
 *  登记携带 trigger(2026-10-10 round 3 review I-1):grant_resume 的
 *  defer 不能套 coding_off 的「coding 重开即丢弃」复查 —— 批准分流时
 *  codingMode 开正是它的正常语义,误丢弃会让 spec §6「批准后分流重跑
 *  汇总」在「卡片于 report 回合在飞期间被批准」窗口失效(登记已被
 *  takePendingReport 消费,无补救)。 */
let reportDeferred: "coding_off" | "grant_resume" | null = null;
let reportDeferredUnsub: (() => void) | null = null;

// 在飞守卫(2026-10-10 round 9 Minor #1;round 10 Important #1 改所有权
// 令牌):入口的 llmStreaming/activeTurn 检查看不到「占位(fireReportTurn)
// 之前」的窗口 —— 自报写入 IPC + waitSelfReportSettled(≥1s)+ 逐 pane
// digest 采集(最坏 ~5s/pane)。窗口内第二次触发(手动连点 / manual 与
// 边沿交叠)会重复写自报指令、重复采集。fireProgressReport 入口领一个
// owner 令牌置位、finally 仅当令牌未易手才清除;在飞期间:manual 与
// 「手动 busy」同口径 toast,非 manual 走 deferReportTurn(与入口 busy
// 分支同通道,不另发明)。
// 为什么必须令牌(round 10):busy-abort 的 microtask 自评先于 #1 的
// finally 执行 —— 布尔版里自评清标志 → refire(#2)同步置位 → #1 的
// finally 又把 #2 的守卫清掉;令牌化后 #1 的 finally 发现 owner 已易手
// (自评已清、#2 已领新 owner)即不再误清。
let reportGuardOwner: object | null = null;

function deferReportTurn(trigger: "coding_off" | "grant_resume"): void {
  // trigger 归并取舍(2026-10-10 round 4 review M-1):grant_resume 覆盖
  // coding_off —— 语义更强(用户刚批了卡,spec §6 的分流承诺),且
  // grant_resume 免 codingMode 复查,不会因模式翻转被丢弃;coding_off
  // 后来撞 grant_resume 登记则保持不动(不能反向降级)。订阅只挂一次,
  // 覆盖登记复用既有订阅。
  if (reportDeferred === "grant_resume") return;
  if (reportDeferred === "coding_off" && trigger === "coding_off") return;
  reportDeferred = trigger;
  reportDeferredUnsub ??= useStore.subscribe((s) => {
    if (s.llmStreaming || activeTurn) return;
    evaluateDeferredReport();
  });
}

/** deferred 汇报的统一评估点(round 3 M-2):订阅唤醒与 settleQueueTurn
 *  尾部主动促评共用 —— settle 清 activeTurn 不触发 store 订阅,只靠前
 *  者会把 deferred 汇报挂到「下一次无关 store 变更」才补。仍占用(流式
 *  中 / drain 刚起新回合)时保持登记,由订阅或下次促评再评。
 *  codingMode 复查只对 coding_off 边沿生效(round 2 Minor #3:defer
 *  期间用户重开 coding,「coding 关 → 只读汇总」语义已失效,丢弃);
 *  grant_resume 不复查(round 3 I-1)。refire 传回原 trigger。
 *  语义(round 4 I-1):评估即消费(登记取出 + 退订);refire 在
 *  「消费 → fireReportTurn 占位」窗口内被普通 host 回合 busy 抢先时,
 *  由 fireReportTurn 的 busy-abort 分支重新登记(非 manual);环境闸
 *  (无 key / auth / 付费)一次性,不再登记(见 fireReportTurn 注释)。 */
function evaluateDeferredReport(): void {
  const st = useStore.getState();
  if (st.llmStreaming || activeTurn) return;
  const trigger = reportDeferred;
  if (!trigger) return;
  reportDeferred = null;
  reportDeferredUnsub?.();
  reportDeferredUnsub = null;
  if (trigger === "coding_off" && st.codingMode) return;
  // .catch(round 11):同 coding 边沿调用点的口径,防 unhandled rejection。
  void fireProgressReport(trigger)
    .catch((e) => console.error("[queue] progress report failed", e));
}

/** 等自报落屏:写入后 agent 先翻 busy;1s 引导后每 500ms 轮询注册表,
 *  全部 idle(或 pane 消失)或 30s 超时即返回。queueNow 注入时钟,测试
 *  用 fake timers 驱动,不写绝对墙钟断言。 */
function waitSelfReportSettled(paneIds: string[]): Promise<void> {
  return new Promise((resolve) => {
    const deadline = queueNow() + REPORT_SELF_REPORT_TIMEOUT_MS;
    const tick = () => {
      const allIdle = paneIds.every((p) => {
        const info = getRunningAgent(p);
        return !info || info.state === "idle";
      });
      if (allIdle || queueNow() >= deadline) {
        resolve();
        return;
      }
      setTimeout(tick, 500);
    };
    setTimeout(tick, 1_000);
  });
}

/** 汇总进展(spec §6):手动按钮 / coding 关闭边沿 / 授权批准补跑 三入口。
 *  流程:收集有 pending/running 条目的 pane → coding 开的 pane 逐个
 *  自报(已授权直写;未授权弹卡登记,本轮不等)→ 等落屏 → 起 report
 *  回合(phase "report",activeTurn 互斥,mustReply)→ settle 时对覆盖
 *  pane 触发 perceive(§4.1 触发③)。 */
export async function fireProgressReport(trigger: ReportTrigger): Promise<void> {
  const st = useStore.getState(), iso = st.codexRuntimeStatus?.native_capabilities_enabled !== false; let items = st.todoList.filter((t) => (t.state === "pending" || t.state === "running") && (!iso || !(t.target.deviceId || (t.target.paneId && parseRemotePaneId(t.target.paneId)))));
  if (items.length === 0) {
    if (trigger === "manual") toast.info(i18n.t("chat:queue.reportEmpty"));
    return;
  }
  // 在飞守卫(round 9 Minor #1):占位前的自报/采集窗口内再次触发 ——
  // manual 与「手动 busy」同口径 toast;非 manual 走 defer(复用
  // deferReportTurn,第一次的 report 回合 settle 后由促评补跑)。
  if (reportGuardOwner !== null) {
    if (trigger === "manual") {
      toast.info(i18n.t("chat:queue.reportBusy"));
    } else {
      deferReportTurn(trigger);
    }
    return;
  }
  if (st.llmStreaming || activeTurn) {
    if (trigger === "manual") {
      toast.info(i18n.t("chat:queue.reportBusy"));
    } else {
      // 登记携带 trigger(round 3 I-1):grant_resume 的 defer 在消费点
      // 不套 coding_off 的 codingMode 复查。
      deferReportTurn(trigger);
    }
    return;
  }
  const guardOwner = {};
  reportGuardOwner = guardOwner;
  try {
  const isRemoteTarget = (item: AgentTodo): boolean => item.target.paneId
    ? Boolean(parseRemotePaneId(item.target.paneId))
    : Boolean(item.target.deviceId);
  const hasRemoteTarget =
    items.some((t) => Boolean(t.target.deviceId) || isRemoteTarget(t));
  let localWriterEpoch: number | undefined;
  if (items.some((t) => !isRemoteTarget(t))) {
    try {
      localWriterEpoch = (await requireLegacySchedulingWriter()).writer_epoch;
    } catch {
      if (!hasRemoteTarget) return;
      // 本机协调权威仍可汇总远程任务，只收集各自通过权限校验的窗格。
      items = items.filter(isRemoteTarget);
    }
  }
  if (hasRemoteTarget) {
    try { await requireRemoteTodoWriter(); } catch { return; }
  }
  const paneIds = [...new Set(items.map((t) => t.target.paneId).filter((p): p is string => !!p))];
  const written: string[] = [];
  if (st.codingMode) {
    for (const paneId of paneIds) {
      const info = getRunningAgent(paneId);
      if (!info || isTerminalOnlyAgent(info.agentId)) continue;
      const parsedRemote = parseRemotePaneId(paneId);
      if (parsedRemote) {
        if (!info.generation || info.accessMode !== "control") continue;
        const device = listPeerDevices().find((d) => d.device_id === parsedRemote.deviceId);
        if (!device?.online || device.incompatible_version) continue;
        try {
          await requireRemoteTodoWriter();
        } catch {
          continue;
        }
        if (useStore.getState().codexRuntimeStatus?.native_capabilities_enabled !== false) continue;
        selfReportSuppress.add(paneId);
        try {
          const res = await peerAgentWrite({
            deviceId: parsedRemote.deviceId,
            paneId: parsedRemote.tabId,
            agentId: info.agentId,
            generation: info.generation,
            text: i18n.t("chat:queue.reportSelfReportInstr"),
            submit: true,
            queueOnGrant: false,
            origin: { kind: "todo_dock", todo_id: `report:${paneId}` },
          });
          if (res.status === "ok") {
            written.push(paneId);
          } else {
            selfReportSuppress.delete(paneId);
          }
        } catch {
          selfReportSuppress.delete(paneId);
        }
        continue;
      }
      if (isGranted(paneId)) {
        try {
          await requireLegacySchedulingWriter(localWriterEpoch);
          selfReportSuppress.add(paneId);
          await agentCommand(paneId, i18n.t("chat:queue.reportSelfReportInstr"), info.agentId);
          written.push(paneId);
        } catch {
          selfReportSuppress.delete(paneId);
        }
      } else {
        try {
          await requireLegacySchedulingWriter(localWriterEpoch);
          const outcome = await controlGrantRequest(paneId);
          await requireLegacySchedulingWriter(localWriterEpoch);
          if (outcome === "already_granted") {
            if (await healGrantMirrorFromRust(paneId)) {
              selfReportSuppress.add(paneId);
              try {
                await requireLegacySchedulingWriter(localWriterEpoch);
                await agentCommand(paneId, i18n.t("chat:queue.reportSelfReportInstr"), info.agentId);
                written.push(paneId);
              } catch {
                selfReportSuppress.delete(paneId);
              }
            }
          } else {
            const hasItem = useStore.getState().todoList.some(
              (t) => t.target.paneId === paneId && (t.state === "pending" || t.state === "running"),
            );
            if (hasItem) pendingReportPanes.add(paneId);
          }
        } catch { /* 弹卡失败同退化 */ }
      }
    }
    if (written.length > 0) await waitSelfReportSettled(written);
  }
  const sections = paneIds.map((paneId) => {
    const info = getRunningAgent(paneId);
    return {
      rawPaneId: paneId,
      paneId: formatPromptPaneRef(paneId),
      label: info?.instanceId ?? items.find((t) => t.target.paneId === paneId)?.target.agentId ?? paneId,
      titles: items.filter((t) => t.target.paneId === paneId).map((t) => t.title),
      repoDigest: null as string | null,
    };
  });
  const digests = await Promise.all(
    sections.map((s) =>
      parseRemotePaneId(s.rawPaneId) ? Promise.resolve(null) : fetchRepoDigest(s.rawPaneId),
    ),
  );
  sections.forEach((s, i) => { s.repoDigest = digests[i] ?? null; });
  if (sections.length === 0) {
    if (trigger === "manual") toast.info(i18n.t("chat:queue.reportNoInstance"));
    return;
  }
  await fireReportTurn(
    sections.map(({ paneId, label, titles, repoDigest }) => ({ paneId, label, titles, repoDigest })),
    trigger,
    sections.map((s) => s.rawPaneId),
    localWriterEpoch,
  );
  } finally {
    // 所有权令牌(round 10 Important #1):busy-abort 的 microtask 自评
    // 先于本 finally 执行,refire 可能已领新 owner —— 仅当令牌未易手
    // 才清除,不误拆 refire 的守卫。
    if (reportGuardOwner === guardOwner) reportGuardOwner = null;
  }
}

async function fireReportTurn(
  sections: { paneId: string; label: string; titles: string[]; repoDigest: string | null }[],
  trigger: ReportTrigger,
  rawPaneIds: string[] = sections.map((s) => s.paneId),
  expectedLocalWriterEpoch?: number,
): Promise<void> {
  if (sections.length === 0) return;
  const st = useStore.getState();
  if (st.llmStreaming || activeTurn) {
    if (trigger === "manual") {
      toast.info(i18n.t("chat:queue.reportBusy"));
    } else {
      deferReportTurn(trigger);
    }
    return;
  }
  const placeholder = {
    paneId: rawPaneIds[0]!, itemId: "", phase: "report" as const,
    conversationId: "", wroteOk: false, grantRequested: false,
    prevBinding: null as AgentTargetBinding | null,
    prevNote: null as string | null,
    settleTimer: null as ReturnType<typeof setTimeout> | null,
    perceiveItemIds: [] as string[], perceiveSettled: new Set<string>(),
    reportPaneIds: rawPaneIds,
    writerEpoch: expectedLocalWriterEpoch,
  };
  activeTurn = placeholder;
  const releasePlaceholder = () => {
    if (activeTurn !== placeholder) return;
    activeTurn = null;
    resumeCodingReportsAfterQueueTurn();
  };
  const epoch = dispatchEpoch;
  try {
  const m = await import("./llm");
  if (epoch !== dispatchEpoch) { releasePlaceholder(); return; }
  const llm = st.llm;
  if (!hasUsableChatCredential(llm)) { releasePlaceholder(); return; }
  const { snapshot, settled } = useAuth.getState();
  if (!settled || !snapshot) { releasePlaceholder(); return; }
  if (!snapshotHasPaidAccess(snapshot)) { releasePlaceholder(); return; }
  if (rawPaneIds.some((p) => !parseRemotePaneId(p))) {
    try { await requireLegacySchedulingWriter(expectedLocalWriterEpoch); } catch { releasePlaceholder(); return; }
  }
  if (rawPaneIds.some((p) => Boolean(parseRemotePaneId(p)))) {
    try { await requireRemoteTodoWriter(); } catch { releasePlaceholder(); return; }
  }
  const dropRemRep = () => { const kept = sections.map((s, i) => ({ s, p: rawPaneIds[i]! })).filter((x) => !parseRemotePaneId(x.p)); sections = kept.map((x) => x.s); rawPaneIds = kept.map((x) => x.p); placeholder.reportPaneIds = rawPaneIds; return kept.length > 0; }; if (useStore.getState().codexRuntimeStatus?.native_capabilities_enabled !== false && !dropRemRep()) { releasePlaceholder(); if (deferredDispatches.size > 0 && !activeTurn && !useStore.getState().llmStreaming) void settleQueueTurn(); return; } const hasRemRep = rawPaneIds.some((p) => Boolean(parseRemotePaneId(p))); let isoAbortedRep = false; const outcome = await m.runAgent({ userText: buildReportPrompt(sections), displayText: i18n.t("chat:queue.reportDisplay"), messageKind: "host", mustReply: true, agentTargetOverride: null, ...(hasRemRep ? { isTargetCurrent: () => { const ok = useStore.getState().codexRuntimeStatus?.native_capabilities_enabled === false; if (!ok) isoAbortedRep = true; return ok; } } : {}) }); if (isoAbortedRep && outcome === "failed" && deferredDispatches.size > 0) queueMicrotask(() => { if (!activeTurn && !useStore.getState().llmStreaming && deferredDispatches.size > 0) void settleQueueTurn(); });
  if (outcome !== "started") {
    // 占位之后、runAgent 之前还有 await import("./llm") 一个 microtask
    // yield:竞争方在该窗口内置 streaming 时 runAgent 返回 "busy" ——
    // 非 manual 重新登记(2026-10-10 round 5 Minor #1,与入口 busy 分支
    // 及 busy-abort 同口径);"failed" 是终态,与环境闸一次性口径一致
    // 不登记;manual 维持静默放弃(用户自己会再点)。
    const redefer = trigger !== "manual" && outcome === "busy";
    if (redefer) deferReportTurn(trigger);
    releasePlaceholder();
    if (redefer) {
      // convBusy 变体(2026-10-10 round 6 M-1):竞争回合可能已在
      // runAgent 内部自行复位 streaming(llm.ts 票据未易手的 convBusy
      // 分支)—— 那次 store 变更发生在 deferReportTurn 注册订阅之前,
      // 且竞争回合已死、不会再有 chat_finished,只等订阅会把登记挂到
      // 「下一次无关 store 变更」才补。释放占位后补一个 microtask 自评
      // 兜底:evaluateDeferredReport 第一道闸(streaming/activeTurn)
      // 此时必过,当场起火;若竞争回合其实还活着(streaming 仍 true),
      // 自评不消费、登记照旧等订阅,无害。manual/failed 分支刻意不补。
      queueMicrotask(() => {
        // 真实排序(round 10 Important #1 修正):本 microtask 先于 #1 的
        // finally 执行。refire 入口到「领新 owner」之间全同步(无
        // await),若此处不清 owner,refire 会被在飞守卫挡回;清掉 #1
        // 的 owner 后 refire 领新 owner,#1 的 finally 随后因令牌已易手
        // 不再误清(布尔版在此被 #1 的 finally 拆掉 refire 守卫 —— 那
        // 句「finally 的重复清除无害」是错误推理)。
        reportGuardOwner = null;
        evaluateDeferredReport();
      });
    }
    return;
  }
  placeholder.conversationId =
    (await import("./llmEventListener")).getCurrentTurnConversationId() ?? "";
  placeholder.settleTimer = setTimeout(() => void settleQueueTurn(), PERCEIVE_SETTLE_TIMEOUT_MS);
  } catch (e) {
    // rethrow 路径(import / runAgent / 补字段三处 await 全覆盖):与
    // outcome "failed" 同口径 —— 终态不再登记 defer;释放占位防泄漏。
    console.error("[queue] fire report turn failed", e);
    releasePlaceholder();
  }
}

async function failItem(
  itemId: string,
  failReason: string,
  failCause: AgentTodoFailCause = "agent_failed",
  expectedWriterEpoch?: number,
): Promise<void> {
  const st = useStore.getState();
  const item = st.todoList.find((t) => t.id === itemId);
  if (!item) return;
  const applied = await st.transitionAgentTodo(
    itemId,
    "failed",
    failReason,
    failCause,
    item.target.deviceId ? undefined : expectedWriterEpoch,
  );
  if (applied) {
    toast.error(i18n.t("chat:queue.toastFailed", { title: item.title }));
    clearItemRuntime(itemId);
  }
}

function clearItemRuntime(itemId: string): void {
  const sensingChanged = sensingStuckByItem.delete(itemId);
  envBlockedSinceByItem.delete(itemId);
  askedAt.delete(itemId);
  observedByItem.delete(itemId);
  observeDoneAt.delete(itemId);
  const reconcile = verifyReconcileTimers.get(itemId);
  if (reconcile) {
    clearTimeout(reconcile);
    verifyReconcileTimers.delete(itemId);
  }
  const direct = verifyDirectTimers.get(itemId);
  if (direct) {
    clearTimeout(direct);
    verifyDirectTimers.delete(itemId);
  }
  // 所有清理完成后才通知，订阅者同步建立的新轮不能被后续清理删除。
  if (sensingChanged) bumpSensingVersion();
}

/** 感知电平兜底(B-3 语义保留):条目在 running 且 pane 当前已 idle →
 *  VERIFY_SETTLE_DELAY_MS 后直验;另挂 2 分钟 reconcile 防永久等待
 * (idle 边沿已在派发回合内被消费、之后 pane 一直 idle 再无新事件)。
 * 直验/reconcile 到点后的 pane 状态复查统一在 firePerceiveTurn 入口
 * (2026-09-25:此处查的是「挂账时」的状态,定时器到点时可能已翻 busy)。 */
function schedulePerceiveFallback(
  paneId: string,
  itemId: string,
  opts: { skipDirectCheck?: boolean } = {},
): void {
  const prev = verifyReconcileTimers.get(itemId);
  if (prev) clearTimeout(prev);
  const info = getRunningAgent(paneId);
  // B-6:感知只由 idle 触发 —— waiting 是「干到一半停在确认画面」,
  // 直验会让感知 LLM 读屏看到半成品误判 failed。
  if (!opts.skipDirectCheck && info && info.state === "idle") {
    const prevCheck = verifyDirectTimers.get(itemId);
    if (prevCheck) clearTimeout(prevCheck);
    verifyDirectTimers.set(
      itemId,
      setTimeout(() => {
        verifyDirectTimers.delete(itemId);
        firePerceiveTurn(paneId);
      }, VERIFY_SETTLE_DELAY_MS),
    );
  }
  verifyReconcileTimers.set(
    itemId,
    setTimeout(() => {
      verifyReconcileTimers.delete(itemId);
      const item = useStore.getState().todoList.find((t) => t.id === itemId);
      // 不设 !activeTurn 守卫(2026-09-21 T5 评审 Important):activeTurn
      // 被他条目占用时 fireTurn 占位拒收,rollbackTurn 会以
      // skipDirectCheck 补挂兜底(v2.3.4 reconcileQueue 的补挂语义)——
      // 守卫会让兜底静默丢弃,该 pane 此后一直 idle 时条目永久滞留
      // running。
      if (item?.state === "running") firePerceiveTurn(paneId);
    }, DISPATCHED_RECONCILE_MS),
  );
}

// — 时机询问(spec §6,取代 auto 派发)—

/** chat_finished 后(settleQueueTurn)扫一次:pending 条目逐个
 *  maybeObserveOrAsk(内部先读账/观察,再决定要不要问)。 */
export function sweepTimingAsks(): void {
  for (const item of useStore.getState().todoList) {
    if (item.state !== "pending") continue;
    maybeObserveOrAsk(item);
  }
}

/** 无钉条目的信号实例兜底(2026-10-15,Task 8 fix round 1 设备感知化):
 *  本地条目只匹配本机实例(!a.origin),远程条目只匹配目标设备上的
 *  远程实例 —— 跨机后「同 agentId」不再是充分归属条件(本机同 agentId
 *  实例的空闲与远程任务的时机无关)。maybeObserveOrAsk / askExecutionImpl
 *  两处兜底共用。 */
function findIdleSignalInstance(item: AgentTodo): RunningAgentInfo | undefined {
  const deviceId = item.target.deviceId;
  return listRunningAgents().find(
    (a) =>
      a.agentId === item.target.agentId &&
      a.state === "idle" &&
      (deviceId ? a.origin?.deviceId === deviceId : !a.origin),
  );
}

/** 显式观察与执行窗格优先。只指定远程设备时，使用时机询问选中的同一个空闲实例。 */
function matchesTodoSignalPane(item: AgentTodo, paneId: string, localAgentId?: string): boolean {
  const pinned = item.watchPaneId ?? item.target.paneId;
  if (pinned) return pinned === paneId;
  const deviceId = item.target.deviceId;
  if (!deviceId) return localAgentId === item.target.agentId;
  return parseRemotePaneId(paneId)?.deviceId === deviceId && findIdleSignalInstance(item)?.paneId === paneId;
}

/** 时机决策(spec §5.1,Task 7):先读账(doing 抑制),证据未判过且台账
 *  非空的先观察,观察过才问用户。busy→idle 边沿与 sweepTimingAsks 的
 *  统一入口。 */
function maybeObserveOrAsk(item: AgentTodo): void {
  // doing 抑制:正在做就不打扰,等下一个 busy→idle 边沿重判(边沿清理
  // 块会清掉 observedByItem 结论,见 handleQueueInteraction);边沿一直
  // 不来时 TTL(10min)兜底解除。
  const obs = observedByItem.get(item.id);
  if (obs?.state === "doing" && Date.now() - obs.ts < OBSERVED_DOING_TTL_MS) {
    return;
  }
  const signalPaneId =
    item.watchPaneId ??
    item.target.paneId ??
    findIdleSignalInstance(item)?.paneId;
  const info = signalPaneId ? getRunningAgent(signalPaneId) : undefined;
  if (!info || info.state !== "idle") return; // 时机未熟
  // 台账非空才感知(无证据的感知是空转);感知 settle 后 sweep 再来,
  // 届时 observeDoneAt 已落,自然走到询问。
  const isRemObs = Boolean(item.target.deviceId || parseRemotePaneId(item.target.paneId ?? "") || parseRemotePaneId(info.paneId)); if (isRemObs && useStore.getState().codexRuntimeStatus?.native_capabilities_enabled !== false) return; if (!observeDoneAt.has(item.id) && ledgerEntries(info.paneId).length > 0) { if (isRemObs && (sensingStuckByItem.get(item.id)?.count ?? 0) >= SENSING_STUCK_MAX) return; firePerceiveTurn(info.paneId); return; } if (useStore.getState().commanderConfirmMode === "auto") { void dispatchAgentTodoNow(item.id, true); return; }
  askExecutionImpl(item);
}

/** 单条目时机询问。闸序(对齐 agentActivation.fireStatusReport):
 *  dedup → 信号 pane 在跑且 idle(watchPaneId 优先于 target.paneId;
 *  时机未熟不标记,等下一个边沿)→ busy(llmStreaming,同步检查,
 *  不标记)→ 标记后 host 回合(apiKey/auth 闸在链内,失败保持标记
 *  —— 本轮时机不再追问)。dedup 在发链前同步记账:edge 与 sweep 并发
 *  触发同一条目时只有一条链,不会因 await 窗口双发询问。
 *  调用一律经 maybeObserveOrAsk(读账/观察前置),不直接调本函数。 */
function askExecutionImpl(item: AgentTodo): void {
  if (askedAt.has(item.id)) return;
  // 兜底解析走设备感知的 findIdleSignalInstance(2026-10-15,Task 8
  // fix round 1):本地条目不误匹配远程实例、远程条目不错指本机 pane
  // (否则询问标签与后续派发目标错位)。
  const signalPaneId =
    item.watchPaneId ??
    item.target.paneId ??
    findIdleSignalInstance(item)?.paneId;
  const info = signalPaneId ? getRunningAgent(signalPaneId) : undefined;
  if (!info || info.state !== "idle") return; // 时机未熟,不标记
  // busy(回合互斥)是临时态:不标记,等下一触发点。llmStreaming 之外
  // 还要看 activeTurn(R4 Major):settle 的 drain 先于 sweep 同步占位
  // (llmStreaming 要等 runAgent 入口才置位,有微任务窗口),只看
  // streaming 会让询问与延迟派发在同一 settle 内抢锁。
  if (useStore.getState().llmStreaming || activeTurn) return;
  askedAt.set(item.id, Date.now());
  void fireTimingAsk(item, info);
}

async function fireTimingAsk(item: AgentTodo, info: RunningAgentInfo): Promise<void> {
  try {
    const m = await import("./llm");
    try {
      if (item.target.deviceId) {
        await requireRemoteTodoWriter();
      } else {
        await requireLegacySchedulingWriter();
      }
    } catch {
      return;
    }
    const st = useStore.getState();
    // await 窗口内条目可能已离开 pending(用户手动派发 / 删除;dedup
    // 由模块级订阅同步清,这里只需早退)。
    const cur = st.todoList.find((t) => t.id === item.id);
    if (!cur || cur.state !== "pending") return;
    const llm = st.llm;
    // 凭据闸(Phase 3 Task 4):缺凭据(非内置 / 非本地 / 无 apiKey / 非
    // OAuth)时回合只会换回「请配置 apiKey」的报错,静默放弃并保持标记
    // (本轮时机不再追问,等下一信号或用户手动处理)。
    if (!hasUsableChatCredential(llm)) {
      return;
    }
    // auth 闸(对齐 fireStatusReport):快照未落定 / 未登录 / 订阅或试用失效时
    // 静默放弃并保持标记(桌面 Chat 统一要求有效订阅或 7 天试用)。
    const { snapshot, settled } = useAuth.getState();
    if (!settled || !snapshot) {
      return;
    }
    if (!snapshotHasPaidAccess(snapshot)) {
      return;
    }
    // 晚到 busy(记账后别的回合抢先):不烧这次询问机会,退回标记。
    // activeTurn 同口径(2026-09-21 发版 R5 M1):settle drain 的延迟派发
    // fireTurn 同步占位后、runAgent 入口置 streaming 前还有微任务窗口
    // —— 只看 streaming 会让本次(未确认的)询问抢先起跑,把用户已确认
    // 的派发弹回 pending 并清 askedAt 重问;询问方退让才是对的输家方向。
    if (st.llmStreaming || activeTurn) {
      askedAt.delete(item.id);
      return;
    }
    const wire = i18n.t("chat:todo.askExecutionPrompt", {
      label: info.instanceId || info.displayName || cur.target.agentId,
      title: cur.title,
      brief: cur.brief,
      // precondition 行自成片段(空串时不留残句),模板只放占位符。
      precondition: cur.precondition
        ? i18n.t("chat:todo.askExecutionPrecondition", { precondition: cur.precondition })
        : "",
      id: cur.id,
    });
    // mustReply(2026-09-29 复审 #3):时机询问是「等用户拍板」的回合,
    // 不允许静默收场 —— Rust 确认静默后注入纠偏 nudge 重试一次。
    // interactionNotice(2026-10-07,IM 镜像降噪 ②):时机询问由 watcher
    // busy→idle 边沿触发,本回合镜像出卡即承载该事件 —— 携带标记让
    // Rust 消费同 (pane, idle) 的延迟通知,不再「通知 + 询问卡」双发。
    const outcome = await m.runAgent({
      userText: wire,
      displayText: cur.title,
      messageKind: "host",
      mustReply: true,
      ...(parseRemotePaneId(info.paneId)
        ? {}
        : { interactionNotice: { tab_id: info.paneId, kind: "idle" }, agentTargetOverride: null }), ...((cur.target.deviceId || parseRemotePaneId(cur.target.paneId ?? "") || parseRemotePaneId(info.paneId)) ? { isTargetCurrent: () => useStore.getState().codexRuntimeStatus?.native_capabilities_enabled === false } : {}),
    });
    // 闸后到发出之间被别的回合抢先(busy):不烧这次询问机会。
    if (outcome === "busy") askedAt.delete(item.id);
  } catch (e) {
    console.error("[todo] timing ask turn failed", e);
  }
}

onPeerLiveAgentEvent((evt) => {
  void handleQueueInteraction(evt);
});
onPeerRemotePaneExit((paneId) => {
  void normalizeTodoListOnAgentExit(paneId);
});
