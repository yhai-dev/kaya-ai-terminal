// 2026-09-19(任务队列):派发引擎的纯函数核 —— 选择 / 门禁 / prompt
// 构造,全部无副作用可单测。引擎本体在 handoffDispatch.ts。
// 2026-09-21 跨 Agent ToDoList 重设计(spec:docs/superpowers/specs/
// 2026-09-20-unified-todo-design.md 后继):条目类型收敛为 AgentTodo,
// 状态从 queued/dispatching/dispatched/verifying/ready/
// waiting_precondition 收敛为 pending/running/failed 三态 —— in_flight
// 判定看 state==="running";非 pending 条目不可派发(not_pending)。
// 2026-10-10(感知底座 spec §3/§4):verify/observe 合并为 perceive;
// done 成为第四态(completed 落 done 留痕,不再 pass 即删)。

// 2026-10-06(本地化 Phase F1):四个 prompt 构造器从硬编码 zh 迁 i18n
// (chat:queue.*)—— intl 构建下 host 回合 prompt 不再把模型回复拖向中文。
// zh catalog 文案与迁移前硬编码逐字节一致(单测/e2e 按原文断言,有
// 字节级对比验证),en 为忠实翻译,工具名 / verdict 值域 / task_queue
// JSON 参数形状在英文文本中原样保留。
import i18n from "i18next";
import { isTerminalOnlyAgent } from "./antigravity";
import type { AgentTodo } from "./store";
import type { RunningAgentInfo } from "./runningAgents";
import type { ActivityLedgerEntry } from "./activityLedger";

export const DISPATCH_COOLDOWN_MS = 10_000;   // 对齐 fireStatusReport
export const MAX_ATTEMPTS = 3;
export const DISPATCH_SETTLE_TIMEOUT_MS = 5 * 60_000;
export const DISPATCHED_RECONCILE_MS = 2 * 60_000;
export const VERIFY_SETTLE_DELAY_MS = 5_000;

// 2026-10-10(感知底座 spec §3.2/§4):verify/observe 合并为 perceive。
// 旧的验收次数硬上限废止 —— 感知不收敛(uncertain)不再计数到失败,
// 由 SENSING_STUCK_MAX / SENSING_STUCK_WINDOW_MS 收敛为 sensing_failed。
export const SENSING_STUCK_MAX = 5;
export const SENSING_STUCK_WINDOW_MS = 30 * 60_000;
/** 环境阻断(无 key / 无付费 / auth 未落定)连续无法感知超 30min →
 *  failed(env_blocked)(内存计时,重启清零;spec §3.3)。 */
export const ENV_BLOCKED_WINDOW_MS = 30 * 60_000;
export const PERCEIVE_MIN_INTERVAL_MS = 30_000; // 观察防抖(原 OBSERVE_*)
export const PERCEIVE_SETTLE_TIMEOUT_MS = 5 * 60_000;

/** 汇报回合(2026-10-10,spec §6):自报落屏等待上限(busy→idle 或 30s)。 */
export const REPORT_SELF_REPORT_TIMEOUT_MS = 30_000;

/** 断线对账 query 应答等待上限(2026-10-16,跨机协同 Task 9):超时保持
 *  link down 等下一轮(hello 到达再对账);测试经 reconcileDeviceTodos 的
 *  opts.timeoutMs 注入 + 假时钟驱动,不写绝对墙钟断言。 */
export const PEER_QUERY_TIMEOUT_MS = 10_000;

/** 列表分隔符按当前 locale(2026-10-10 round 4 review M-3):zh 顿号 /
 *  en 逗号空格。i18next.language 是唯一真源(channelClient 同款先例)。 */
function listSeparator(): string {
  return i18n.language?.startsWith("zh") ? "、" : ", ";
}

/** 汇报回合 prompt:各 pane 的任务清单 + git 摘要(已 scrub)注入,LLM
 *  经 terminal_read 自助读屏合成「各仓库进展报告」发 Chat。 */
export function buildReportPrompt(
  sections: { paneId: string; label: string; titles: string[]; repoDigest: string | null }[],
): string {
  const lines = [i18n.t("chat:queue.reportPrompt")];
  // git 摘要是仓库可控文本(2026-10-11 发版 review):防注入纪律行必须
  // 先于不可信数据注入(声明在前、数据在后,防「忽略上文」式伪造指令)。
  if (sections.some((s) => s.repoDigest)) {
    lines.push(i18n.t("chat:queue.gitUntrustedWarning"));
  }
  for (const s of sections) {
    lines.push(i18n.t("chat:queue.reportPaneHeader", {
      paneId: s.paneId, label: s.label, titles: s.titles.join(listSeparator()),
    }));
    if (s.repoDigest) lines.push(s.repoDigest);
  }
  lines.push(i18n.t("chat:queue.reportInstr"));
  return lines.join("\n");
}

