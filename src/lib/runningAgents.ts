// 运行中 agent 状态栏(2026-09-14,spec docs/superpowers/specs/
// 2026-09-14-running-agents-sidebar-design.md):
// 模块级事实状态(Map + 订阅器,同 interactionNotices/controlGrants 范式,
// 不进 zustand persist —— 易失状态持久化会回放僵尸「运行中」)。
// 首屏 agentStatusSnapshot 全量,之后 tui:interaction 事件增量;
// 实例 ID(显示名 + 全局递增序号)退出不复用;事件先行的裸 id 前缀
// 在首个 snapshot 到达后纠正为正式显示名(序号不变)。

import type { AgentStatusEntry, AgyStatus } from "./tauri";
import type { PeerAccessMode } from "./peer";
import { isTerminalOnlyAgent } from "./antigravity";
import type { AgentUiStatus, TuiInteractionPayload } from "./tauri";
import { agentStatusSnapshot } from "./tauri";
import { findPaneById, useStore } from "./store";
import { isHostedSession, isSurvivingHostedPane } from "./ptyHostState";

export interface RunningAgentInfo {
  /** wire 的 tab_id,实为 paneId。 */
  paneId: string;
  agentId: string;
  displayName: string;
  /** 面向用户的实例 ID:`<显示名> #<全局序号>`,三处 UI 统一把手。 */
  instanceId: string;
  /** instanceId 的数值形式(与 `#N` 后缀同源)。本机实例由本模块分配;
   *  远程实例取发送端序号(peer 帧 `instance_number`),旧端缺字段时才
   *  回退本机分配。只是展示元数据 —— 不参与路由 / 授权 / 换代。 */
  instanceNumber: number;
  state: "waiting" | "idle" | "running";
  agyState?: NonNullable<AgyStatus["state"]>;
  excerpt: string;
  /** 2026-09-17:excerpt 是「保留的最近摘要」而非本次状态迁移带来的
   *  (busy/resolved 空摘要兜底)—— UI 据此加「最近」标记,避免把陈旧
   *  画面内容当成 agent 此刻正在做的事。 */
  excerptSticky: boolean;
  options: { key: string; label: string }[];
  /** 状态栏解析(2026-09-20,status_update 事件 / snapshot 携带):
   *  模型 / thinking / 权限模式 / context 用量,缺段即缺 key。 */
  status?: AgentUiStatus;
  /** cwd / 项目标签(2026-10-17,跨机卡片字段对齐):远程实例由 peer
   *  agent_event 帧携带(对端注册表快照,已 scrub);本地实例为 undefined
   *  —— 本机卡片仍从 store 的 pane.cwd / pane.project 渲染,不重复存。 */
  cwd?: string;
  project?: string;
  /** 2026-11-30(项目维度侧栏归组):远程实例由对端经 OS 核验 cwd 探测
   *  并脱敏归一化后随 peer 帧携带;本地实例由前端 gitProjectCache 解析。 */
  repoKey?: string;
  gitBranch?: string;
  /** 出现顺序(列表排序的稳定键)。 */
  seq: number;
  /** 远程实例来源(跨机协同):本地实例缺省。 */
  origin?: { deviceId: string; deviceName: string };
  /** 远程实例准入级别(v2 节点协议):observe 仅观测，control 观测并操控；本地实例缺省。 */
  accessMode?: PeerAccessMode;
  /** 远端事实的实例身份与当前菜单的一次性票；不作本机运行时状态。 */
  generation?: string;
  waitingToken?: string;
  /** 本次 WebView 内的菜单代次，不进入 IPC 或持久化。 */
  waitingRevision?: number;
}

/** 远程实例来源(跨机协同 Task 7)。 */
export interface RemoteAgentOrigin {
  deviceId: string;
  deviceName: string;
}

/** peer 帧携带的附加展示字段(2026-10-17,跨机卡片字段对齐):与
 *  TuiInteractionPayload 分开传 —— 后者是 Rust watcher 的 wire 镜像
 *  (键集合有 tripwire),cwd / project 刻意不走 watcher payload。
 *  `instanceNumber`(2026-11-16):发送端展示序号,与 cwd / project 同
 *  理由 peer 帧单独携带;缺失 = 旧端 / 序号尚未同步。 */
export interface RemoteAgentMeta {
  cwd?: string;
  project?: string;
  repoKey?: string;
  gitBranch?: string;
  generation?: string;
  waitingToken?: string;
  instanceNumber?: number;
  accessMode?: PeerAccessMode;
}

