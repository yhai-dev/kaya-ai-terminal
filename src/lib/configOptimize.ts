// src/lib/configOptimize.ts
//
// 通用 Agent 配置优化(2026-10-21 spec)的前端接线。
//
// 信任根 = 用户点卡片。LLM 永远不直接写配置 —— 它只能:
//   1. 调 `agent_config_analyze`(mode="inspect")读现状(只读);
//   2. 调 `agent_config_analyze`(mode="propose")提交提案(Rust 校验器逐条审核)。
// 前端收到提案事件后出建议卡;用户逐条勾选 → 点「应用所选」→
//   grant(一次性授权,绑定 proposal 哈希 + 勾选子集哈希)
//   → apply(写盘 + 读回校验 + 失败自动回滚)。
//
// 授权是**一次性**的:用后即焚、内存态、重启即清 —— 所以卡片在 rehydrate
// 后 pending 一律翻 expired(见 messagesPersist.ts)。

import i18n from "i18next";
import {
  agentConfigApplyProposal,
  agentConfigOptimizeGrant,
  agentConfigOptimizeRollback,
  type ConfigOptimizeReportWire,
} from "./agents";
import {
  attributeProposalTurn,
  createInlineAttemptId,
  getInlineTurnActivityAt,
} from "./llmEventListener";
import type { ConfigOptimizeItemWire } from "./llmTypes";
import type { ConfigOptimizeItem, ConfigOptimizeProposal, ConfigOptimizeReport } from "./store";
import { useStore } from "./store";
import { toast } from "./toast";

/** proposal_id → 消息 id(卡片定位;授权是 proposal 级的)。 */
const cardByProposal = new Map<string, string>();

/** 一次 inline 尝试的身份(终态通知 / 提案事件按它判等)。 */
interface InlineAttemptRoute {
  attemptId: string;
  conversationId: string;
}

/**
 * inline 尝试的册内记录(2026-10-24)。
 *
 * **按 attemptId 登记**(不是按 agent):迟到的提案可能来自**上一次**
 * 尝试(A 结束后又起了 B)—— 按 agent 登记会把 A 的提案判成「不认识」,
 * 丢掉用户的分析结果,或错挂到 B 的相位上。
 *
 * 记录**终态后不删**:同一次尝试的提案可能在 chat_finished 之后才被
 * 动态分发落定,册内记录是那次尝试「归位设置页 + 推进相位」的凭据。
 */
interface InlineAnalyzeRun {
  attemptId: string;
  agentId: string;
  conversationId: string;
  /** 本次尝试是否已产出过提案(终态钩子据此判 no-op)。 */
  proposed: boolean;
  state: "active" | "finished" | "aborted";
  /** 发起时刻(TTL 兜底用;见 INLINE_RUN_TTL_MS)。 */
  startedAt: number;
}

/** 全部在册尝试(attemptId → run)。 */
const inlineRuns = new Map<string, InlineAnalyzeRun>();
/** 每个 agent 的尝试序列(新 → 旧)。 */
const runIdsByAgent = new Map<string, string[]>();
/** 每个 agent 保留的尝试数上限(内存有界)。 */
const MAX_RUNS_PER_AGENT = 4;

/**
 * inline 尝试的存活上限(15 分钟)+ **活性续期**(2026-10-24 缺陷 3)。
 *
 * TTL 的用途:回合的终态通知若因异常没来(chat_finished 丢失 / 中止
 * 通知漏发),相位会永远停在 analyzing(设置页按钮永久禁用),run 永远
 * active(该 agent 的后续尝试被 busy 闸全拒,只能重启应用)。
 *
 * 但纯墙钟会误杀「仍在跑但偏慢」的分析:一次真实分析(读现状 → 读
 * 官方文档 → 逐条评估 → 提交提案)在慢模型 / 大配置下超过 5 分钟完全
 * 可能 —— 那时 TTL 到期会清相位、解除 busy 闸(用户能再点一次起第二个
 * 回合),而第一个回合随后到达的提案被整条丢弃:分析结果无声消失,
 * 还可能同 agent 出现两个并行 inline 回合。
 *
 * 因此:① 上限提到 15 分钟(覆盖「11 轮工具调用 × 读文档 / 逐条评估」
 * 的合理上界);② 回合仍在吐事件(text_delta / 工具事件)时**续期** ——
 * 真正该回收的只有「回合真的没动静」的死尝试。
 */
export const INLINE_RUN_TTL_MS = 15 * 60 * 1000;

/** 每个 agent 的 TTL 定时器(到期回收陈旧尝试)。 */
const inlineRunTimers = new Map<string, ReturnType<typeof setTimeout>>();

/** 登记一次尝试(新尝试成为该 agent 的「当前尝试」)。 */
function putInlineRun(run: InlineAnalyzeRun): void {
  inlineRuns.set(run.attemptId, run);
  const ids = runIdsByAgent.get(run.agentId) ?? [];
  ids.push(run.attemptId);
  while (ids.length > MAX_RUNS_PER_AGENT) {
    const dropped = ids.shift();
    if (dropped) inlineRuns.delete(dropped);
  }
  runIdsByAgent.set(run.agentId, ids);
}