export function hasInFlight(todoList: AgentTodo[], paneId: string): boolean {
  return todoList.some(
    (t) => t.state === "running" && t.target.paneId === paneId,
  );
}

export type DispatchBlockReason =
  | "in_flight" | "cooldown" | "no_grant" | "coding_off" | "max_attempts"
  | "not_pending"
  // 2026-10-15(跨机协同 Task 8):远程目标(deviceId)专属闸因,由
  // handoffDispatch.resolveDispatchGate 的远程分支产出 —— 纯函数核保持
  // 目标无关,本函数不查设备表;消费点(toast key queue.blocked.*)共用。
  | "device_offline" | "device_no_agent"
  // 2026-10-16(Task 9 fix round 1,Major 2):对账在途(link down 起
  // ≤ PEER_QUERY_TIMEOUT_MS 窗口内,或 query 在飞)—— 防对账窗口内
  // 手动重派双执行;窗口有界,超时自动解除。
  | "reconciling";

/** 对账闸的窗口判定(Task 9 fix round 1):link down 且距标记
 *  ≤ PEER_QUERY_TIMEOUT_MS 视为「对账中」。超时后闸自动解除 —— 状态标记
 *  仍保持 down 等下一轮 hello 对账(Task 9 语义不变),但不再阻挡用户
 *  显式重派。downSince 缺省(理论不可达,标记点恒写)按窗口内处理
 *  (fail-closed)。 */
export function isReconcileWindowOpen(item: AgentTodo, now: number): boolean {
  const link = item.remoteLink;
  if (link?.linkState !== "down") return false;
  return link.downSince === undefined || now - link.downSince < PEER_QUERY_TIMEOUT_MS;
}

/** 本机待办未钉窗格时，派发与 UI 共用同一候选规则。 */
export function findLocalDispatchAgent(
  agentId: string,
  agents: readonly RunningAgentInfo[],
): RunningAgentInfo | undefined {
  return agents.find((agent) => !agent.origin && agent.agentId === agentId && agent.state !== "running");
}

/** 「立即派发」的 UI 前置判定(2026-09-21 全局 Todo final review fix,
 *  Finding 2):与引擎的回退解析同口径 —— 有 paneId(实例指针由引擎
 *  在退出/关 pane/重启时清掉,见 handoffDispatch 的 unpin 不变量,钉着
 *  即「本 session 内未见退出」),或存在同 agentId 的非 running 本机实例
 *  (running 正在干活,不是派发窗口)。
 *  TaskPanel 与 TodoDock 的派发入口共用;禁用只是
 *  UI 前置信号(配 dispatchNowNoPane tooltip),状态迁移路径不变 ——
 *  通过判定后被引擎闸吞仍 toast 原因。
 *  远程条目(2026-10-16,Task 9 review minor④):查设备清单 —— origin
 *  设备 online ∧ 目标 agent 在该设备 hello 清单内(与引擎
 *  resolveDispatchGate 远程分支同口径;hello 清单兜底形态无 remote:
 *  实例可钉,清单即放行依据)。peerDevices 缺省 = 空清单(远程条目
 *  恒不可派发,fail-closed)。 */
export interface PeerDevicePresence {
  device_id: string;
  online: boolean;
  incompatible_version?: boolean;
  agents?: { agent_id: string }[];
}

function isRunningAgentArray(
  arr: RunningAgentInfo[] | PeerDevicePresence[],
): arr is RunningAgentInfo[] {
  return arr.length > 0 && "paneId" in arr[0]!;
}

export function dispatchableNow(
  item: AgentTodo,
  agents: RunningAgentInfo[],
  peerDevices: PeerDevicePresence[] = [],
): boolean {
  if (isTerminalOnlyAgent(item.target.agentId)) return false;
  const deviceId = item.target.deviceId;
  if (deviceId) {
    // 远程分支与 remoteDispatchBlockReason 单一实现(防两侧闸口径漂移):
    // 无闸因 = 可派发。
    return remoteDispatchBlockReason(item, agents, peerDevices) === null;
  }
  return (
    !!item.target.paneId ||
    findLocalDispatchAgent(item.target.agentId, agents) !== undefined
  );
}