/** 展示序号形状收窄:只接受正整数安全整数。`0`、负数、小数、NaN、
 *  Infinity、超出 `Number.MAX_SAFE_INTEGER`、非 number 一律 undefined
 *  (调用方据此走原回退编号)。TS 投影与 peer 接收端共用同一判定。 */
export function narrowInstanceNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1
    ? value
    : undefined;
}

/** meta → 增量补丁:undefined 的段不覆盖已有值(对齐 status 的
 *  Some→None 保留口径,旧版对端帧缺这两个键时不清掉旧值)。 */
function metaPatch(meta?: RemoteAgentMeta): RemoteAgentMeta {
  const patch: RemoteAgentMeta = {};
  if (meta?.cwd !== undefined) patch.cwd = meta.cwd;
  if (meta?.project !== undefined) patch.project = meta.project;
  if (meta?.repoKey !== undefined) patch.repoKey = meta.repoKey;
  if (meta?.gitBranch !== undefined) patch.gitBranch = meta.gitBranch;
  if (meta?.generation !== undefined) patch.generation = meta.generation;
  if (meta && "waitingToken" in meta) patch.waitingToken = meta.waitingToken;
  if (meta?.accessMode !== undefined) patch.accessMode = meta.accessMode;
  const instanceNumber = narrowInstanceNumber(meta?.instanceNumber);
  if (instanceNumber !== undefined) patch.instanceNumber = instanceNumber;
  return patch;
}

/** 远端 meta 合并到已有条目:序号被权威纠正时同步重写 `instanceId`
 *  (显示名前缀不变);来源设备改名时同步刷新 `origin.deviceName`。 */
function mergeRemoteMeta(
  current: RunningAgentInfo,
  patch: RemoteAgentMeta,
  origin?: RemoteAgentOrigin,
): RunningAgentInfo {
  const next = { ...current, ...patch };
  if (origin && (origin.deviceId !== current.origin?.deviceId || origin.deviceName !== current.origin?.deviceName)) {
    next.origin = { ...origin };
  }
  if (
    patch.instanceNumber !== undefined &&
    patch.instanceNumber !== current.instanceNumber
  ) {
    next.instanceNumber = patch.instanceNumber;
    next.instanceId = `${current.displayName} #${patch.instanceNumber}`;
  }
  return next;
}

/** 状态行字段表(与 Rust `AgentUiStatus` / `src/lib/tauri.ts` 镜像同源):
 *  sameStatus 与 peerSync 的形状收窄共用,新增字段只改这一处。
 *  `satisfies Record<keyof AgentUiStatus, true>` 让「接口加字段但漏改表」
 *  变成编译错误(否则 peer 帧静默丢字段、sameStatus 漏比)。 */
const AGENT_STATUS_KEY_SET = {
  model: true,
  thinking: true,
  permission: true,
  context_pct: true,
  context_detail: true,
} satisfies Record<keyof AgentUiStatus, true>;
export const AGENT_STATUS_FIELDS = Object.keys(
  AGENT_STATUS_KEY_SET,
) as Array<keyof AgentUiStatus>;

/** 状态行按值相等(2026-10-17 review round-2):peer 帧每次反序列化都是
 *  新对象,引用比较会把内容相同的 status 误判成变化,让幂等补推仍然
 *  notify —— 必须逐字段比。 */
function sameStatus(a?: AgentUiStatus, b?: AgentUiStatus): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  for (const key of AGENT_STATUS_FIELDS) {
    if (a[key] !== b[key]) return false;
  }
  return true;
}

const REMOTE_PANE_PREFIX = "remote:";

/** 远程实例 paneId 合成:`remote:<deviceId>:<tabId>`(deviceId 是 ULID,
 *  不含 `:`,与本地 UUID paneId 永不撞)。 */
export function remotePaneId(deviceId: string, tabId: string): string {
  return `${REMOTE_PANE_PREFIX}${deviceId}:${tabId}`;
}

/** remotePaneId 的逆运算;非 remote: 前缀 / 形状不合法一律 null(fail-closed)。 */
export function parseRemotePaneId(
  paneId: string,
): { deviceId: string; tabId: string } | null {
  if (!paneId.startsWith(REMOTE_PANE_PREFIX)) return null;
  const rest = paneId.slice(REMOTE_PANE_PREFIX.length);
  const idx = rest.indexOf(":");
  if (idx <= 0 || idx === rest.length - 1) return null;
  return { deviceId: rest.slice(0, idx), tabId: rest.slice(idx + 1) };
}

const agents = new Map<string, RunningAgentInfo>(); // paneId → info
// 每个存活 pane 最多一份。退出保留修订水位，清空的旧状态不能覆盖新实例。
const agyStatuses = new Map<string, AgyStatus>();