/** 按 attemptId 找册内尝试。 */
function getRunByAttemptId(attemptId: string): InlineAnalyzeRun | undefined {
  return inlineRuns.get(attemptId);
}

/** 该 agent 最近一次尝试(不一定在途)。 */
function getCurrentRun(agentId: string): InlineAnalyzeRun | undefined {
  const ids = runIdsByAgent.get(agentId);
  const last = ids?.[ids.length - 1];
  return last ? inlineRuns.get(last) : undefined;
}

/** 摘掉一次尝试(回合压根没发出去 / 启动抛异常)。 */
function removeInlineRun(run: InlineAnalyzeRun): void {
  inlineRuns.delete(run.attemptId);
  const ids = runIdsByAgent.get(run.agentId);
  if (!ids) return;
  const idx = ids.indexOf(run.attemptId);
  if (idx >= 0) ids.splice(idx, 1);
  if (ids.length === 0) runIdsByAgent.delete(run.agentId);
}

/** 终态通知(chat_finished / 中止)与册内尝试的匹配:**只按 attemptId**。
 *
 *  attemptId 已足够唯一;conversationId 是「发起时刻的快照」,与回合实际
 *  会话不一致时(分析途中切了会话)若也参与匹配,整条终态通知会被丢掉 ——
 *  相位永远停在 analyzing(按钮永久禁用)、run 永远 active(busy 闸死锁)。
 *  conversationId 只用于「提案归位」,不参与终态匹配。 */
function attemptMatches(
  run: InlineAnalyzeRun,
  route?: InlineAttemptRoute,
): boolean {
  // 无身份信息(旧镜像 / 直调)→ 认。
  if (!route?.attemptId) return true;
  return run.attemptId === route.attemptId;
}

function setInlineRunPhase(
  agentId: string,
  run: InlineAnalyzeRun,
  phase: "analyzing" | "no_suggestions" | "failed",
): void {
  useStore.getState().setConfigOptimizeInline(agentId, {
    phase,
    at: Date.now(),
    attemptId: run.attemptId,
    ...(run.conversationId ? { conversationId: run.conversationId } : {}),
  });
}

/**
 * 清相位(不删条目)。
 *
 * 2026-10-24 review R6:条目里的 `conversationId` 是设置页会话过滤的
 * 依据 —— 条目被整条删掉后过滤条件退化成「不过滤」,跨会话时会显示
 * 上一会话的卡。所以**只清 phase,不净条目**。
 */
function clearInlineRunPhase(agentId: string, run: InlineAnalyzeRun): void {
  const current = useStore.getState().configOptimizeInline[agentId];
  // 旧测试 / 旧调用手工写的相位没有 attemptId,保持原清理语义;生产新
  // 相位必带 id,旧尝试不得清新尝试的相位。
  if (current?.attemptId && current.attemptId !== run.attemptId) return;
  useStore.getState().setConfigOptimizeInline(agentId, {
    phase: null,
    at: Date.now(),
    attemptId: run.attemptId,
    ...(run.conversationId ? { conversationId: run.conversationId } : {}),
  });
}

/** 解除某 agent 的 TTL 定时器(尝试已终结时调用)。 */
function clearInlineRunTimer(agentId: string): void {
  const timer = inlineRunTimers.get(agentId);
  if (timer !== undefined) {
    clearTimeout(timer);
    inlineRunTimers.delete(agentId);
  }
}

/**
 * 一次尝试的「最近一次活跃时刻」:发起时刻与回合事件心跳的较大者。
 *
 * 心跳来自 listener(llmEventListener::inlineTurnActivity)—— 回合还在
 * 吐事件就说明它还活着,TTL 不该回收它(2026-10-24 缺陷 3)。
 */
function lastSeenAt(run: InlineAnalyzeRun): number {
  return Math.max(run.startedAt, getInlineTurnActivityAt(run.attemptId) ?? 0);
}

/** 尝试是否已过 TTL **且**回合毫无动静(终态通知一直没来)。 */
function isStaleInlineRun(run: InlineAnalyzeRun): boolean {
  return Date.now() - lastSeenAt(run) >= INLINE_RUN_TTL_MS;
}

/**
 * 回收陈旧的 inline 尝试(TTL 到期 / 发起时发现上一轮已陈旧)。
 *
 * 解除 busy 闸(run 不再是 active)+ 清相位(按钮恢复可点)+ 一次可见反馈。
 *
 * 反馈文案**不复用**「分析已取消」:用户没取消 —— 是回合长时间没动
 * 静被回收。复用会让用户以为是自己点的(2026-10-24 缺陷 3)。
 */
function expireInlineRun(run: InlineAnalyzeRun): void {
  if (getCurrentRun(run.agentId) !== run) return;
  clearInlineRunTimer(run.agentId);
  if (run.state !== "active") return;
  run.state = "aborted";
  clearInlineRunPhase(run.agentId, run);
  toast.info(i18n.t("chat:configOptimize.analyzeTimedOut"));
}