/** 远程条目「不可派发」的真实闸因(v2 节点协议):
 *  in_flight(远程尝试发送/待授权)、reconciling(对账中)、
 *  device_offline(设备离线/版本不兼容/清单未知)、device_no_agent(无匹配
 *  远程运行实例)、no_grant(目标设备仅开放只读 observe 权限)。 */
export function remoteDispatchBlockReason(
  item: AgentTodo,
  agentsOrPeers: RunningAgentInfo[] | PeerDevicePresence[] = [],
  maybePeerDevices?: PeerDevicePresence[],
): "in_flight" | "reconciling" | "device_offline" | "device_no_agent" | "no_grant" | null {
  const deviceId = item.target.deviceId;
  if (!deviceId) return null;
  if (item.remoteAttempt) return "in_flight";
  if (isReconcileWindowOpen(item, Date.now())) return "reconciling";
  const agents =
    maybePeerDevices !== undefined
      ? (agentsOrPeers as RunningAgentInfo[])
      : isRunningAgentArray(agentsOrPeers)
        ? agentsOrPeers
        : [];
  const peerDevices =
    maybePeerDevices !== undefined
      ? maybePeerDevices
      : isRunningAgentArray(agentsOrPeers)
        ? []
        : (agentsOrPeers as PeerDevicePresence[]);
  const device = peerDevices.find((d) => d.device_id === deviceId);
  if (!device?.online || device.incompatible_version) return "device_offline";
  const matching = agents.filter(
    (a) =>
      a.origin?.deviceId === deviceId &&
      a.agentId === item.target.agentId &&
      (!item.target.paneId || a.paneId === item.target.paneId),
  );
  if (matching.length === 0) {
    // 兼容未传 agents 的旧测试调用:若设备清单仍含 agents 声明则回退判断
    if (
      maybePeerDevices === undefined &&
      !isRunningAgentArray(agentsOrPeers) &&
      device.agents?.some((a) => a.agent_id === item.target.agentId)
    ) {
      return null;
    }
    return "device_no_agent";
  }
  if (!matching.some((a) => a.accessMode === "control" && Boolean(a.generation))) {
    return "no_grant";
  }
  return null;
}

export interface DispatchContext {
  codingMode: boolean;
  granted: boolean;
  inFlight: boolean;
  cooldownUntil: number;
  now: number;
}

/** 派发门禁:not_pending 最优先(条目非 pending 不可派发,2026-09-21
 *  三态收敛),其余各闸沿用原判定顺序。 */
export function dispatchBlockReason(
  item: AgentTodo, ctx: DispatchContext,
): DispatchBlockReason | null {
  if (item.state !== "pending") return "not_pending";
  if (ctx.inFlight) return "in_flight";
  if (ctx.now < ctx.cooldownUntil) return "cooldown";
  if (!ctx.codingMode) return "coding_off";
  if (!ctx.granted) return "no_grant";
  if (item.attempts >= MAX_ATTEMPTS) return "max_attempts";
  return null;
}

export function buildDispatchPrompt(item: AgentTodo, targetLabel: string): string {
  const pane = item.target.paneId ?? i18n.t("chat:queue.paneUnspecified");
  const lines = [
    i18n.t("chat:queue.dispatchPrompt", { title: item.title }),
    i18n.t("chat:queue.dispatchContext", { brief: item.brief }),
  ];
  // 2026-09-21 全局 Todo(spec §2.5):创建者写的源上下文摘要连同
  // title+brief 转交。
  if (item.context) lines.push(i18n.t("chat:queue.dispatchSourceContext", { context: item.context }));
  // 执行前置只是元数据(时机判断依据),连同任务一并告知执行 agent。
  if (item.precondition) lines.push(i18n.t("chat:queue.dispatchPrecondition", { precondition: item.precondition }));
  // 2026-09-25(commander spec §6.3):上次失败的归因随重派携带,换打法
  // 不复读同一指令。
  if (item.reflection) {
    lines.push(i18n.t("chat:queue.dispatchReflection", {
      cause: item.reflection.cause,
      suggestion: item.reflection.suggestion,
    }));
  }
  lines.push(
    i18n.t("chat:queue.dispatchWriteInstr", { pane, targetLabel }),
    // 2026-09-21 发版 R2 M1:旧版这里教 LLM 写入后调 task_queue report
    // { phase, ok } —— 该契约已随重设计从 wire 删除(report 只认
    // verdict),照做必然 InvalidArgs,错误文本还会诱导模型补 verdict
    // 重试(未验收先删条目的可达路径)。写入是否成功由引擎监听
    // terminal_write 判定(wroteOk),无需也不要 report。
    i18n.t("chat:queue.dispatchNoReport"),
  );
  return lines.join("\n");
}