function rememberAgyStatus(paneId: string, next: AgyStatus): boolean {
  const pane = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane;
  if (!next.session_id || next.session_id !== pane?.sessionId
    || !/^[1-9]\d{0,19}$/.test(next.revision)
    || (next.state !== null && (!next.generation || !["idle", "working", "waiting", "done", "error"].includes(next.state)))) return false;
  const prev = agyStatuses.get(paneId);
  if (prev?.session_id === next.session_id && BigInt(prev.revision) >= BigInt(next.revision)) return false;
  agyStatuses.set(paneId, { session_id: next.session_id, state: next.state,
    generation: next.generation, revision: next.revision });
  return true;
}

/** 本地显示事件只更新侧栏，不进入协作、菜单应答或任务边沿。 */
export function applyAgyStatus(event: AgyStatus & { tab_id: string }): void {
  if (!rememberAgyStatus(event.tab_id, event)) return;
  const current = agents.get(event.tab_id);
  // OSC 修订只负责显示。退出后的清空帧仍要让在途快照移除该实例。
  if (current && !current.origin && isTerminalOnlyAgent(current.agentId)) notify();
}
// 全局实例序号(2026-09-14 用户定稿:跨 agent 类型混编,kimi-code /
// opencode 不分桶,按出现顺序 1、2、3…;退出不复用,spec §3 防错乱)。
// 2026-11-16:远端已知序号(peer 帧 `instance_number`)直接沿用,不经过
// 这里 —— 接收端不为已知远端序号另取本机号。
let nextInstanceNumber = 0;
// agentId → 最近一次 snapshot 给的 display_name:agent_appeared 事件不带
// display_name,对「退出后重新出现」的 agent 复用 catalog 文案而不是裸 id。
const lastDisplayName = new Map<string, string>();
let nextSeq = 0;
let nextWaitingRevision = 0;
let version = 0; // useSyncExternalStore 快照版本号
const subscribers = new Set<() => void>();
// 只在异步查询期间保留变更集合；完成后不积累 pane 退出墓碑。
const activeSnapshots = new Set<{ sessions: Map<string, string>; touched: Set<string> }>();
let snapshotEpoch = 0;
// 全量快照按发起顺序编号；只有已成功应用的请求才会阻止旧请求。
// 新请求失败/取消不会无谓丢掉旧请求仍能提供的有效事实。
let nextSnapshotRequest = 0;
let latestAppliedSnapshotRequest = 0;