/**
 * 给册内尝试挂上 TTL 定时器(到点仍未终结 → 回收)。
 *
 * 到点先看**活性**:回合仍在吐事件 → 续期(重排下一次),不回收 ——
 * 「仍在跑但偏慢」的分析不会被墙钟误杀(2026-10-24 缺陷 3)。
 *
 * 续期时的延迟按**剩余 TTL** 算(`TTL - 距上次活跃的时长`),而不是又排
 * 一个完整 TTL:后者会让「最后一次活跃」到「真正回收」之间多出近一倍
 * 的 TTL(静默上限实际可达近 30 分钟,而不是设计的 15 分钟;
 * 2026-10-24 minor)。
 */
function scheduleInlineRunExpiry(run: InlineAnalyzeRun): void {
  clearInlineRunTimer(run.agentId);
  const elapsed = Date.now() - lastSeenAt(run);
  const delay = Math.max(0, INLINE_RUN_TTL_MS - elapsed);
  const timer = setTimeout(() => {
    inlineRunTimers.delete(run.agentId);
    if (getCurrentRun(run.agentId) !== run) return;
    if (!isStaleInlineRun(run)) {
      scheduleInlineRunExpiry(run);
      return;
    }
    expireInlineRun(run);
  }, delay);
  inlineRunTimers.set(run.agentId, timer);
}

/** 2026-10-22 review F4-3:每个 agent 的「中止计数」(纯内存)。inline 回合
 *  被中止(⏹ / 新会话)时 +1 —— analyzeAgentConfig 发起回合前快照当前值,
 *  回合失败后比对:计数变了 = 期间被用户中止过,outcome="failed"(代际闸
 *  把回合作废)不该被当成「启动失败 / 端点不可用」去误导用户。
 *  用计数而不是布尔标记:布尔标记在「回合已 started 之后才被中止」时会
 *  残留,污染下一次尝试(下一次会被误判成「用户取消」);计数单调递增,
 *  每次尝试各记各的快照,互不串扰。 */
const abortCounts = new Map<string, number>();

/** LLM 事件(agent_config_optimize_proposed)。 */
export interface ConfigOptimizeProposedEvent {
  conversation_id: string;
  proposal_id: string;
  agent_id: string;
  path: string;
  items: ConfigOptimizeItemWire[];
  /** Rust 侧的发射时刻(epoch 毫秒)—— 归属判据靠它把提案锚回产出它
   *  的那一次回合(Rust wire 上恒在;缺失时退化为「该会话最后一个
   *  回合」)。 */
  ts?: number;
  /** 2026-10-24(review 轮 3 阻塞项 1):产出这条提案的**回合来源**
   *  (`"desktop"` / `"im"`)—— Rust 侧权威标记。桌面会话与
   *  IM 渠道共享 conversation id,归属不能靠时间序推断:非桌面的来源
   *  一律是聊天入口(提案必须可见)。缺省 = 未知来源 → 走回合窗口归属
   *  (旧行为)。 */
  turn_origin?: "desktop" | "im";
  /** 2026-10-24(review 轮 4 阻塞项):产出这条提案的那一次回合的身份
   *  (前端 `turnId`,经 `llm_chat` 上行 → Rust 原样回传)—— 归属判据的
   *  **第一优先级**:命中已登记的回合窗口即精确归位,不看时间序。同一
   *  桌面会话里两个回合的来源标记都是 `desktop`,来源区分不了它们:被
   *  中止(⏹)的 inline 回合的工具调用仍可能跑完并发射提案,其发射时刻
   *  晚于后起回合 → 只按时间序会算到后起回合头上(inline 产物漏进 Chat
   *  屏)。缺省 = 未知回合 → 退回时间序推断(旧行为)。 */
  turn_id?: string;
  /** 设置页 inline 回合的尝试身份;存在即权威归位设置页,重载后仍有效。 */
  inline_optimize_attempt_id?: string;
}

function toStoreItem(wire: ConfigOptimizeItemWire): ConfigOptimizeItem {
  return {
    keyPath: wire.key_path,
    current: wire.current,
    proposed: wire.proposed,
    grade: (wire.grade as ConfigOptimizeItem["grade"]) ?? "doc",
    reason: wire.reason ?? "",
    sourceKind: (wire.source_kind as ConfigOptimizeItem["sourceKind"]) ?? "doc",
    sourceRef: wire.source_ref ?? "",
    group: (wire.group as ConfigOptimizeItem["group"]) ?? "rejected",
    rejectReason: wire.reject_reason ?? null,
  };
}