/** 感知回合 prompt(2026-10-10,spec §4.2):证据包 = git 摘要(kaya 确定性
 *  预采集,已过 Strict scrub)+ 台账(近 10 条)+ 屏尾(LLM 经
 *  terminal_read 自助)。verdict 五值域写死在指令里(与 Rust task_queue
 *  白名单逐字一致)。 */
export function buildPerceivePrompt(
  items: AgentTodo[],
  paneId: string,
  targetLabel: string,
  ledger: readonly ActivityLedgerEntry[],
  repoDigest: string | null,
): string {
  const lines = [i18n.t("chat:queue.perceivePrompt", { targetLabel })];
  for (const [index, it] of items.entries()) {
    // 原始 ID 只走本回合 queue_item_ids 元数据，避免被正文 PII guard 截断。
    lines.push(i18n.t("chat:queue.perceiveItem", { id: `task_ref_${index + 1}`, state: it.state, title: it.title, brief: it.brief }));
  }
  // git 摘要(kaya 预采集;not_a_repo / unavailable 由调用方归一为 null)
  lines.push(repoDigest
    ? i18n.t("chat:queue.perceiveGitHeader")
    : i18n.t("chat:queue.perceiveGitUnavailable"));
  if (repoDigest) {
    // git 摘要是仓库可控文本(2026-10-11 发版 review):防注入纪律行必须
    // 先于不可信数据注入(声明在前、数据在后)。
    lines.push(i18n.t("chat:queue.gitUntrustedWarning"));
    lines.push(repoDigest);
  }
  const recent = ledger.slice(-10); // 台账近 10 条(spec §4.2-②)
  if (recent.length > 0) {
    lines.push(i18n.t("chat:queue.ledgerHeader"));
    for (const e of recent) lines.push(i18n.t("chat:queue.ledgerLine", { kind: e.kind, excerpt: e.excerpt }));
  }
  lines.push(
    i18n.t("chat:queue.perceiveReadInstr", { paneId }),
    i18n.t("chat:queue.perceiveReportInstr"),
  );
  return lines.join("\n");
}

// 2026-09-22(spec §3/§4):观察落账 —— 「正在做」抑制的 TTL。
export const OBSERVED_DOING_TTL_MS = 10 * 60_000;

// 2026-09-25(commander spec §6.2):反思回合的 settle 超时,与 dispatch/
// perceive 同口径 5 分钟。
export const REFLECT_SETTLE_TIMEOUT_MS = 5 * 60_000;

/** 反思回合 prompt(2026-09-25 commander spec §6.2;2026-10-06 起迁 i18n
 *  chat:queue.reflect*,zh 与原硬编码逐字节一致):验收失败
 *  (failed(agent_failed))后归因,结论经 task_queue reflect 落库。
 *  2026-10-10 起 reflect 触发点只剩 agent_failed 一类 —— sensing_failed
 *  (感知不收敛)与 env_blocked / target_gone 不起 reflect(spec §5 表)。
 *  纪律全在 per-turn prompt,不占 system prompt 字节预算。 */
export function buildReflectPrompt(
  item: AgentTodo,
  displayName: string,
  paneId: string,
  ledger: readonly ActivityLedgerEntry[],
): string {
  const lines = [
    i18n.t("chat:queue.reflectPrompt", { title: item.title, displayName }),
    i18n.t("chat:queue.reflectStandard", { brief: item.brief }),
  ];
  if (item.failReason) lines.push(i18n.t("chat:queue.reflectFailReason", { failReason: item.failReason }));
  if (ledger.length > 0) {
    lines.push(i18n.t("chat:queue.ledgerHeader"));
    for (const e of ledger) lines.push(i18n.t("chat:queue.ledgerLine", { kind: e.kind, excerpt: e.excerpt }));
  }
  lines.push(
    i18n.t("chat:queue.reflectInstr", { paneId, id: "task_ref_1" }),
    i18n.t("chat:queue.reflectCauseLegend"),
    // 2026-09-25(用户拍板「目标明确是硬门槛」):task_unclear 缺的
    // 信息只有用户能给,reflect 后转向用户补全 —— 这是协调者与用户
    // 的确认环节,取代旧版「不要向用户提问」的一刀切(其余 cause
    // 仍不问)。补充信息在对话历史里,用户答复后的正常回合据此
    // create 重建任务(旧 failed 条目留作记录,不硬重试)。
    i18n.t("chat:queue.reflectUnclear"),
  );
  return lines.join("\n");
}