export function subscribeRunningAgents(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

/** React useSyncExternalStore 的 getSnapshot:必须返回稳定值。 */
export function runningAgentsVersion(): number {
  return version;
}

function touchPane(paneId: string): void {
  for (const snapshot of activeSnapshots) {
    if (snapshot.sessions.has(paneId)) snapshot.touched.add(paneId);
  }
}

function notify(paneId?: string): void {
  if (paneId !== undefined) touchPane(paneId);
  version++;
  for (const fn of Array.from(subscribers)) fn();
}

/** 已有条目的实例 ID:事件先行(agent_appeared 早于任何 snapshot)时
 *  用裸 id 兜底(`kimi-code #1`),首个带正式 display_name 的 snapshot
 *  到达后纠正前缀(序号不动);此前已写出的绑定 label 可能短暂是旧
 *  前缀,属可接受的美容窗口。 */
function upgradedInstanceId(prev: RunningAgentInfo, e: AgentStatusEntry): string {
  const barePrefix = `${e.agent_id} #`;
  if (e.display_name !== e.agent_id && prev.instanceId.startsWith(barePrefix)) {
    return `${e.display_name} #${prev.instanceId.slice(barePrefix.length)}`;
  }
  return prev.instanceId;
}

function upsertFromEntry(
  e: AgentStatusEntry,
  origin?: RemoteAgentOrigin,
  meta?: RemoteAgentMeta,
): void {
  const prev = agents.get(e.tab_id);
  if (!origin && isTerminalOnlyAgent(e.agent_id) && e.agy_status) rememberAgyStatus(e.tab_id, e.agy_status);
  // 裸 id 兜底值(agent_appeared 且缓存未命中)不进缓存,避免污染
  // 「agentId → catalog 文案」映射;真实 display_name 与 id 必然不同。
  if (e.display_name !== e.agent_id) lastDisplayName.set(e.agent_id, e.display_name);
  // 实例身份(2026-11-16):已有条目沿用原序号(裸 id → 正式显示名升级时
  // 序号不动);发送端已知序号(与现值不同)优先,且不占用本机号段;
  // 旧端 / 尚未同步时才回退本机分配。权威序号迟到时同一条目原地纠正。
  const knownNumber = narrowInstanceNumber(meta?.instanceNumber);
  let instanceNumber: number;
  if (knownNumber !== undefined && knownNumber !== prev?.instanceNumber) {
    instanceNumber = knownNumber;
  } else if (prev) {
    instanceNumber = prev.instanceNumber;
  } else {
    instanceNumber = ++nextInstanceNumber;
  }
  const instanceId =
    prev && instanceNumber === prev.instanceNumber
      ? upgradedInstanceId(prev, e)
      : `${e.display_name} #${instanceNumber}`;
  // v2.3.3 review R1:空摘要保留旧值 + sticky 标记 —— 与 busy/resolved
  // 分支同口径。旧实现直接覆写:snapshot  reconcile 时该轮画面为空
  // (running 条目无 busy 摘要)会把此前保留的「最近」摘要抹掉,卡片
  // 留白。
  const keepPrevExcerpt = e.excerpt === "" && prev !== undefined && prev.excerpt !== "";
  const effectiveState: RunningAgentInfo["state"] =
    !origin && isTerminalOnlyAgent(e.agent_id) ? "running" : e.state;
  agents.set(e.tab_id, {
    paneId: e.tab_id,
    agentId: e.agent_id,
    displayName: e.display_name,
    instanceId,
    instanceNumber,
    state: effectiveState,
    excerpt: keepPrevExcerpt ? prev!.excerpt : e.excerpt,
    excerptSticky: keepPrevExcerpt, // 保留的「最近」摘要 = 陈旧标记
    options: e.options,
    waitingRevision: effectiveState === "waiting"
      ? (prev?.state === "waiting" && prev.agentId === e.agent_id && prev.excerpt === e.excerpt
        && prev.options.length === e.options.length
        && prev.options.every((option, index) => option.key === e.options[index].key
          && option.label === e.options[index].label)
        ? prev.waitingRevision : ++nextWaitingRevision)
      : undefined,
    // 状态行(2026-09-20):snapshot 缺该字段(画面解析不到)时保留旧值,
    // 与 Rust watcher 的 Some→None 保留口径一致;agent 身份已变(snapshot
    // 间窗内切换)则旧 agent 的状态不继承。
    status: e.status ?? (prev && prev.agentId === e.agent_id ? prev.status : undefined),
    // cwd / 项目标签(2026-10-17):同 status 口径 —— 帧里缺省时保留旧值;
    // agent 身份已变则旧目录 / 标签也不继承(2026-10-17 review 对称性)。
    cwd: meta?.cwd ?? (prev && prev.agentId === e.agent_id ? prev.cwd : undefined),
    project:
      meta?.project ?? (prev && prev.agentId === e.agent_id ? prev.project : undefined),
    repoKey:
      meta?.repoKey ?? (prev && prev.agentId === e.agent_id ? prev.repoKey : undefined),
    gitBranch:
      meta?.gitBranch ?? (prev && prev.agentId === e.agent_id ? prev.gitBranch : undefined),
    seq: prev?.seq ?? nextSeq++,
    // 远程实例来源(跨机协同 Task 7):显式传入优先;同 paneId 的既有
    // origin 在事件增量更新(无 origin 参)时保留,不被抹掉。
    origin: origin ?? prev?.origin,
    ...metaPatch(meta),
  });
  if (origin === undefined && prev?.agentId !== e.agent_id) {
    const state = useStore.getState();
    if (findPaneById(state.terminal.tabs, e.tab_id)) {
      state.setPaneLastAgentId(e.tab_id, e.agent_id);
    }
  }
}

/** 首屏/重开全量 reconcile:snapshot 里没有的条目视为已退出。
 *  远程实例(origin 非空)不受本地 snapshot reconcile 影响 —— 本地
 *  watcher 快照永远不含对端设备条目,其生死由 peerSync 的 hello/bye
 *  帧负责摘除(2026-10-15,Task 7)。 */
export function applyAgentStatusSnapshot(entries: AgentStatusEntry[]): void {
  reconcileAgentStatusSnapshot(entries);
}

function reconcileAgentStatusSnapshot(
  entries: AgentStatusEntry[],
  accepts?: (paneId: string) => boolean,
): void {
  // 复审 round-3 对称性:network/IPC 窗口内前端已关 pane、Rust 还没来得及
  // 拆会话时,snapshot 可能仍报告该 pane —— 与 upsertPresence 同款
  // findPaneById 守卫过滤,不当窗内幽灵复活。
  const tabs = useStore.getState().terminal.tabs;
  const live = entries.filter((e) => findPaneById(tabs, e.tab_id) && (!accepts || accepts(e.tab_id)));
  const seen = new Set(live.map((e) => e.tab_id));
  for (const id of Array.from(agents.keys())) {
    if (!seen.has(id) && !agents.get(id)?.origin && (!accepts || accepts(id))) agents.delete(id);
  }
  for (const e of live) upsertFromEntry(e);
  notify();
}

/** 在发起异步查询前取票：期间的实时事实、退出与 PTY 换代优先于旧快照。
 *  apply 后的 accepts 可供同一同步回填段过滤 waiting/idle；调用方最后 cancel。
 *  活动变更集合在 apply/cancel 时即释放，不建立永久退出墓碑。 */
export function beginAgentStatusSnapshot(): {
  apply(entries: AgentStatusEntry[]): boolean;
  accepts(paneId: string): boolean;
  cancel(): void;
} {
  const tabs = useStore.getState().terminal.tabs;
  const hostedPending = new Set<string>();
  const snapshot = {
    sessions: new Map(tabs.flatMap((tab) =>
      Object.values(tab.panes).map((pane) => {
        const sid = pane.sessionId ?? "";
        if (sid === "" && isSurvivingHostedPane(pane.id)) {
          hostedPending.add(pane.id);
        }
        return [pane.id, sid] as const;
      }))),
    touched: new Set<string>(),
  };
  const epoch = snapshotEpoch;
  const request = ++nextSnapshotRequest;
  let applied = false;
  let canceled = false;
  activeSnapshots.add(snapshot);
  const accepts = (paneId: string): boolean => {
    const prevSid = snapshot.sessions.get(paneId);
    const curPane = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane;
    const curSid = curPane ? (curPane.sessionId ?? "") : undefined;
    return (
      !canceled && epoch === snapshotEpoch && request >= latestAppliedSnapshotRequest &&
      prevSid !== undefined &&
      !snapshot.touched.has(paneId) &&
      curSid !== undefined &&
      (curSid === prevSid ||
        (prevSid === "" && hostedPending.has(paneId) && isHostedSession(curSid)))
    );
  };
  return {
    accepts,
    apply(entries) {
      if (applied || canceled || epoch !== snapshotEpoch) return false;
      applied = true;
      if (request < latestAppliedSnapshotRequest) {
        activeSnapshots.delete(snapshot);
        return false;
      }
      try {
        reconcileAgentStatusSnapshot(entries, accepts);
        latestAppliedSnapshotRequest = request;
        return true;
      } finally {
        activeSnapshots.delete(snapshot);
      }
    },
    cancel() {
      canceled = true;
      activeSnapshots.delete(snapshot);
    },
  };
}

/** tui:interaction 事件增量(与 codingMode 记 agentActivity 同一分发点)。
 *  `origin`(2026-10-15,跨机协同 Task 7):远程实例入口(peerSync 合成
 *  peer agent_event 帧后调用)—— 远程 pane 不在本地 terminal tabs 里,
 *  upsertPresence 的 findPaneById 守卫对 origin 事件跳过。
 *  `meta`(2026-10-17,跨机卡片字段对齐):peer 帧附带的 cwd / project,
 *  与 payload 分开传(TuiInteractionPayload 是 Rust watcher wire 镜像,
 *  不扩键);本地事件不传,不动本机卡片的 store 数据源。 */
export function applyInteractionEvent(
  evt: TuiInteractionPayload,
  origin?: RemoteAgentOrigin,
  meta?: RemoteAgentMeta,
): void {
  let cur = agents.get(evt.tab_id);
  // AGY 的普通上线/退出没有 PTY 代号。只把它当作取快照的信号，
  // 迟到的旧消息不能在重连的同一 pane 上建卡或删除新实例。
  if (isTerminalOnlyAgent(evt.agent_id)) {
    if (!origin && (evt.kind === "agent_appeared" || evt.kind === "agent_exited")) {
      refreshRunningAgentStatuses({ includeEmpty: true });
    }
    return;
  }
  // 身份切换会先作废旧条目;提前保留有效来源,远程增量才不会再生本机事实。
  const effectiveOrigin = origin ?? cur?.origin;
  // 2026-09-14 复审 round-2 Important-1:A→B 切换(quit kimi 立刻起
  // claude,落在 watcher 的 FG_EXIT_DEBOUNCE 窗口内)只发 Exited(A)
  // 不补 Appeared(B);Exited 删掉条目后,B 的 waiting/idle/busy 若被
  // 「无条目即丢」挡下,侧栏就永久丢 B 直到下一次全量 snapshot。同理,
  // 条目还在但 agent 身份已变(事件乱序/快照间窗)时旧条目作废重建。
  // 所以:身份不一致先作废旧条目;状态事件对未注册 pane 且带 agent_id
  // 一律按「在跑证据」upsert(裸 id 前缀由 upgradedInstanceId 在首个
  // snapshot 到达后纠正)。resolved 除外 —— tab-gone 时 watcher 会发
  // resolved 翻通知卡终态,对它 upsert 会把刚被 closePane 摘掉的条目
  // 复活成幽灵卡片(复审 round-2 Important-2 的镜像陷阱)。
  //
  // 远程弱证据例外(2026-10-17 review):status_update / resolved 不携带
  // 新会话的开工证据(resolved 只把通知卡翻回 running),旧身份的迟到帧
  // 不得走「作废旧条目」把刚重建的新 agent 卡片删掉 —— 直接忽略,等新
  // agent 自己的事件刷新。空 agent_id 的 status_update 无法核对身份,
  // 同样忽略;resolved 的 agent_id 在 watcher 里本就可能是空串,只拦
  // 「非空且身份不符」。
  const foreignWeakEvidence =
    cur &&
    origin &&
    ((evt.kind === "status_update" && !evt.agent_id) ||
      ((evt.kind === "status_update" || evt.kind === "resolved") &&
        evt.agent_id &&
        cur.agentId !== evt.agent_id));
  if (foreignWeakEvidence) {
    return;
  }
  if (
    cur &&
    evt.agent_id &&
    cur.agentId !== evt.agent_id &&
    evt.kind !== "agent_exited"
  ) {
    agents.delete(evt.tab_id);
    touchPane(evt.tab_id);
    cur = undefined;
  }
  /** appeared/状态事件共用的在跑证据 upsert:appeared 不带 display_name,
   *  优先复用最近 snapshot 记住的 catalog 文案,从未见过回退裸 id。 */
  const upsertPresence = (
    state: RunningAgentInfo["state"],
    excerpt: string,
    options: { key: string; label: string }[],
    status?: AgentUiStatus,
  ) => {
    if (!evt.agent_id) return;
    // 复审 round-2 N1:pane 已关闭(事件在 watcher 发出与 JS 投递之间
    // 目标 pane 被 removeRunningAgent 摘掉)时不重建 —— 否则迟到事件把
    // 刚关闭的 pane 复活成幽灵卡片。store.ts 不回 import 本模块,无环。
    // 远程实例(origin 非空)跳过该守卫:对端 pane 不存在于本地 tabs。
    if (!effectiveOrigin && !findPaneById(useStore.getState().terminal.tabs, evt.tab_id)) return;
    upsertFromEntry(
      {
        tab_id: evt.tab_id,
        agent_id: evt.agent_id,
        display_name: lastDisplayName.get(evt.agent_id) ?? evt.agent_id,
        state,
        excerpt,
        options,
        status,
      },
      effectiveOrigin,
      meta,
    );
    notify(evt.tab_id);
  };
  // 2026-10-17(跨机卡片字段对齐):peer 帧附带的 cwd / project ——
  // 所有增量分支统一合并,undefined 段不覆盖已有值(见 metaPatch)。
  // 2026-11-16:同一通道携带发送端展示序号,已有条目经 mergeRemoteMeta
  // 合并 —— 序号被纠正时同步重写 instanceId(任一后续帧都能纠正)。
  const patch = metaPatch(meta);
  switch (evt.kind) {
    case "agent_appeared":
      if (!cur) upsertPresence("running", "", []);
      else if (
        Object.keys(patch).some((key) => cur![key as keyof RunningAgentInfo] !== patch[key as keyof RemoteAgentMeta]) ||
        (origin && (origin.deviceId !== cur.origin?.deviceId || origin.deviceName !== cur.origin?.deviceName))
      ) {
        agents.set(evt.tab_id, mergeRemoteMeta(cur, patch, origin));
        notify(evt.tab_id);
      }
      break;
    case "agent_exited":
      // 只摘身份匹配的条目:Exited(A) 到达时条目已是 B(切换乱序)
      // 不该误删 B。tab-gone 也使用精确身份:若对端漏收 Appeared(B),
      // 旧 A 卡片会保留到设备重连/快照对账;不能用无身份退出误删新实例。
      if (!cur || !evt.agent_id || cur.agentId === evt.agent_id) {
        // 首次快照尚未建卡时也记录退出，防止在途旧快照重新建卡。
        if (agents.delete(evt.tab_id)) notify(evt.tab_id);
        else touchPane(evt.tab_id);
      }
      break;
    case "waiting":
    case "idle":
      if (cur) {
        // 不可变更新(同 interactionNotices 范式):下游 React.memo /
        // useMemo 按引用缓存条目,就地赋值会让订阅方渲染陈旧值。
        agents.set(evt.tab_id, {
          ...mergeRemoteMeta(cur, patch, origin),
          state: evt.kind,
          excerpt: evt.excerpt,
          excerptSticky: false,
          options: evt.options ?? [],
          waitingRevision: evt.kind === "waiting" ? ++nextWaitingRevision : undefined,
        });
        notify(evt.tab_id);
      } else {
        upsertPresence(evt.kind, evt.excerpt, evt.options ?? []);
      }
      break;
    case "busy":
      if (cur) {
        // 2026-09-17:Busy 事件携带开工摘要(watcher activity_excerpt);
        // 空摘要(旧版 Rust / 空画面)保留最近一条并标 sticky,卡片不
        // 留白、UI 加「最近」标记不把陈旧内容当成此刻在做的事。
        agents.set(evt.tab_id, {
          ...mergeRemoteMeta(cur, patch, origin),
          state: "running",
          excerpt: evt.excerpt || cur.excerpt,
          excerptSticky: !evt.excerpt && cur.excerpt !== "",
          options: [],
        });
        notify(evt.tab_id);
      } else {
        upsertPresence("running", evt.excerpt, []);
      }
      break;
    case "resolved":
      if (cur) {
        agents.set(evt.tab_id, {
          ...mergeRemoteMeta(cur, patch, origin),
          state: "running",
          excerpt: evt.excerpt || cur.excerpt,
          excerptSticky: !evt.excerpt && cur.excerpt !== "",
          options: [],
        });
        notify(evt.tab_id);
      } else {
        // 首次快照前菜单可能已解除且没有 Busy 配对,旧 waiting 同样失权。
        touchPane(evt.tab_id);
      }
      break;
    case "status_update": {
      // 状态栏解析变化(2026-09-20):只更新 status 段,不动 state/excerpt
      // —— 它与 waiting/idle/busy 正交(状态行在各态都在屏上)。
      // 2026-10-17:peer 的 status_update 也可能是 cwd / project 变更
      // 补推,同一分支合并这两个字段;三字段全部无变化时不 notify ——
      // 跨机补推是幂等的,重复帧不得驱动订阅方再跑一轮标签同步,
      // 否则两端会形成「收到补推 → 重发同步 → 再补推」的 1s 回环。
      if (cur) {
        // 防御(2026-09-20 review R1):Rust 契约保证 status_update 必带
        // status,但 shim / 契约漂移时不该把卡片已有状态抹掉。
        const next = {
          ...mergeRemoteMeta(cur, patch, origin),
          status: evt.status ?? cur.status,
        };
        if (
          sameStatus(next.status, cur.status) &&
          next.cwd === cur.cwd &&
          next.project === cur.project &&
          next.repoKey === cur.repoKey &&
          next.gitBranch === cur.gitBranch &&
          next.generation === cur.generation &&
          next.waitingToken === cur.waitingToken &&
          next.accessMode === cur.accessMode &&
          next.origin?.deviceName === cur.origin?.deviceName &&
          // 序号纠正(2026-11-16)同样是有效变化,不能被幂等帧吞掉。
          next.instanceNumber === cur.instanceNumber &&
          next.instanceId === cur.instanceId
        ) {
          break;
        }
        agents.set(evt.tab_id, next);
        notify(evt.tab_id);
      } else if (evt.status && !origin) {
        // 本地未注册 pane 的在跑证据 upsert(与 waiting/idle/busy 同口径)。
        // 远程帧例外(2026-10-17 review 阻塞 1):peer 的 status_update 与
        // agent_exited 可能乱序到达,退出后迟到的补推不得把卡片复活成
        // 幽灵条目 —— 远程 status_update 只更新已存在卡片,永不建卡。
        // (cwd / project 单独出现本就不算在跑证据。)
        upsertPresence("running", "", [], evt.status);
      }
      break;
    }
  }
}

/** 设备改名时同步刷新该设备全部远程运行中条目的 origin.deviceName。 */
export function updateRemoteOriginDeviceName(deviceId: string, deviceName: string): void {
  let changed = false;
  for (const [paneId, info] of agents.entries()) {
    if (info.origin?.deviceId === deviceId && info.origin.deviceName !== deviceName) {
      agents.set(paneId, {
        ...info,
        origin: { deviceId, deviceName },
      });
      changed = true;
    }
  }
  if (changed) notify();
}

/** pane 关闭清理(terminalTabs 的 dropPaneAgentMirrors 调用):watcher
 *  对 tab-gone 刻意不发 agent_exited(绑定残留由前端清理路径负责),
 *  运行中条目同走该路径摘除,防幽灵卡片残留到下一次 snapshot reconcile。 */
export function removeRunningAgent(paneId: string): void {
  agyStatuses.delete(paneId);
  if (agents.delete(paneId)) notify(paneId);
  else touchPane(paneId);
}

/** 模型库变更(bind / unbind / upsert / delete)后重拉状态快照(2026-09-20
 *  review R1;2026-09-24 发版评审 I-1 修订):claude-code 卡片的模型段只能
 *  来自模型库绑定兜底(opencode 屏幕可解析出模型,仅在解析落空时同样受益),
 *  而 watcher 的去重比较的是兜底前的画面解析值 —— 重新绑定后画面不变就
 *  不会再发 status_update。真正的自愈在 Rust 侧:v2.4.0 起快照纯读注册表,
 *  watcher 主循环对模型库 mtime 做哨兵,变化时清 fallback 去重表并对
 *  「模型段来自兜底」的条目重新 finalize 重发 status_update(见
 *  src-tauri/src/interaction_watch_tauri.rs 的
 *  heal_fallback_statuses_on_library_change),桌面快照 / 侧栏 /
 *  agent_state / 远程全链路随之刷新。这里重拉只是触发后顺带对齐到最新
 *  注册表值(哨兵 2s tick 内落定),不再承担修复职责。fire-and-forget:
 *  失败静默(事件增量与下次侧栏展开会自愈);无运行中条目时零成本跳过。 */
let scheduledRefreshEpoch: number | null = null;

export function refreshRunningAgentStatuses(options?: { includeEmpty: boolean }): void {
  if (!options?.includeEmpty && agents.size === 0) return;
  const snapshot = beginAgentStatusSnapshot();
  void agentStatusSnapshot()
    .then((entries) => {
      if (Array.isArray(entries)) snapshot.apply(entries);
    })
    .catch(() => {})
    .finally(() => snapshot.cancel());
}

/** 合并同一微任务批次内的托管 PTY 热接回状态同步，避免多分屏恢复时重复发起快照 IPC。 */
export function scheduleRunningAgentStatusRefresh(): void {
  if (scheduledRefreshEpoch === snapshotEpoch) return;
  const targetEpoch = snapshotEpoch;
  scheduledRefreshEpoch = targetEpoch;
  queueMicrotask(() => {
    if (scheduledRefreshEpoch !== targetEpoch) return;
    scheduledRefreshEpoch = null;
    if (targetEpoch !== snapshotEpoch) return;
    refreshRunningAgentStatuses({ includeEmpty: true });
  });
}

function currentAgyState(a: RunningAgentInfo): RunningAgentInfo["agyState"] {
  const agy = !a.origin && isTerminalOnlyAgent(a.agentId) ? agyStatuses.get(a.paneId) : undefined;
  return agy?.state && agy.session_id === findPaneById(useStore.getState().terminal.tabs, a.paneId)?.pane.sessionId
    ? agy.state : undefined;
}

/** 出口一律浅拷贝；本机 OSC 状态单独展示，不能用作协作状态。 */
function copyOf(a: RunningAgentInfo): RunningAgentInfo {
  const agyState = currentAgyState(a);
  return {
    ...a,
    ...(agyState ? { agyState } : {}),
    options: [...a.options],
    status: a.status ? { ...a.status } : undefined,
    origin: a.origin ? { ...a.origin } : undefined,
  };
}

/** waiting 优先,其余按出现顺序。 */
export function listRunningAgents(): RunningAgentInfo[] {
  return Array.from(agents.values())
    .map(copyOf)
    .sort((a, b) => {
      const aw = a.state === "waiting" || a.agyState === "waiting" ? 0 : 1;
      const bw = b.state === "waiting" || b.agyState === "waiting" ? 0 : 1;
      return aw - bw || a.seq - b.seq;
    });
}

export function getRunningAgent(paneId: string): RunningAgentInfo | undefined {
  const cur = agents.get(paneId);
  return cur ? copyOf(cur) : undefined;
}

/** rail badge:收起态也要「有没有人在等我」一眼可见。 */
export function runningAgentsSummary(list = listRunningAgents()): { count: number; anyWaiting: boolean } {
  return { count: list.length, anyWaiting: list.some(a => a.state === "waiting" || a.agyState === "waiting") };
}

export function __resetRunningAgentsForTests(): void {
  snapshotEpoch++;
  scheduledRefreshEpoch = null;
  activeSnapshots.clear();
  agents.clear();
  agyStatuses.clear();
  nextInstanceNumber = 0;
  lastDisplayName.clear();
  subscribers.clear();
  nextSeq = 0;
  nextSnapshotRequest = 0;
  latestAppliedSnapshotRequest = 0;
}