function toStoreReport(wire: ConfigOptimizeReportWire): ConfigOptimizeReport {
  return {
    proposalId: wire.proposal_id,
    agentId: wire.agent_id,
    path: wire.path,
    outcomes: (wire.outcomes ?? []).map((o) => ({
      keyPath: o.key_path,
      expected: o.expected,
      actual: o.actual,
      verdict: o.verdict as ConfigOptimizeReport["outcomes"][number]["verdict"],
    })),
    verified: !!wire.verified,
    rolledBack: !!wire.rolled_back,
    backupPath: wire.backup_path ?? null,
    backupHash: wire.backup_hash ?? null,
    awaitingConfirmation: wire.awaiting_confirmation ?? [],
    undoAvailable: wire.undo_available ?? false,
  };
}

/** 提案事件的路由标记(2026-10-24)。
 *
 *  - `kind="inline"`:提案来自某次 inline(设置页)分析回合 —— 带
 *    attemptId;**权威**:这条提案是 inline 回合的产物 → 归位设置页。
 *  - `kind="chat"`:提案来自**非** inline 回合(用户在 Chat 里让 AI
 *    分析)—— 显式声明「不是 inline」,免得被仍在册的 inline 尝试误吞。
 *  - `undefined`:无从归属(该会话没有桌面回合 / 事件不带 ts)——
 *    由本函数的兜底闸裁决。 */
export type ProposalRoute =
  | ({ kind: "inline" } & InlineAttemptRoute)
  | { kind: "chat"; conversationId: string };

/**
 * 收到提案 → 往消息流追加一张建议卡(不自动应用)。
 *
 * 双入口路由(2026-10-22):设置页「分析配置」发起的 inline 回合 → 卡片
 * 打 `origin: "settings"` + `hiddenInChat`,不在 Chat 视图上屏,由设置页
 * 「配置优化」卡内扫 messages 渲染;聊天入口(自然语言 / 装机引导
 * toast)→ 照旧在消息流上屏。
 *
 * ## 判据(2026-10-24:单一、一致)
 *
 * **I1**:inline 分析回合的提案**任何时候都不进 Chat 可见流**。
 * **I2**:聊天入口的提案**必须可见**(不能被静默吞进设置页)。
 *
 * 新 wire 由 `inline_optimize_attempt_id` 自描述 inline 身份,页面重载后
 * 也不需要恢复内存窗口。`route` 缺失时本函数用同一个归属函数再算一次;
 * 只有不带回合身份的旧事件才可能落到窗口与在途尝试兜底,兜底偏向 I2
 * (聊天提案可见)。带 `turn_id` 但窗口未知时绝不按时间戳认领新回合。
 */
export async function handleConfigOptimizeProposed(
  evt: ConfigOptimizeProposedEvent,
  route?: ProposalRoute,
): Promise<void> {
  // 归属判据(route 优先;缺失则用同一个函数再算一次)。
  const decision =
    route ??
    attributeProposalTurn(
      evt.conversation_id,
      evt.ts,
      evt.turn_origin,
      evt.turn_id,
      evt.inline_optimize_attempt_id,
    );
  let inline: boolean;
  let run: InlineAnalyzeRun | undefined;
  if (decision?.kind === "inline") {
    // 来自某次 inline 回合 —— **权威**:归位设置页。册内记录只用于
    // 相位 bookkeeping(推进 / 清除),不在册也不丢卡片:丢卡片等于
    // 丢掉用户等了半天的那份分析结果。
    inline = true;
    run = getRunByAttemptId(decision.attemptId);
  } else if (decision?.kind === "chat") {
    // 明确来自聊天回合 —— 一律进消息流。
    inline = false;
  } else {
    // 无从归属:最后一道闸 —— 该 agent 有一次**在途**的 inline 尝试
    // 且会话一致 → 归位设置页;否则按聊天入口处理(I2 偏向)。
    const active = getCurrentRun(evt.agent_id);
    inline =
      !!active &&
      active.state === "active" &&
      active.conversationId === evt.conversation_id;
    if (inline) run = active;
  }
  if (inline && run) {
    // 提案事件带的会话才是这次尝试的真实会话(发起快照可能已过时)。
    run.conversationId = evt.conversation_id;
    run.proposed = true;
  }
  const store = useStore.getState();
  const items = (evt.items ?? []).map(toStoreItem);
  const proposal: ConfigOptimizeProposal = {
    proposalId: evt.proposal_id,
    conversationId: evt.conversation_id,
    agentId: evt.agent_id,
    path: evt.path,
    items,
    status: "pending",
    ...(inline ? { origin: "settings" as const } : {}),
  };
  const msgId = store.pushMessage({
    role: "assistant",
    content: "",
    configOptimizeProposal: proposal,
    ...(inline ? { hiddenInChat: true } : {}),
  });
  cardByProposal.set(evt.proposal_id, msgId);
  if (inline && run) {
    // 提案到达 → 相位推进(清掉 analyzing / no_suggestions / failed)。
    // 同一次尝试的提案可能在 chat_finished 之后才落定,相位此时已被
    // 推进到 no_suggestions / failed —— 一并清掉。
    // 用 run.agentId(不是 evt.agent_id):inline 回合分析的 agent 与
    // 提案的 agent 理论上一致,但跨 agent 时相位属于发起方。
    clearInlineRunPhase(run.agentId, run);
  }
}

/**
 * 状态栏解析确认「已生效」(Phase 2)。
 *
 * 按 proposal_id 找到卡片并标记 confirmed —— 卡片从「待生效确认」翻成
 * 「已生效」。找不到卡片(页面重载后卡片不在了)静默忽略。
 */
export async function handleConfigOptimizeConfirmed(evt: {
  proposal_id: string;
  dimensions: string[];
}): Promise<void> {
  // 按 proposal_id **扫 store** 找卡片,不依赖内存 map —— 页面重载后
  // map 是空的,但持久化的卡片还在(确认事件仍要能把它翻成「已生效」)。
  const msgId = cardByProposal.get(evt.proposal_id) ?? findMessageByProposal(evt.proposal_id);
  if (!msgId) return;
  const p = currentProposal(msgId);
  if (!p) return;
  const merged = Array.from(
    new Set([...(p.confirmedDimensions ?? []), ...evt.dimensions]),
  );
  patchProposal(msgId, {
    confirmed: true,
    confirmedDimensions: merged,
  });
}

/// 按 proposal_id 在消息流里找卡片(重载后仍有效)。
function findMessageByProposal(proposalId: string): string | null {
  const hit = useStore
    .getState()
    .messages.find((m) => m.configOptimizeProposal?.proposalId === proposalId);
  return hit?.id ?? null;
}

function currentProposal(messageId: string): ConfigOptimizeProposal | null {
  const msg = useStore.getState().messages.find((m) => m.id === messageId);
  return msg?.configOptimizeProposal ?? null;
}

function patchProposal(
  messageId: string,
  patch: Partial<ConfigOptimizeProposal>,
): void {
  const p = currentProposal(messageId);
  if (!p) return;
  useStore.getState().updateMessage(messageId, {
    configOptimizeProposal: { ...p, ...patch },
  });
}

/**
 * 应用所选建议。
 *
 * 两步:先授权(绑定哈希),再 apply(消费授权 + 写盘 + 校验)。
 * 任一步失败都不写盘 —— 授权是前置闸。
 *
 * 2026-10-24 review R3:失败必须**无条件**落到卡片上。面板侧的失败
 * 痕迹与 toast 会被「换提案 / 换 agent」的视图闸挡掉,只留面板状态
 * 等于「应用失败」在 UI 上彻底消失 —— 失败状态写回**这条提案消息**
 * (旧提案也照样看得见),面板再叠一层自己的提示。
 */
export async function applyConfigOptimize(
  messageId: string,
  keys: string[],
): Promise<void> {
  const p = currentProposal(messageId);
  if (!p) return;
  if (keys.length === 0) {
    toast.info(i18n.t("chat:configOptimize.nothingSelected"));
    return;
  }
  try {
    await agentConfigOptimizeGrant(p.proposalId, keys);
    const wire = await agentConfigApplyProposal(p.proposalId);
    const report = toStoreReport(wire);
    patchProposal(messageId, {
      // 三态:验证通过 = applied;验证失败但回滚成功 = rolled_back;
      // 验证失败**且**回滚也失败 = apply_failed(配置留着未经验证的新值)。
      status: report.verified
        ? "applied"
        : report.rolledBack
          ? "rolled_back"
          : "apply_failed",
      report,
      // 撤销可用性取自壳层(落盘回执在不在 + 写前备份形态可用)—— 与
      // 「验证是否通过」无关:验证失败但回滚也失败时,撤销恰恰是用户最
      // 需要的手段。
      undoAvailable: report.undoAvailable,
      // 待生效确认的到期时刻优先用壳层回带的值(单一来源:壳层写入 store 的
      // 截止时刻与这里是同一次计算);缺失(旧壳层)才回退本地常量 ——
      // 两份 5 分钟硬编码曾是台账 2026-10-22 #122 的问题,回退只为兼容。
      confirmDeadline: report.awaitingConfirmation.length
        ? (wire.confirm_deadline ?? Date.now() + CONFIRM_TIMEOUT_MS)
        : undefined,
    });
  } catch (e) {
    // 命令本身失败(授权失效 / 提案陈旧 / 写盘报错)—— 卡片翻「未应用」,
    // 且撤销置灰(本次没有可撤销的写入:命令抛错 = 没写进磁盘)。
    // 状态用 `apply_error` 而不是 `apply_failed`:后者是「写进去了但
    // 没验过、且回滚也失败」,文案完全不同,混用会让人以为配置已被
    // 改坏。异常继续上抛,让面板自己决定要不要补一条 toast。
    patchProposal(messageId, { status: "apply_error", undoAvailable: false });
    throw e;
  }
}

/** 撤销本次优化(从写前备份恢复;幂等)。 */
export async function undoConfigOptimize(messageId: string): Promise<void> {
  const p = currentProposal(messageId);
  // 撤销由**壳层**判定能不能做(落盘回执在不在 + 写前备份形态可用);
  // 写前文件本来就不存在时哈希是空的 —— 那时撤销的动作是「删掉新建的
  // 文件」,不是「从 .bak 恢复」,不能在前端就拒掉。
  if (!p?.report || p.undoAvailable === false) {
    toast.error(i18n.t("chat:configOptimize.undoUnavailable"));
    return;
  }
  await agentConfigOptimizeRollback(p.proposalId, p.report.backupHash ?? "");
  patchProposal(messageId, { status: "undone" });
}

/** 待生效确认的等待窗口(5 分钟):超期翻「未确认」——
 *  语义未确认 ≠ 写入错误,不自动回滚,由用户决策。
 *
 *  2026-10-22 台账 #122:权威来源是 apply 报告里的 `confirm_deadline`
 *  (壳层写入待确认 store 的同一个时刻);本常量只在回执缺失(旧壳层 /
 *  手工构造的报告)时兜底。 */
export const CONFIRM_TIMEOUT_MS = 5 * 60 * 1000;

/**
 * 建议卡的「已了解」—— 纯展示,不写任何配置(Phase 0 语义保留)。
 *
 * 用**独立状态** `dismissed`,不复用 `expired`(那是「应用重启导致授权
 * 失效」的语义,文案完全不同)。
 */
export function dismissConfigOptimize(messageId: string): void {
  patchProposal(messageId, { status: "dismissed" });
}

/**
 * 「分析配置」入口:发起一个 host 回合,让 LLM 读现状并提交提案。
 *
 * 走 hostTurn.ts 的闸序(冷却 / 凭据 / auth / busy)—— 与其它 host 回合
 * 同纪律。回合本身不写盘:LLM 只能读现状 + 提交提案,建议卡出现后由用户
 * 逐条勾选才落盘。
 *
 * 双入口(2026-10-22):
 * - `entry: "settings"`(设置页「分析配置」按钮)—— inline 回合:登记
 *   册内尝试(attemptId + 相位),回合消息全部打 `hiddenInChat` 不上
 *   Chat 屏;卡内相位
 *   机推进 analyzing →(提案到达)清相位扫 messages 渲染 /(回合结束
 *   无提案)no_suggestions /(错误收尾)failed /(回合压根没发出去)failed。
 *   回合被中止(⏹)走 noteInlineOptimizeTurnAborted:相位清回初始态。
 *   **提案的归属不靠这里登记**(2026-10-24):归属由「产出它的那一次
 *   回合」决定(见 handleConfigOptimizeProposed 的判据),册内记录只
 *   用于相位 bookkeeping。
 * - `entry: "chat"`(聊天自然语言 / 装机引导 toast)—— 现状不变:
 *   回合消息与建议卡照常进 Chat 消息流。
 */
export async function analyzeAgentConfig(
  agentId: string,
  entry: "settings" | "chat" = "chat",
): Promise<string> {
  const { fireHostTurnGuarded } = await import("./hostTurn");
  const { toast: showToast } = await import("./toast");
  // 提示词本地化(与其它 host 回合同纪律):英文用户的回合提示不该是
  // 中文;模型写出的逐条理由也会照原样渲染在卡片上。
  const userText = i18n.t("chat:configOptimize.analyzePrompt", { agent: agentId });
  const inline = entry === "settings";
  if (inline) {
    const existing = getCurrentRun(agentId);
    if (existing?.state === "active") {
      if (isStaleInlineRun(existing)) {
        // 陈旧(上一轮的终态通知一直没来)→ 先回收:解除 busy 闸 + 清相位,
        // 否则该 agent 的分析入口被永久锁死(只能重启应用)。
        expireInlineRun(existing);
      } else {
        // 同一 agent 的前一次启动尚未落定时不覆盖它的路由;否则后来的
        // cooldown / busy 返回会把真正的在途尝试删掉。
        //
        // 文案与「有回合在途(对话 / IM 渠道)」分开:这一档的成因是
        // **上一次分析还没收尾**(2026-10-24 缺陷 5),复用同一句会让
        // 用户以为是聊天在挡。
        showToast.info(i18n.t("chat:configOptimize.analyzeBusyPrevious"));
        return "busy";
      }
    }
  }
  const inlineRun: InlineAnalyzeRun | null = inline
    ? {
        attemptId: createInlineAttemptId(),
        agentId,
        conversationId: useStore.getState().currentConversationId,
        proposed: false,
        state: "active",
        startedAt: Date.now(),
      }
    : null;
  if (inlineRun) {
    putInlineRun(inlineRun);
    scheduleInlineRunExpiry(inlineRun);
  }
  // 中止计数快照(2026-10-22 review F4-3):回合期间被用户 ⏹ 掉 → 计数
  // 变化 → outcome="failed" 是「用户主动取消」,不是「端点不可用」。
  const abortCountBefore = abortCounts.get(agentId) ?? 0;
  let outcome: string;
  try {
    outcome = await fireHostTurnGuarded(
      {
        userText,
        displayText: i18n.t("settings:agents.configOptimize.analyze"),
        mustReply: true,
        ...(inlineRun
          ? {
              inlineOptimizeAgent: agentId,
              inlineOptimizeAttemptId: inlineRun.attemptId,
            }
          : {}),
      },
      {
        cooldownKey: `config-optimize:${agentId}`,
        cooldownMs: 60_000,
        // busy 反馈由本函数统一给(见下方 busy 分支):busyPolicy:"toast"
        // 只兜得住 fireHostTurnGuarded 自己的 llmStreaming 闸,runAgent
        // 侧的 busy(IM 渠道在途回合)全程无提示 —— 两处都弹会双弹,
        // 只让一处弹则另一处没反馈。统一在这里弹一次,两种来源都覆盖。
        busyPolicy: "drop",
      },
    );
  } catch (e) {
    // 只清自己的登记;旧启动异常不得删掉后来尝试的路由。
    if (inlineRun && getCurrentRun(agentId) === inlineRun) {
      removeInlineRun(inlineRun);
      clearInlineRunTimer(agentId);
    }
    throw e;
  }
  const aborted = (abortCounts.get(agentId) ?? 0) !== abortCountBefore;
  const ownsInlineOutcome = !inlineRun || getCurrentRun(agentId) === inlineRun;
  // 已被新尝试取代的旧返回不再给新尝试弹终态反馈。
  if (ownsInlineOutcome) {
    if (outcome === "no_key" || outcome === "no_auth" || outcome === "auth_unsettled") {
      showToast.error(i18n.t("settings:agents.configOptimize.analyzeFailed"));
    } else if (outcome === "no_paid") {
      showToast.error(i18n.t("settings:agents.configOptimize.analyzeNeedsPaid"));
    } else if (outcome === "cooldown") {
      showToast.info(i18n.t("settings:agents.configOptimize.analyzeCooldown"));
    } else if (outcome === "busy") {
      showToast.info(i18n.t("chat:configOptimize.analyzeBusy"));
    } else if (outcome === "failed") {
      if (aborted) {
        showToast.info(i18n.t("chat:configOptimize.analyzeCancelled"));
      } else {
        showToast.error(i18n.t("settings:agents.configOptimize.analyzeStartFailed"));
      }
    }
  }
  if (inlineRun && ownsInlineOutcome) {
    if (outcome === "started") {
      if (inlineRun.state === "active" && !inlineRun.proposed) {
        if (!inlineRun.conversationId) {
          inlineRun.conversationId = useStore.getState().currentConversationId;
        }
        setInlineRunPhase(agentId, inlineRun, "analyzing");
      }
      // 回合在相位写入前就被中止(⏹)→ 不留 analyzing(按钮会永久禁用),
      // 回到可重试的初始态 + 可见反馈。
      if (aborted && inlineRun.state !== "finished") {
        inlineRun.state = "aborted";
        clearInlineRunTimer(agentId);
        clearInlineRunPhase(agentId, inlineRun);
        showToast.info(i18n.t("chat:configOptimize.analyzeCancelled"));
      }
    } else {
      // 回合没发出去(闸挡 / 失败)—— 只消费自己的登记。
      removeInlineRun(inlineRun);
      clearInlineRunTimer(agentId);
      if (outcome === "failed") {
        if (aborted) {
          clearInlineRunPhase(agentId, inlineRun);
        } else {
          setInlineRunPhase(agentId, inlineRun, "failed");
        }
      }
    }
  }
  return outcome;
}

/**
 * inline 回合的 chat_finished 钩子(llmEventListener 在清 currentTurn
 * 前调用):回合结束仍停在 analyzing = LLM 未提交提案(或回合失败),
 * 推进到 no_suggestions / failed,卡内给出可重试的明确终态。
 * 提案已到达的回合(analyzing 已被 handleConfigOptimizeProposed 清除)
 * 这里是 no-op。
 *
 * 2026-10-24 review R2:终态匹配**只按 attemptId** —— conversationId
 * 是发起快照,与回合实际会话不一致时(分析途中切了会话)若也参与匹配,
 * 整条通知会被丢掉:相位永远停在 analyzing(按钮永久禁用)、run 永远
 * active(该 agent 的后续尝试被 busy 闸全拒,只能重启应用)。
 */
export function noteInlineOptimizeTurnFinished(
  agentId: string,
  failed: boolean,
  route?: InlineAttemptRoute,
): void {
  // 终态通知按 attemptId 找册内尝试(2026-10-24):册内记录**按
  // attemptId 登记**,不再按 agent 覆盖 —— 「inline A 结束后又起了
  // inline B」时,A 的迟到终态必须只影响 A,不能清新尝试 B 的相位。
  const run = route?.attemptId
    ? getRunByAttemptId(route.attemptId)
    : getCurrentRun(agentId);
  if (run) {
    // 已被新尝试取代 → 忽略(旧尝试的终态不得清新尝试的相位)。
    if (route?.attemptId && run !== getCurrentRun(agentId)) return;
    if (!attemptMatches(run, route)) return;
    if (run.state === "aborted") return;
    run.state = "finished";
    clearInlineRunTimer(run.agentId);
    // 回合实际会话与发起快照不一致时以实际为准(提案事件带的是它)。
    if (route?.conversationId) run.conversationId = route.conversationId;
    if (run.proposed) return;
    setInlineRunPhase(run.agentId, run, failed ? "failed" : "no_suggestions");
    return;
  }
  // 册内没有对应记录(旧镜像 / 该尝试已被淘汰)→ 兼容路径:只推进它自己
  // 写出的 analyzing(没有 attemptId 的历史条目),不影响其它已带
  // attemptId 的在途相位。
  const st = useStore.getState();
  const current = st.configOptimizeInline[agentId];
  if (current?.phase !== "analyzing" || current.attemptId) return;
  st.setConfigOptimizeInline(agentId, {
    phase: failed ? "failed" : "no_suggestions",
    at: Date.now(),
    // 条目里的会话 id 是设置页过滤的依据(见 R6):整条替换时别把它丢了。
    ...(current.conversationId
      ? { conversationId: current.conversationId }
      : {}),
  });
}

/**
 * 按 attemptId 终结册内尝试(2026-10-25,PR #131 Task 3)。
 *
 * 历史 inline 回合(页面重载前发起、回合事件自带
 * `inline_optimize_attempt_id`)的 `chat_finished` 只带 attempt id —— 本页
 * 没有 `currentTurn`,调用方无从得知 agentId。语义与
 * `noteInlineOptimizeTurnFinished` 的 attemptId 档逐条一致:
 *   - 找到册内 run 才终结;已被新尝试取代 → 忽略;
 *   - 找不到 run = 从未登记(重载后册已清空 / 已淘汰)→ **no-op**,
 *     绝不去猜 store 里别的 agent 的相位。
 */
export function noteInlineOptimizeTurnFinishedByAttempt(
  attemptId: string,
  failed: boolean,
  conversationId?: string,
): void {
  const run = getRunByAttemptId(attemptId);
  if (!run || run.state !== "active") return;
  // 已被新尝试取代 → 忽略(旧尝试的终态不得清新尝试的相位)。
  if (getCurrentRun(run.agentId) !== run) return;
  run.state = "finished";
  clearInlineRunTimer(run.agentId);
  // 回合实际会话与发起快照不一致时以实际为准(提案事件带的是它)。
  if (conversationId) run.conversationId = conversationId;
  if (run.proposed) return;
  setInlineRunPhase(run.agentId, run, failed ? "failed" : "no_suggestions");
}

/**
 * inline 回合被用户中止;attemptId 不匹配的旧通知直接丢弃。
 *
 * 2026-10-24 review R4:**没有册内尝试时不得计入中止计数** —— 那不是本
 * 流程的中止(例如普通对话回合被 ⏹)。此前仍会 +1,污染下一次
 * analyzeAgentConfig 的 aborted 判定,把真实启动失败说成「已取消」。
 * 只清旧镜像留下的 analyzing 相位(无 attemptId 的历史条目),且**不弹
 * 提示** —— 普通对话回合被中止不该让用户看到「分析已取消」。
 */
export function noteInlineOptimizeTurnAborted(
  agentId: string,
  route?: InlineAttemptRoute,
): void {
  // 同上:按 attemptId 找册内尝试(册内记录按 attemptId 登记)。
  const run = route?.attemptId
    ? getRunByAttemptId(route.attemptId)
    : getCurrentRun(agentId);
  if (run) {
    // 已被新尝试取代 → 忽略(旧尝试的中止不得清新尝试的相位)。
    if (route?.attemptId && run !== getCurrentRun(agentId)) return;
    if (!attemptMatches(run, route)) return;
    if (run.state !== "active") return;
    run.state = "aborted";
    clearInlineRunTimer(run.agentId);
    if (route?.conversationId) run.conversationId = route.conversationId;
    abortCounts.set(agentId, (abortCounts.get(agentId) ?? 0) + 1);
    const st = useStore.getState();
    if (st.configOptimizeInline[agentId]?.phase === "analyzing") {
      clearInlineRunPhase(agentId, run);
      toast.info(i18n.t("chat:configOptimize.analyzeCancelled"));
    }
    // 相位还没写进 store 时,analyzeAgentConfig 通过中止计数识别取消。
    return;
  }
  // 无册内尝试:旧镜像的 analyzing 相位(没有 attemptId)仍要清掉 ——
  // 否则设置页按钮永久禁用。中止计数**不动**(见上)。
  const st = useStore.getState();
  const current = st.configOptimizeInline[agentId];
  if (current?.phase === "analyzing" && !current.attemptId) {
    st.setConfigOptimizeInline(agentId, null);
  }
}

/** 测试重置。 */
export function __resetConfigOptimizeForTests(): void {
  cardByProposal.clear();
  inlineRuns.clear();
  runIdsByAgent.clear();
  abortCounts.clear();
  for (const timer of inlineRunTimers.values()) clearTimeout(timer);
  inlineRunTimers.clear();
}
