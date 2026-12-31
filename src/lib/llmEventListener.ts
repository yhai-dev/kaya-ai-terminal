import { withSelfInducedStreamingReset } from "./streamingReset";
import { clearRecoveryTicket, recoveryTicket, saveRecoveryTicket, type TurnIdentity, type TurnSnapshot } from "./turnRecovery";
import {
  __resetModelRejectionFallbackForTests,
  claimModelRejectionFallback,
  restoreTurnDisplay,
  restoreAnchoredMessages,
} from "./turnRecoveryDisplay";
import { llmAttachCurrentTurn, llmTurnLifecycleSnapshot, llmTurnRecover } from "./tauri";
import { captureQueueTurnIdentity } from "./queueTurnIdentity";
// src/lib/llmEventListener.ts
//
// Translates backend Tauri events into store mutations AND writes the
// audit trail (per-session JSONL via recordEvent). Registered once on
// app mount; lives for the app's lifetime.
//
// Audit recording was previously done in the old TS runAgent loop (pre
// Rust-refactor). The Rust backend emits structured events, but the
// JSONL audit side stays in TS — the event listener is the natural place
// to write them, since it already maps Rust events to store mutations
// and has the full event payload.
//
// IMPORTANT: Rust's LlmEvent enum uses `#[serde(rename_all = "snake_case")],
// so ALL multi-word fields arrive as snake_case (conversation_id, message_id,
// tool_call_id, finish_reason). The frontend accesses these as raw JSON
// properties — NOT via the TypeScript LlmEvent type (which is a type assertion
// and does not perform field-name transformation). Use evt.message_id etc.,
// NOT evt.messageId.

import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import i18n from "i18next";
import { confirmChatThread, useStore } from "./store";
import { recordEvent, computeSystemPromptFingerprint } from "./audit";
import { toast } from "./toast";
import { ReasoningAccumulator } from "./reasoningAccumulator";
import { handleControlGrantRequest } from "./controlGrants";
import { handleConfigEditRequest } from "./configEditGrants";
import { handleScheduleChangeRequest } from "./scheduleRequests";
import { keychainTransientText } from "./platform";
import { entitlementFriendlyText } from "./entitlementText";
import { friendlyToolErrorKey } from "./toolErrorDisplay";
import { localizeChatError } from "./agentErrors";
import {
  CODEX_TOOL_BUDGET_EXHAUSTED,
  parseCodexRuntimeErrorCode,
  formatCodexRuntimeError,
} from "./codexRuntime";
import { getLastSentImages, setLastSentImages } from "./lastSentImages";
import { enforceImageBudgetForAddition } from "./imageBudget";
// 类型-only import(编译期擦除,无运行时求值 → 不引入模块循环)。
import type { ProposalRoute } from "./configOptimize";

// Tracks the mapping from Rust-side messageId → store-generated message ID.
// This is necessary because:
// 1. Rust generates the messageId (e.g. "asm_xxx") before we know the store UUID
// 2. pushMessage() generates a random UUID that we can't predict
// 3. Subsequent text_delta/reasoning_delta events reference the Rust messageId
const rustMsgIdToStoreId = new Map<string, string>();

// ─── 飞书镜像:pending user-commit 去重标记(2026-08-22,Task 9b)────────
// 竞态背景:桌面 runAgent 乐观上屏用户消息后,Rust 的
// user_message_committed 事件可能在 llm_chat invoke resolve 之前到达
// listener,无法靠「invoke 返回后注册桥」去重。runAgent 在调 llmChat
// 之前把 {conversationId, content} 登记进来;listener 收到事件先消费
// 标记 —— 命中说明是桌面自己发的(已乐观上屏),跳过;未命中说明是
// 渠道(飞书)来源,补用户气泡。
// key = conversationId + '\n' + content;content 是 wire 上的
// outboundText。命中判定两档(consumePendingUserCommit):
//   1. 精确相等 —— 无绑定前缀的常规路径(Rust 二次 guard 是 no-op,
//      committed content == outboundText);
//   2. "\n\n" 后缀命中(2026-09-15,Phase 0-C)—— 绑定前缀组装下沉
//      Rust 后,绑定态下 Rust 的 committed content = 「前缀 + "\n\n" +
//      outboundText」,而 runAgent 登记的仍是不含前缀的 outboundText
//      (前端不再预知前缀,这是下沉的目的)。同 conv 下登记内容是事件
//      内容的 "\n\n" 后缀 ⟹ 同一消息的 Rust 补齐形态。
useStore.subscribe((state, previous) => {
  if (state.chatSessionId !== previous.chatSessionId) clearRecoveryTicket();
});

const pendingUserCommits = new Map<string, string | undefined>();
// 容量上限:runAgent 异常路径(invoke 失败 / abort)标记可能不被消费,
// 小上限防累积;超出丢最旧(Set 保持插入序)。
const MAX_PENDING_USER_COMMITS = 8;

function pendingUserCommitKey(conversationId: string, content: string): string {
  return conversationId + "\n" + content;
}

/** 登记一条「桌面已乐观上屏」的用户消息。由 runAgent 在 llmChat 之前调用。 */
export function markPendingUserCommit(
  conversationId: string,
  content: string, turnId?: string,
): void {
  if (pendingUserCommits.size >= MAX_PENDING_USER_COMMITS) {
    const oldest = pendingUserCommits.keys().next().value;
    if (oldest !== undefined) pendingUserCommits.delete(oldest);
  }
  pendingUserCommits.set(pendingUserCommitKey(conversationId, content), turnId);
}

/**
 * 消费一条 pending 标记;命中返回 true(桌面来源,事件应跳过)。
 * 消费语义:同一条标记只挡一次事件 —— 第二次同内容事件按渠道来源处理。
 *
 * 两档命中(见上方常量块注释):先精确相等;未命中再按「同 conv 登记
 * 内容是事件内容的 "\n\n" 后缀」兜底(Phase 0-C:Rust 在 committed
 * content 前拼绑定前缀,登记内容是不含前缀的 outboundText)。后缀匹配
 * 不误伤渠道来源消息:IM 回合不携 agent_target,committed 不拼前缀,
 * 只能走精确档;碰撞要求飞书用户消息恰好以 "\n\n" + 桌面出站原文结尾,
 * 且同 conv 同时有桌面在途回合,实际不可达。
 */
export function consumePendingUserCommit(
  conversationId: string,
  content: string, turnId?: string,
): boolean {
  const key = pendingUserCommitKey(conversationId, content);
  if (pendingUserCommits.has(key)) {
    pendingUserCommits.delete(key);
    return true;
  }
  const convPrefix = conversationId + "\n";
  for (const [k, markedTurnId] of pendingUserCommits) {
    if (!k.startsWith(convPrefix)) continue;
    const marked = k.slice(convPrefix.length);
    if ((marked.length > 0 && content.endsWith("\n\n" + marked)) || (!!turnId && markedTurnId === turnId)) {
      pendingUserCommits.delete(k);
      return true;
    }
  }
  return false;
}

/**
 * turn 边界清理:清掉 pending 标记(防泄漏:invoke 失败 / abort 后标记
 * 不残留)。传 conversationId 时只清属于该会话的条目;不传则全清
 * (clearTurnContext 场景,与 rustMsgIdToStoreId.clear() 同语义)。
 */
function clearPendingUserCommits(conversationId?: string): void {
  if (conversationId === undefined) {
    pendingUserCommits.clear();
    return;
  }
  const prefix = conversationId + "\n";
  for (const key of pendingUserCommits.keys()) {
    if (key.startsWith(prefix)) pendingUserCommits.delete(key);
  }
}

/**
 * Round-117 defense-in-depth: sanitize a wire `error` string before
 * embedding it in a chat-stream banner. The Rust side currently sends
 * a short single-line message ("final no-tools synthesis failed —
 * provider returned empty response"), but a future change could pipe
 * through a longer provider trace or a multi-line error. The banner
 * layout would break under either, and a misbehaving provider could
 * inject ANSI escapes that confuse the markdown renderer.
 *
 * - Cap length at 200 chars (matches the existing audit truncation)
 * - Collapse any newlines to a single space (preserves read-flow)
 * - Strip ANSI escape sequences (CSI / OSC)
 * - Empty / all-ANSI input returns "" — the call site substitutes the
 *   i18n noDetail fallback (2026-09-07 review round-3 F-5; previously
 *   hardcoded "(无详情)" here, shown to en users too).
 */
function truncateForBanner(
  raw: string | undefined | null,
  max: number,
): string {
  if (!raw) return "";
  const stripped = raw
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "")
    .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "");
  const oneLine = stripped.replace(/[\r\n]+/g, " ").trim();
  if (oneLine.length <= max) return oneLine;
  return oneLine.slice(0, max - 1) + "…";
}

// Per-turn audit context, snapshotted at the start of runAgent. Events
// arriving AFTER the user clicks "新会话" must still be attributed to
// the turn's original session id, not the new one. Set by setTurnContext
// at the top of runAgent.
interface TurnContext {
  recovered?: boolean;
  sessionId: string;
  conversationId: string;
  startMs: number;
  /** 2026-10-24 review 阻塞项 2:本回合的唯一身份(与回合窗口上的
   *  `turnId` 同一个值)—— 「启动失败」「被中止」两条路径按它精确命中
   *  自己那一次回合的窗口。 */
  turnId: string;
  /** 2026-10-22(配置优化内联进设置页):设置页「分析配置」inline 回合
   *  的发起 agent id —— 本回合 listener 侧产生的消息(text_delta /
   *  reasoning_delta / tool_call_started 的 placeholder)全部打
   *  `hiddenInChat`,不上 Chat 屏;chat_finished 时据此通知
   *  configOptimize 终结卡内「分析中」相位。 */
  inlineOptimizeAgent?: string;
  /** inline 尝试身份,随 ChatArgs 上行并由提案事件回传。 */
  inlineOptimizeAttemptId?: string;
  /** 自动 Coding 汇报：当前回合的所有变更事件均 fail-closed。 */
  readOnly?: boolean;
  /** 本回合为纯桌面本机 AGY 汇报或工具触及本机 AGY（Remote SPA 审计读取时需整回合隔离）。 */
  desktopOnlyLocalAgy?: boolean;
  /** 本回合已在 wire 上凭 turn/attempt id 自识别;此后无 id finish 不得认领它。 */
  identifiedOnWire?: boolean;
}
let currentTurn: TurnContext | null = null;

/** runAgent 入口到 setTurnContext 之间的 desktop 全局状态持有权。 */
let pendingDesktopTurn = false;

export function beginDesktopTurn(): void {
  pendingDesktopTurn = true;
}

export function releasePendingDesktopTurn(): void {
  pendingDesktopTurn = false;
}

/**
 * 建会话前的 inline 身份。attemptId 由 runAgent 入口生成并一路带到
 * TurnContext,使 pre-conversation 中止也只能清理同一次尝试。
 */
let pendingInlineOptimizeTurn: { agentId: string; attemptId: string } | null = null;

// When `clearTurnContext` is called (by stopAgent), set this so the
// per-event conversation_id filter drops every subsequent event until the
// next setTurnContext. The natural chat_finished path does NOT set this —
// it allows events for the same conv_id to keep being processed (a chat
// can have tool calls after the first AssistantFinished, and the same
// Rust messageId can fire another text_delta for the new assistant
// message). Only the user's ⏹ click should lock the listener down.
let dropUntilNextTurnStart = false;

/**
 * 尝试 id 的**唯一**生成点(2026-10-24)。
 *
 * 此前 llm.ts 与 llmEventListener 各自写了一份 `crypto.randomUUID()`
 * 兜底 —— 两处会铸出**不同**的 id:一旦某条路径只调其一,终态按
 * attemptId 判等永远匹配不上(相位卡在 analyzing、busy 闸死锁),只能
 * 等 TTL 回收兜底。现在所有 id 都从这里出。
 */
export function createInlineAttemptId(): string {
  return crypto.randomUUID();
}

/**
 * 本页回合窗口:兼容不带 inline 标识的旧提案事件,并支持启动失败 /
 * 中止按回合身份精确更新。新 wire 以事件自带的 inline attempt 为准,
 * 不依赖这份内存记录在页面重载后幸存。
 */
interface TurnWindow {
  conversationId: string;
  startMs: number;
  /**
   * 回合的**唯一身份**(2026-10-24 review 阻塞项 2)。
   *
   * 「启动失败」/「被中止」两条路径要精确作废/标记**自己那一次**回合的
   * 窗口。此前它们靠 `(会话, 起始时刻, attemptId?)` 定位:普通回合的
   * attemptId 恒 null(llm.ts 传 null),判据退化成「同会话 + 同起始
   * 毫秒」—— 同一毫秒里起的另一次 inline 回合的窗口会被误作废,它的
   * 迟到提案由此漏进 Chat 屏(违反 I1)。
   *
   * 现在每个回合(含普通回合)都有独立身份:`setTurnContext` 铸造一次,
   * 窗口与 TurnContext 各存一份,作废/标记按 id 精确命中。
   */
  turnId: string;
  /** inline(设置页「优化配置」)回合的 agent id;普通回合为 null。 */
  inlineAgent: string | null;
  /** 那次 inline 尝试的 id(与 configOptimize 册内登记同一个)。 */
  attemptId: string | null;
  /**
   * 该回合**从未真正开始**(启动被拒)→ 窗口作废(2026-10-24 review 阻塞项)。
   *
   * 未作废的 inline 窗口会把同会话后续的 IM / 聊天提案误判为「那次
   * inline 回合的产物」→ 提案被吞进设置页、从 Chat 消失(违反 I2:
   * 聊天入口的提案必须可见)。
   *
   * 作废只针对「启动失败」路径;**被用户中止**的回合窗口不得作废 ——
   * 它的迟到提案仍需归位到该 inline 窗口(见 abandonFailedTurnWindow)。
   */
  abandoned?: boolean;
  /**
   * 该回合被**用户中止**(⏹)→ 窗口保留但标此记(2026-10-24 自查)。
   *
   * 中止回合的迟到提案仍需归位到该 inline 窗口(I1),所以窗口不能删;
   * 但它也不能被「启动失败」路径当作待作废的窗口 —— 中止与新回合接管
   * 可能同时发生(⏹ 之后用户又发一条消息 → 新回合 setTurnContext →
   * 旧 invoke 才 reject),此时 `currentTurn` 已属新回合,靠「currentTurn
   * 为空 = 中止」的反推会误伤中止回合的窗口。
   */
  aborted?: boolean;
}

/** 回合窗口历史(追加序 = 起始时刻序)。 */
const turnWindows: TurnWindow[] = [];
/** 窗口保留上限(内存有界;超出后最老的窗口被淘汰)。 */
const TURN_WINDOW_LIMIT = 64;
/** 窗口保留时长(超过则最老的窗口被淘汰)。 */
const TURN_WINDOW_TTL_MS = 30 * 60 * 1000;

/**
 * inline 回合的活性心跳(attemptId → 最近一次该回合事件的到达时刻)。
 *
 * 用途:TTL 兜底只该回收「回合真的没动静」的尝试(2026-10-24 缺陷 3:
 * 纯墙钟 5 分钟会把「仍在跑但偏慢」的分析整条丢掉)。回合还在吐
 * delta / 工具事件 → 活性续期 → 不回收。
 */
const inlineTurnActivity = new Map<string, number>();

/** 某次 inline 尝试的最近活跃时刻(无心跳 = undefined)。 */
export function getInlineTurnActivityAt(attemptId: string): number | undefined {
  return inlineTurnActivity.get(attemptId);
}

/**
 * 记一次 inline 回合的活性心跳(2026-10-24 缺陷 3)。
 *
 * 回合还在吐事件 → 它还活着 → TTL 兜底不该回收它(纯墙钟会把「仍在
 * 跑但偏慢」的分析整条丢掉:相位被清、busy 闸解除、随后到达的提案
 * 被丢弃,分析结果无声消失)。
 */
export function noteInlineTurnActivity(attemptId: string): void {
  // Map.set 不刷新已有键的插入序;先删再插才是按最近活跃排序的 LRU。
  inlineTurnActivity.delete(attemptId);
  inlineTurnActivity.set(attemptId, Date.now());
  // 心跳表有界(淘汰最久未活跃的条目)。
  while (inlineTurnActivity.size > 32) {
    const oldest = inlineTurnActivity.keys().next();
    if (oldest.done) break;
    inlineTurnActivity.delete(oldest.value);
  }
}

/**
 * 回合 id 的**唯一**生成点(2026-10-24 review 阻塞项 2)。
 *
 * 计数器而非随机 id:回合身份只需「本进程内唯一且可比较」,计数器
 * 可读性更好(排查时能直接看出是第几次回合),且不与 inline 尝试 id
 * 的工厂(随机 uuid)混用 —— attemptId 标识 inline 尝试,turnId 标识
 * 一次回合并随 ChatArgs 上行。
 *
 * **页面级随机前缀**(2026-10-24 review 轮 4):webview 重载会重置本模块
 * (计数器从 1 重来),而**后端仍在跑的旧回合**还会回传它那次的 id ——
 * 没有前缀时,重载后的新回合可能铸出与旧回合相同的 id,旧回合的迟到
 * 提案就会被认领成新回合的产物(inline 产物漏进 Chat 屏)。前缀让不同
 * 页面会话铸出的 id 不可能相同。
 */
let turnSeq = 0;

const PAGE_NONCE = (() => {
  try {
    return crypto.randomUUID().slice(0, 8);
  } catch {
    // 环境无 crypto.randomUUID(jsdom 老版本等)→ 退回随机串。
    // 这是**不透明标识**而非密钥,随机串足够。
    return Math.random().toString(36).slice(2, 10);
  }
})();

export function createTurnId(): string {
  turnSeq += 1;
  return `turn-${PAGE_NONCE}-${turnSeq}`;
}

/** 登记一条回合窗口(并淘汰过老的窗口)。 */
function recordTurnWindow(window: TurnWindow): void {
  turnWindows.push(window);
  const cutoff = Date.now() - TURN_WINDOW_TTL_MS;
  while (turnWindows.length > 1 && turnWindows[0].startMs < cutoff) {
    turnWindows.shift();
  }
  while (turnWindows.length > TURN_WINDOW_LIMIT) {
    turnWindows.shift();
  }
}

/**
 * 标记「被用户中止」的回合窗口(窗口**保留**,只打标记)。
 *
 * 中止回合的迟到提案仍需归位到该 inline 窗口(I1),所以窗口不能删;
 * 标记只是告诉「启动失败」路径别把它当待作废窗口(见
 * abandonFailedTurnWindow)。
 */
function markTurnWindowAborted(turnId: string): void {
  for (const w of turnWindows) {
    if (w.abandoned || w.aborted) continue;
    if (w.turnId !== turnId) continue;
    w.aborted = true;
  }
}

/**
 * 废弃一条「从未真正开始」的回合窗口(2026-10-24 review 阻塞项)。
 *
 * 背景:inline 回合的窗口在 `setTurnContext` 时就登记,但 llm_chat 可能
 * 在 Rust 注册点被拒(`host_turn_skipped` / entitlement / 参数校验失败)——
 * 回合**从未真正开始**,不可能产出任何提案。可窗口还在,于是同会话后续
 * 的 IM / 聊天提案会被 `attributeProposalTurn` 误判成「那次 inline 回合
 * 的产物」→ `origin: "settings"` + `hiddenInChat` → 提案从 Chat 消失
 * (违反 I2:聊天入口的提案必须可见)。
 *
 * **按回合身份精确作废**(2026-10-24 review 阻塞项 2):只作废
 * `turnId` 对应的那一条,绝不误伤同会话 / 同毫秒的其它回合窗口。
 * 此前判据是 `(会话, 起始时刻, attemptId?)`,而普通回合的 attemptId
 * 恒 null —— 判据退化成「同会话 + 同起始毫秒」,同一毫秒里起的另
 * 一次 inline 回合的窗口会被连带作废,它的迟到提案由此漏进 Chat 屏
 * (违反 I1)。
 *
 * **被用户中止的回合不作废**:中止由 `clearTurnContext` 在窗口上打
 * `aborted` 标记(窗口保留,它的迟到提案仍需归位到该 inline 窗口);
 * 本函数跳过带该标记的窗口。
 */
export function abandonFailedTurnWindow(turnId: string): void {
  for (const w of turnWindows) {
    if (w.abandoned) continue;
    // 被用户中止的回合窗口**保留**(它的迟到提案仍需归位到该 inline
    // 窗口)。判据用显式标记而不是「currentTurn 是否为空」—— 中止之后
    // 用户可能又起了新回合(currentTurn 已属新回合),靠反推会误伤。
    if (w.aborted) continue;
    if (w.turnId !== turnId) continue;
    w.abandoned = true;
  }
}

/**
 * 提案事件的回合归属。
 *
 * 1. `inline_optimize_attempt_id` 是新 wire 的权威 inline 标识,事件自身
 *    即可归位;页面重载、窗口淘汰和中止后的迟到事件都不影响它。
 * 2. 旧事件没有该标识时,`turn_id` 命中本页窗口仍可精确归位;非桌面
 *    来源一律是聊天入口。带身份但窗口未知时不看时间戳,避免认领新回合。
 * 3. 只有连 `turn_id` 都没有的旧事件才按 `ts` 退回回合窗口推断。
 *
 * 返回 `undefined` = 旧事件在本页没有可用窗口,由调用方走可见性兜底。
 */
export function attributeProposalTurn(
  conversationId: string,
  ts: number | undefined,
  turnOrigin?: string,
  turnId?: string,
  inlineOptimizeAttemptId?: string,
):
  | { kind: "inline"; attemptId: string; conversationId: string }
  | { kind: "chat"; conversationId: string }
  | undefined {
  // 事件自携带的 inline 尝试身份是权威判据,不依赖随页面重载丢失的窗口。
  if (inlineOptimizeAttemptId) {
    return {
      kind: "inline",
      attemptId: inlineOptimizeAttemptId,
      conversationId,
    };
  }
  // 兼容不带 inline 标识的旧事件:命中本页窗口时仍可精确归位。
  if (turnId) {
    const byId = turnWindows.find(
      (w) =>
        w.turnId === turnId &&
        w.conversationId === conversationId &&
        !w.abandoned,
    );
    if (byId) {
      if (byId.inlineAgent && byId.attemptId) {
        return {
          kind: "inline",
          attemptId: byId.attemptId,
          conversationId,
        };
      }
      return { kind: "chat", conversationId };
    }
  }
  if (turnOrigin && turnOrigin !== "desktop") {
    return { kind: "chat", conversationId };
  }
  // 有回合身份却查不到窗口,说明它来自重载前或已淘汰的历史;不得仅凭
  // 时间戳把它认领给当前页面里的另一个回合。新 wire 没有 inline 标识
  // 即非 inline,保持聊天提案可见。
  if (turnId) return { kind: "chat", conversationId };
  let chosen: TurnWindow | undefined;
  if (typeof ts === "number" && Number.isFinite(ts)) {
    for (const w of turnWindows) {
      if (w.abandoned) continue;
      if (w.conversationId !== conversationId) continue;
      if (w.startMs > ts) continue;
      if (!chosen || w.startMs >= chosen.startMs) chosen = w;
    }
    if (!chosen) return undefined;
  } else {
    for (const w of turnWindows) {
      if (w.abandoned) continue;
      if (w.conversationId === conversationId) chosen = w;
    }
    if (!chosen) return undefined;
  }
  if (chosen.inlineAgent && chosen.attemptId) {
    return {
      kind: "inline",
      attemptId: chosen.attemptId,
      conversationId,
    };
  }
  return { kind: "chat", conversationId };
}

/**
 * 回合发起时登记 inline agent / attempt id(建会话**之前**)。
 * 非 inline 回合传 null(清槽)。
 *
 * 返回**生效**的 attempt id(缺省时在此生成):调用方(runAgent)必须
 * 用它把同一次尝试的身份一路带到 TurnContext —— 否则两处各铸一个
 * id,终态按 attemptId 判等永远匹配不上(见 createInlineAttemptId)。
 */
export function noteInlineOptimizeTurnStart(
  agentId: string | null,
  attemptId?: string,
): string | undefined {
  if (!agentId) {
    pendingInlineOptimizeTurn = null;
    return undefined;
  }
  const effective = attemptId ?? createInlineAttemptId();
  pendingInlineOptimizeTurn = { agentId, attemptId: effective };
  return effective;
}

/** Snapshot the audit context for the current turn. Called by runAgent. */
export function setTurnContext(
  sessionId: string,
  conversationId: string,
  startMs: number,
  inlineOptimizeAgent?: string,
  inlineOptimizeAttemptId?: string,
  readOnly = false,
  turnId = createTurnId(),
  desktopOnlyLocalAgy = false,
): string {
  globalFinishGeneration++;
  // 同一次尝试的 id 全程一致(2026-10-24):优先用调用方带来的
  // (configOptimize 册内登记的同一个),否则用建会话前登记的临时槽,
  // 都没有才新铸一个 —— 绝不在这里另铸一个与别处不同的 id。
  const effectiveAttemptId = inlineOptimizeAgent
    ? (inlineOptimizeAttemptId ??
      pendingInlineOptimizeTurn?.attemptId ??
      createInlineAttemptId())
    : undefined;
  pendingDesktopTurn = false;
  currentTurn = {
    sessionId,
    conversationId,
    startMs,
    turnId,
    inlineOptimizeAgent,
    inlineOptimizeAttemptId: effectiveAttemptId,
    readOnly,
    desktopOnlyLocalAgy,
  };
  // 回合窗口落档(2026-10-24):迟到的提案事件靠它精确归位到「产出它
  // 的那一次回合」—— 不再依赖「当前有没有在途回合」这类会过期的
  // 间接信号。
  recordTurnWindow({
    conversationId,
    startMs,
    turnId,
    inlineAgent: inlineOptimizeAgent ?? null,
    attemptId: effectiveAttemptId ?? null,
  });
  // 桌面回合**不再删除**同会话的外部回合登记(2026-10-25 fix round 1,
  // review Important #1):`releaseTurnContext`(host_turn_skipped 撤回)与
  // `abandonFailedTurnWindow` 都表示「桌面回合从未真正开始」,但在途 IM
  // 回合**还在跑**。此前在这里删登记且撤回路径不恢复 ⇒ 该 IM 回合余下的
  // delta / tool / finish 全被判 stale 丢弃(桌面镜像静默黑屏 + 永久
  // running 卡片)。现在两者共存,归属按 `turnId` 精确区分,「谁是更新
  // 的回合」由「谁是 llmStreaming 的持有者」判定(见 `ownsGlobalTurnState`)。
  // currentTurn 已是权威(2026-10-22 review F4-3):建会话前的临时槽清空。
  pendingInlineOptimizeTurn = null;
  dropUntilNextTurnStart = false;
  // Per-turn collections that get aggregated into the final assistant-turn
  // event when chat_finished arrives.
  pendingToolCallIds = new Set();
  pendingToolCallMeta = new Map();
  pendingReasoning.clear(); // round-115: use the public clear() API instead of re-allocating
  llmCallCount = 0;
  lastAssistantFinishReason = null;
  // 新的 turn 开始时清空 rustMsgIdToStoreId —— 否则上一 turn 的
  // messageId → storeId 映射会留到下一 turn,Rust 端如果因 UUID 复用
  // (或手动测试)发出同 message_id 的事件,会被错误地 append 到旧 store
  // 消息上,污染上一 turn 的内容。
  rustMsgIdToStoreId.clear();
  desktopTurnOwnedStoreIds.clear();
  // Task 9b:同理清掉本 conversation 的 pending user-commit 标记 ——
  // 上一 turn invoke 失败 / abort 留下的标记不得带进新 turn(残留标记
  // 会把飞书来源的同内容事件误判为桌面来源而丢气泡)。
  clearPendingUserCommits(conversationId);
  // 回合身份外送(2026-10-24 review 阻塞项 2):调用方(runAgent)在
  // 「启动失败」路径上要按它精确作废**本回合**的窗口 —— 此前靠
  // (会话, 起始时刻, attemptId?) 定位,普通回合 attemptId 恒 null,
  // 判据退化成「同会话 + 同起始毫秒」,会连带作废同毫秒里起的另一次
  // inline 回合的窗口(它的迟到提案由此漏进 Chat 屏)。
  return turnId;
}

/**
 * Clear the active-turn context. Called by stopAgent so any late events from
 * the just-aborted conversation get dropped at the top of the listener (they
 * carry an old conversationId that no longer matches currentTurn) instead of
 * mutating the new turn's store state.
 *
 * Also clears rustMsgIdToStoreId — see the setTurnContext comment for why
 * the message-id map MUST be reset between turns (Rust UUID reuse safety).
 *
 * After this returns, the per-event conversation_id filter drops ALL events
 * with a `conversation_id` field (see installLlmListener top). This is the
 * distinction from the natural `chat_finished` path: chat_finished is the
 * chat loop's normal exit, and the listener still wants to process any
 * trailing events for the same conv_id (e.g. a final tool_call_completed
 * emitted in the same batch); stopAgent is a user-initiated abort, and any
 * late event after it is a bug we want to drop, not replay.
 */
export function clearTurnContext(): void {
  clearRecoveryTicket();
  for (const [runtime, identity] of knownTurnIdentities) {
    if (identity.turn_id === currentTurn?.turnId) { markRuntimeTerminal(runtime); knownTurnIdentities.delete(runtime); }
  }

  // 2026-10-22(配置优化内联进设置页,review F2):中止路径必须通知配置
  // 优化状态机 —— 否则 inline 回合的 analyzing 相位永远停在 store 里
  // (设置页「优化配置」按钮对该 agent 永久禁用、提示永久挂着),且
  // 册内那次尝试没被消费(之后**聊天入口**的提案可能被误判成 inline →
  // 建议卡在 Chat 面板彻底不显示,只出现在设置页)。
  //
  // 只在 clearTurnContext(用户 ⏹ 的中止)通知;releaseTurnContext 是
  // 「回合从未开始」的自然态释放,不是中止 —— 不通知。
  //
  // review F4-3:currentTurn 为空时(pre-conversation 窗口,回合还没建
  // 会话)读建会话前登记的临时槽 —— 否则这一路的 inline 回合收不到
  // 中止通知。
  const abortedInline = currentTurn?.inlineOptimizeAgent
    ? {
        agentId: currentTurn.inlineOptimizeAgent,
        attemptId: currentTurn.inlineOptimizeAttemptId,
        conversationId: currentTurn.conversationId,
      }
    : pendingInlineOptimizeTurn
      ? {
          ...pendingInlineOptimizeTurn,
          conversationId: useStore.getState().currentConversationId,
        }
      : null;
  // 中止标记(2026-10-24 自查):本次被中止的回合窗口**保留**(迟到提案
  // 仍需归位到它),但要打上 aborted 标记 —— 「启动失败」路径据此知道
  // 别把它当待作废窗口(中止与新回合接管可能同时发生:⏹ 之后用户又发了
  // 一条消息,currentTurn 已属新回合,靠「currentTurn 为空」反推会误伤)。
  if (currentTurn) {
    markTurnWindowAborted(currentTurn.turnId);
  }
  currentTurn = null;
  pendingDesktopTurn = false;
  pendingInlineOptimizeTurn = null;
  dropUntilNextTurnStart = true;
  pendingToolCallIds = new Set();
  pendingToolCallMeta = new Map();
  pendingReasoning.clear(); // round-115: see setTurnContext comment
  llmCallCount = 0;
  lastAssistantFinishReason = null;
  rustMsgIdToStoreId.clear();
  desktopTurnOwnedStoreIds.clear();
  // 外部回合登记(IM / remote)刻意**不清**(2026-10-25 fix round 1,
  // review Minor 3):它们是别的 surface 的在途回合,⏹ 只中止桌面回合;
  // 盲删会让它们的余下事件被判 stale。生命周期由各自的 finish、同会话
  // 新 commit 替换与页面重载负责;live 登记不按年龄或条数淘汰。
  // Task 9b:stopAgent 后全清 pending 标记(与 rustMsgIdToStoreId 同语义)。
  clearPendingUserCommits();
  dispatchInlineOptimizeTurnAborted(abortedInline);
}

/**
 * 中止通知分发(2026-10-22 review F4-3):把「本回合被用户中止」告诉配置
 * 优化状态机。abort 路径有两条,都要走这里:
 *   - conv id 非空 → clearTurnContext 内部分发;
 *   - pre-conversation 窗口(conv id 尚为空,没有会话上下文要清)→
 *     stopAgent 直接调 notifyInlineOptimizeTurnAborted。
 * 少一条的后果:inline 回合的 analyzing 相位永远挂着(按钮永久禁用)、
 * outcome="failed" 被当成「端点不可用」告知用户。
 */
export function notifyInlineOptimizeTurnAborted(): void {
  const aborted = currentTurn?.inlineOptimizeAgent
    ? {
        agentId: currentTurn.inlineOptimizeAgent,
        attemptId: currentTurn.inlineOptimizeAttemptId,
        conversationId: currentTurn.conversationId,
      }
    : pendingInlineOptimizeTurn
      ? {
          ...pendingInlineOptimizeTurn,
          conversationId: useStore.getState().currentConversationId,
        }
      : null;
  pendingInlineOptimizeTurn = null;
  dispatchInlineOptimizeTurnAborted(aborted);
}

/** 中止通知的实际分发(动态 import 同其它分发点:防 test setup 静态
 *  求值环)。 */
function dispatchInlineOptimizeTurnAborted(aborted: {
  agentId: string;
  attemptId?: string;
  conversationId: string;
} | null): void {
  if (!aborted?.attemptId) return;
  void import("./configOptimize")
    .then((m) =>
      m.noteInlineOptimizeTurnAborted(aborted.agentId, {
        attemptId: aborted.attemptId!,
        conversationId: aborted.conversationId,
      }),
    )
    .catch(() => {});
}

/**
 * 释放本回合的 turn 上下文,回到「自然态」(currentTurn null + drop 闸门
 * **不**置位)—— 与 clearTurnContext 的 lockdown 语义相反。唯一调用方:
 * runAgent 的 host_turn_skipped 撤回分支(2026-09-07 review round-5 I-2)。
 * host 回合在 Rust 注册点被 IM 在途回合让位拒绝,从未真正开始;但它
 * 入口的 setTurnContext 已把 listener 置成 active-turn 态,不释放的话
 * 同 conv 的在途 IM 回合事件会以 active-turn 态穿过滤网 —— 推理累积 /
 * tool-call meta / chat_finished 的 assistant-turn 审计全部落进桌面
 * chatSessionId 的 JSONL(自然态设计刻意不为 IM 回合记这些)。
 *
 * 不能用 clearTurnContext:它置位 dropUntilNextTurnStart,会把在途 IM
 * 回合的后续事件全部丢掉(桌面镜像中途黑屏,违反 spec §0-4)。
 *
 * rustMsgIdToStoreId 刻意保留:setTurnContext 已清过一轮,IM 回合此后
 * 重建的映射若再清,后续 delta 会重复开气泡。
 *
 * 2026-10-25 fix round 1(review Important #1):外部(IM / remote)回合的
 * 登记**不随 setTurnContext 删除**,所以撤回这里也无需恢复 —— 在途 IM
 * 回合的余下 delta / tool / finish 仍按它自己的 `turnId` 归属,不会被
 * 判 stale。只清本回合自己的归属集合(它从未真正开始,没有卡片要收)。
 */
export function releaseTurnContext(conversationId: string): void {
  // 回合从未真正开始 → 废弃它登记的回合窗口(2026-10-24 review 阻塞项):
  // 窗口还在的话,同会话后续的 IM / 聊天提案会被误判成「那次 inline
  // 回合的产物」→ 吞进设置页、从 Chat 消失(违反 I2)。
  // 按回合身份精确作废(阻塞项 2):只作废**本回合**的窗口 —— 同毫秒
  // 里起的另一次 inline 回合的窗口不受影响。
  if (currentTurn) {
    abandonFailedTurnWindow(currentTurn.turnId);
    if (recoveryTicket()?.turn_id === currentTurn.turnId) clearRecoveryTicket();
  }
  currentTurn = null;
  pendingDesktopTurn = false;
  // 建会话前的临时槽同样释放(回合从未真正开始)。
  pendingInlineOptimizeTurn = null;
  dropUntilNextTurnStart = false;
  pendingToolCallIds = new Set();
  pendingToolCallMeta = new Map();
  pendingReasoning.clear();
  llmCallCount = 0;
  lastAssistantFinishReason = null;
  desktopTurnOwnedStoreIds.clear();
  // 只清本 conv 的 pending 标记(host 回合从未真正提交,标记不残留);
  // 其他 conv 的标记是别处的桌面在途回合,不能陪葬。
  clearPendingUserCommits(conversationId);
}

/** 当前回合 conversationId 的只读出口(2026-09-19 任务队列):
 *  queueMutations 据此做「只受理桌面当前回合」校验。 */
/** 仅返回成功认领的恢复回合，未核验的 sessionStorage 票据不具备停止归属。 */
export function getRecoveredDesktopTurn() {
  if (!currentTurn?.recovered) return null;
  const { sessionId, conversationId, turnId } = currentTurn;
  return { sessionId, conversationId, turnId };
}

export function getCurrentTurnConversationId(): string | null {
  return currentTurn?.conversationId ?? null;
}

/** mutation 事件历史上豁免普通归属闸；只读汇报必须另按当前回合身份收口。
 *  新 wire 只拦本回合 turn_id，无 id 旧 wire 与同 conv 当前回合一致也拦。 */
function isMutationFromReadOnlyCurrentTurn(evt: {
  conversation_id?: string;
  turn_id?: string;
}): boolean {
  if (!currentTurn?.readOnly || evt.conversation_id !== currentTurn.conversationId) return false;
  return !evt.turn_id || evt.turn_id === currentTurn.turnId;
}

function rejectReadOnlyMutation(kind: string, evt: {
  conversation_id?: string;
  turn_id?: string;
}): boolean {
  if (!isMutationFromReadOnlyCurrentTurn(evt)) return false;
  // 只记事件类型，不记录任务、日程或提示正文。
  console.error(`[llm] read-only report mutation rejected: ${kind}`);
  return true;
}

/**
 * 当前回合的 inline 优化 agent id 的只读出口(2026-10-22 review S2-4)。
 *
 * stopAgent 的「已取消」横幅据此决定要不要打 `hiddenInChat` —— inline
 * 回合(设置页「优化配置」)的横幅不该落在 Chat 面板上。stopAgent 在
 * `clearTurnContext()` **之前**推横幅,此刻读到的就是被中止的那个回合。
 *
 * 2026-10-22 review F4-3:回合还在建会话窗口里时 currentTurn 尚为空 ——
 * 这时读建会话前登记的临时槽(pre-conversation 分支的横幅据此打标)。
 */
export function getCurrentInlineOptimizeAgent(): string | null {
  return currentTurn?.inlineOptimizeAgent ?? pendingInlineOptimizeTurn?.agentId ?? null;
}

// ─── 事件身份 → 回合作用域(2026-10-25,PR #131 Task 3)──────────────────
//
// 背景:一个页面里可能**同时**有多个回合在跑 —— 桌面当前回合、IM / peer /
// remote 的镜像回合、设置页 inline 分析回合的重载前残留。仅按
// `currentTurn` + 会话 id 过滤做不到「谁的 finish 收谁的状态」:
//   - 旧 inline 回合的迟到 chat_finished 会把在途 IM / 桌面回合的
//     streaming、running 工具、消息映射一起清掉;
//   - 重载后 `currentTurn` / 回合窗口都已丢失,但事件自己带着
//     `inline_optimize_attempt_id`,那是**权威**的 inline 判据。
//
// 因此把「身份解析」做成每个事件一次:事件自带 id 优先,内存记录只作
// 旧 wire 的兼容兜底;消息映射按回合作用域隔离,finish 只清自己的。

/** 一个回合的消息映射作用域(`rust message_id → store message id`)。 */
// 全局收尾代际独立于单个scope；重叠外部回合不能再次收桌面刚结束的代际。
let globalFinishGeneration = 0;
let lastSettledGlobalGeneration = -1;

interface MessageScope {
  identity?: TurnIdentity;
  globalFinishGeneration?: number;
  messages: Map<string, string>;
  /** 该回合的消息是否隐藏(历史 inline 回合只在设置页可见)。 */
  hidden: boolean;
  conversationId: string;
  /**
   * 本回合**自己创建**的 store 消息 id(2026-10-25 fix round 1)。
   *
   * 工具清扫只认这一批:共享映射(`current-desktop` 与无身份旧事件共用)
   * 里可能混进别的来源写下的 id,直接拿 `messages.values()` 清扫会误伤
   * 不属于本回合的卡片(review Minor 1)。无身份旧事件没有「自己的回合」,
   * 因此该字段缺省。
   */
  ownedIds?: Set<string>;
}

type EventOwnership =
  /** 本页当前桌面回合(含它自己无 id 的旧 wire 事件)。 */
  | { kind: "current-desktop"; scope: MessageScope }
  /** 已登记的 IM / remote 活动回合(带身份 user commit 建立)。 */
  | { kind: "external"; scope: MessageScope; turnId: string }
  /** 历史 inline 回合(事件自带 attempt id,重载后仍然有效)。 */
  | { kind: "inline"; scope: MessageScope; attemptId: string }
  /** 无任何身份信息 = 旧 wire,走旧路径(共享映射 + 旧收尾语义)。 */
  | { kind: "legacy"; scope: MessageScope }
  /** 带身份,但不属于任何在册回合 = 旧回合的迟到事件。 */
  | { kind: "stale" };

/**
 * 已登记的活动外部回合(conversationId + turnId → 它自己的映射)。
 *
 * 登记来源只有**带身份的 user commit**(`turn_origin` 非 desktop);
 * 新commit仅替换current holder，旧scope保留到真实完成。判据是「非桌面身份」——
 * Rust 把 `ChannelKind::Remote` 也归为 `im`,按非桌面统一处理。
 *
 * 生命周期由自己的 finish 或Rust精确lease终态快照确认。live回合不得仅因
 * 年龄或条数被淘汰:那会把合法后续事件误判成 stale,并留下永久 running
 * 卡片。桌面回合介入与会话切换同样不删登记。
 */
const appliedTurnSequences = new Map<string, number>();
const knownTurnIdentities = new Map<string, TurnIdentity>();
// holder事实用registry全局事件序号比较，不能让另一runtime的旧true倒退归属。
let lifecycleEpoch: string | null = null;
const observedHolders = new Map<string, { epoch: string; sequence: number; runtime: string | null }>();
// 部分recover的false只否定该runtime，不能把全局watermark当成其它holder的否定。
const rejectedHolderSequences = new Map<string, { epoch: string; sequence: number }>();
function rejectHolder(identity: TurnIdentity, sequence: number): void {
  const rejected = rejectedHolderSequences.get(identity.runtime_turn_id);
  if (!rejected || rejected.epoch !== identity.process_epoch || sequence > rejected.sequence) {
    rejectedHolderSequences.set(identity.runtime_turn_id, { epoch: identity.process_epoch, sequence });
  }
  const previous = observedHolders.get(identity.conversation_id);
  if (previous?.epoch === identity.process_epoch && previous.runtime === identity.runtime_turn_id && previous.sequence <= sequence) {
    // 保留旧positive自身的序号：未列出的B较早commit仍有资格补足未知holder。
    observedHolders.set(identity.conversation_id, { ...previous, runtime: null });
  }
}
function holderRejectedThrough(identity: TurnIdentity, sequence: number): boolean {
  const rejected = rejectedHolderSequences.get(identity.runtime_turn_id);
  return rejected?.epoch === identity.process_epoch && rejected.sequence >= sequence;
}
function observeHolderEvent(identity: TurnIdentity, seq: number, holder: boolean): boolean {
  if (!holder) { rejectHolder(identity, seq); return false; }
  if (holderRejectedThrough(identity, seq)) return false;
  const previous = observedHolders.get(identity.conversation_id);
  if (!previous || previous.epoch !== identity.process_epoch || seq > previous.sequence) {
    observedHolders.set(identity.conversation_id, { epoch: identity.process_epoch, sequence: seq, runtime: identity.runtime_turn_id });
  }
  return observedHolders.get(identity.conversation_id)?.runtime === identity.runtime_turn_id;
}
function observeSnapshotHolders(turns: TurnSnapshot[], epoch: string, watermark: number, complete = false): void {
  lifecycleEpoch = epoch;
  for (const turn of turns) {
    if (!turn.current_holder && (!complete || knownTurnIdentities.has(turn.identity.runtime_turn_id))) rejectHolder(turn.identity, watermark);
  }
  // 完整registry可含其它窗口的turn；只维护本listener在追踪的conversation，
  // 但在这些conversation中选holder时仍查完整rows（B可尚未被listener看到）。
  const conversations = new Set(complete
    ? [...knownTurnIdentities.values()].map((identity) => identity.conversation_id)
    : turns.map((turn) => turn.identity.conversation_id));
  for (const conversation of conversations) {
    const previous = observedHolders.get(conversation);
    if (previous?.epoch === epoch && previous.sequence > watermark) continue;
    const holder = turns.find((turn) => turn.identity.conversation_id === conversation && turn.current_holder && !holderRejectedThrough(turn.identity, watermark));
    // 只有完整metadata快照的“没有holder”才是conversation级事实。
    // attach/recover只含请求的runtime，false A绝不否定未返回的B。
    if (!holder && !complete) continue;
    observedHolders.set(conversation, { epoch, sequence: watermark, runtime: holder?.identity.runtime_turn_id ?? null });
  }
}

const terminalRuntimeTurns = new Set<string>();
function markRuntimeTerminal(runtime: string): void {
  terminalRuntimeTurns.add(runtime);
  while (terminalRuntimeTurns.size > 128) {
    const oldest = terminalRuntimeTurns.values().next().value!;
    terminalRuntimeTurns.delete(oldest);
    appliedTurnSequences.delete(oldest);
    rejectedHolderSequences.delete(oldest);
  }
}

const externalHolders = new Map<string, string>();
const externalTurns = new Map<
  string,
  { turnId: string; scope: MessageScope }
>();

/**
 * 在途 inline 回合的消息映射(attemptId → scope)。
 *
 * 与 external 分开的原因:inline 产物必须 `hiddenInChat` 且**不得**写
 * 当前回合的审计累加器 / 队列;而它与当前回合可能同会话,
 * 不能靠会话过滤区分。键用事件自带的 attempt id,重载后照样归位。
 * 在途 scope 不按年龄或条数淘汰;自己的 finish 与页面重载才是回收边界。
 */
const inlineScopes = new Map<string, MessageScope>();
/** 已完成 inline 的有限 tombstone:阻止迟到回合事件重建 scope。 */
const completedInlineAttempts = new Set<string>();
const COMPLETED_INLINE_ATTEMPT_LIMIT = 64;

/**
 * 当前桌面回合自己创建的 store 消息 id(2026-10-25 fix round 1)。
 *
 * 与共享映射分开:共享映射里还混着无身份旧事件写下的 id(见
 * `legacyScope`),工具清扫只该收本回合自己的卡片。
 */
const desktopTurnOwnedStoreIds = new Set<string>();

/** 当前桌面回合与无身份旧事件共用的作用域(既有共享映射,见文件头)。 */
function currentDesktopScope(): MessageScope {
  return {
    globalFinishGeneration,
    messages: rustMsgIdToStoreId,
    hidden: !!(currentTurn?.inlineOptimizeAgent || currentTurn?.inlineOptimizeAttemptId),
    conversationId: currentTurn?.conversationId ?? "",
    ownedIds: desktopTurnOwnedStoreIds,
  };
}

/**
 * 无身份旧事件的作用域(同为共享映射;display 不隐藏)。
 *
 * 刻意不给 `ownedIds`:这类事件没有可归属的回合,永远不进任何回合的
 * 工具清扫(review Minor 1)。
 */
function legacyScope(conversationId: string): MessageScope {
  return { messages: rustMsgIdToStoreId, hidden: false, conversationId, globalFinishGeneration };
}

function newInlineScope(conversationId: string): MessageScope {
  return {
    messages: new Map(),
    hidden: true,
    conversationId,
    ownedIds: new Set(),
  };
}

/** 在途 inline 回合的作用域(按 attemptId 一格;始终隐藏)。 */
function inlineScope(attemptId: string, conversationId: string): MessageScope {
  const existing = inlineScopes.get(attemptId);
  if (existing) return existing;
  const scope = newInlineScope(conversationId);
  inlineScopes.set(attemptId, scope);
  return scope;
}

/** 完成标记有界且按完成顺序淘汰;不删除任何仍在途的 scope。 */
function markInlineAttemptCompleted(attemptId: string): void {
  inlineTurnActivity.delete(attemptId);
  completedInlineAttempts.delete(attemptId);
  completedInlineAttempts.add(attemptId);
  while (completedInlineAttempts.size > COMPLETED_INLINE_ATTEMPT_LIMIT) {
    const oldest = completedInlineAttempts.values().next();
    if (oldest.done) break;
    completedInlineAttempts.delete(oldest.value);
  }
}

/** 登记(或替换)同会话的活动外部回合。 */
function registerExternalTurn(conversationId: string, turnId: string, claimHolder = true): void {
  if (!currentTurn && !pendingDesktopTurn && globalFinishGeneration <= lastSettledGlobalGeneration) globalFinishGeneration++;
  const previous = externalTurns.get(`${conversationId}:${turnId}`);
  if (previous) return;
  if (claimHolder) externalHolders.set(conversationId, turnId);
  externalTurns.set(`${conversationId}:${turnId}`, {
    turnId,
    scope: {
      globalFinishGeneration,
      messages: new Map(),
      hidden: false,
      conversationId,
      ownedIds: new Set(),
    },
  });
}

/** 该回合自己的 finish 到了 ⇒ 摘掉登记(旧轮不再干扰后续 legacy 判定)。 */
function releaseExternalTurn(conversationId: string, turnId: string): void {
  const current = externalTurns.get(`${conversationId}:${turnId}`);
  if (current && current.turnId === turnId) externalTurns.delete(`${conversationId}:${turnId}`);
  if (externalHolders.get(conversationId) === turnId) externalHolders.delete(conversationId);
}

/** 全局是否存在已识别活动回合;legacy finish 不得抢其中任何回合的全局状态。 */
function hasIdentifiedActiveTurn(): boolean {
  return pendingDesktopTurn || currentTurn !== null || externalTurns.size > 0 || inlineScopes.size > 0;
}

/**
 * 本回合的 finish 是否拥有全局收尾权(streaming 关灯 /
 * 队列 settle)?
 *
 * `llmStreaming` 的**持有者**是桌面/可见回合(`runAgent` 在回合入口置位;
 * IM / peer 镜像回合从不置位它)。因此生命周期只有一条规则:
 *   - `current-desktop` 自己的 finish 一定关灯(它才是持有者)—— 不会
 *     因为同会话还有更新的 IM 回合而「永不收」(review Important #2);
 *   - 外部回合**不持有**标志:只有当前没有桌面回合时才顺手关灯(自然态
 *     旧行为),存在桌面回合时不得提前收;
 *   - 无身份旧 wire 沿用旧语义(它在 `hasIdentifiedActiveTurn` 之后才
 *     走到这里,说明全局没有已识别活动回合了)。
 *
 * 没有 finish 的孤儿外部登记会保留到页面重载;⏹(stopAgent)只中止桌面
 * 回合,不代替外部 finish。孤儿仍是 `hasIdentifiedActiveTurn` 的输入,
 * 因此旧 wire finish 会持续被抑制,避免误收可能仍在跑的外部回合。
 */
function ownsGlobalTurnState(ownership: EventOwnership): boolean {
  if (ownership.kind === "stale" || (ownership.scope.globalFinishGeneration ?? globalFinishGeneration) <= lastSettledGlobalGeneration) return false;
  switch (ownership.kind) {
    case "current-desktop":
      return true;
    case "legacy":
      return true;
    case "external":
      // 桌面回合仍在跑(含建会话 await 窗口)⇒ 它才是 streaming 的持有者。
      return currentTurn === null && !pendingDesktopTurn && externalHolders.get(ownership.scope.conversationId) === ownership.turnId;
    default:
      // inline(历史):只收自己的设置页相位,绝不碰全局状态。
      return false;
  }
}

/** 记录一条由作用域创建的消息 id(映射 + 本回合归属)。 */
function rememberScopeMessage(
  scope: MessageScope,
  rustMessageId: string,
  storeId: string,
): void {
  scope.messages.set(rustMessageId, storeId);
  if (scope.identity) useStore.getState().updateMessage(storeId, { turnIdentity: scope.identity, rustMessageId, lastEventSeq: appliedTurnSequences.get(scope.identity.runtime_turn_id) });
  scope.ownedIds?.add(storeId);
}

/**
 * 带身份的外部回合提交 ⇒ 建立 / 替换活动回合登记。
 *
 * 只看 user commit:回合边界由它定义(与 `setTurnContext` 同义);其它
 * 事件缺登记时按 stale 处理 —— 绝不用时间戳猜归属。
 */
function registerExternalTurnFromCommit(evt: {
  kind?: string;
  conversation_id?: string;
  turn_id?: string;
  turn_origin?: string;
}): void {
  if (evt.kind !== "user_message_committed") return;
  const turnId = typeof evt.turn_id === "string" ? evt.turn_id : "";
  const origin = typeof evt.turn_origin === "string" ? evt.turn_origin : "";
  const conversationId =
    typeof evt.conversation_id === "string" ? evt.conversation_id : "";
  if (!turnId || !origin || origin === "desktop" || !conversationId) return;
  // 本页自己的桌面回合提交(极端时序下 origin 被标错)不登记成外部回合。
  if (currentTurn?.turnId === turnId) return;
  registerExternalTurn(conversationId, turnId, (evt as { current_holder?: boolean }).current_holder !== false);
}

/** 事件的身份归属。顺序即优先级:inline 身份 > 回合身份 > 无身份兼容。 */
function resolveEventOwnership(evt: {
  kind: string;
  conversation_id?: string;
  turn_id?: string;
  turn_origin?: string;
  inline_optimize_attempt_id?: string;
}): EventOwnership {
  const conversationId =
    typeof evt.conversation_id === "string" ? evt.conversation_id : "";
  const inlineId =
    typeof evt.inline_optimize_attempt_id === "string"
      ? evt.inline_optimize_attempt_id
      : "";
  const turnId = typeof evt.turn_id === "string" ? evt.turn_id : "";
  const sameCurrentConv =
    !!currentTurn && currentTurn.conversationId === conversationId;

  // 1. 事件自带的 inline attempt 是权威判据(重载后仍然有效)。
  if (inlineId) {
    if (sameCurrentConv && currentTurn?.inlineOptimizeAttemptId === inlineId) {
      currentTurn.identifiedOnWire = true;
      return { kind: "current-desktop", scope: currentDesktopScope() };
    }
    if (completedInlineAttempts.has(inlineId)) {
      // 完成后的回合事件已是陈旧尾巴;非回合类提案仍可归位设置页,
      // 但只拿临时隐藏 scope,不重新登记一个已完成的 active scope。
      if (isTurnScopedEvent(evt.kind)) return { kind: "stale" };
      return {
        kind: "inline",
        scope: newInlineScope(conversationId),
        attemptId: inlineId,
      };
    }
    return {
      kind: "inline",
      scope: inlineScope(inlineId, conversationId),
      attemptId: inlineId,
    };
  }
  // 2. 回合身份:只认本页当前桌面回合与已登记外部回合。
  if (turnId) {
    if (sameCurrentConv && currentTurn?.turnId === turnId) {
      currentTurn.identifiedOnWire = true;
      return { kind: "current-desktop", scope: currentDesktopScope() };
    }
    const external = externalTurns.get(`${conversationId}:${turnId}`);
    if (external && external.turnId === turnId) {
      return { kind: "external", scope: external.scope, turnId };
    }
    // 带身份却不属于任何在册回合 = 旧回合的迟到事件。
    // reload只经精确owner/session/turn恢复协议登记；无恢复依据的旧尾巴
    // 保持fail-closed，不按时间窗或相同正文重新认领。
    return { kind: "stale" };
  }
  // 显式外部来源缺少身份时 fail-closed，不借当前桌面上下文认领。
  if (evt.turn_origin && evt.turn_origin !== "desktop") return { kind: "stale" };
  // 3. 无身份旧 wire:本页当前回合在途时归它(既有行为)。一旦本回合已
  // 自识别,混入的无 id finish 只能走 legacy 资格闸,不得反向认领它。
  if (
    sameCurrentConv &&
    !(evt.kind === "chat_finished" && currentTurn?.identifiedOnWire)
  ) {
    return { kind: "current-desktop", scope: currentDesktopScope() };
  }
  return { kind: "legacy", scope: legacyScope(conversationId) };
}

/** 受回合身份约束的事件种类(其余事件——授权卡 / 提案 / queue / task——
 *  不受归属闸影响,保持原有豁免语义)。 */
function isTurnScopedEvent(kind: string): boolean {
  switch (kind) {
    case "user_message_committed":
    case "text_delta":
    case "reasoning_delta":
    case "tool_call_started":
    case "tool_call_output_delta":
    case "tool_call_completed":
    case "assistant_finished":
    case "codex_turn_phase":
    case "chat_finished":
      return true;
    default:
      return false;
  }
}

/** 2026-10-22(配置优化内联进设置页):listener 侧 push 消息的统一
 *  入口 —— 隐藏性由**事件自己的回合作用域**决定(2026-10-25):历史
 *  inline 回合恒隐藏,桌面 inline 回合按 `currentTurn` 判定,外部 / 旧
 *  wire 回合可见。不再只看 `currentTurn`。 */
function pushTurnMessage(
  store: ReturnType<typeof useStore.getState>,
  payload: Parameters<ReturnType<typeof useStore.getState>["pushMessage"]>[0],
  scope: MessageScope,
): string {
  return store.pushMessage({ ...payload, ...(scope.identity ? { turnIdentity: scope.identity } : {}), ...(scope.hidden ? { hiddenInChat: true } : {}) });
}

// Per-turn accumulators, reset on each setTurnContext.
let pendingToolCallIds: Set<string> = new Set();
// Per-turn map of toolCallId → {name, args}. We need this on tool_call_completed
// to emit the matching tool-call-decided audit event (the audit eval replays
// tool-call-decided against the current policy/safety gates; without the
// captured name + args the replay has nothing to decide on).
let pendingToolCallMeta: Map<
  string,
  { name: string; args: Record<string, unknown> }
> = new Map();
// round-114 (P1-7): per-turn accumulator for reasoning text by
// `messageId`. It stores chunks as arrays so streaming reasoning_delta
// does O(1) append work; the full per-message strings are joined once
// at chat_finished before writing the single assistant-turn audit event.
let pendingReasoning = new ReasoningAccumulator();

// Per-turn counter for `assistant_finished` events. Each one is the LLM loop
// finishing one DeepSeek API call (with either stop / tool_calls / length /
// aborted / error). A single user turn can fire many (one per tool iteration).
// Included in the assistant-turn audit event so the judge can see how many
// model calls the loop made — useful for "why did this turn take so long" /
// "did the model hit MAX_TOOL_STEPS" reasoning.
let llmCallCount: number = 0;
// Last finish_reason seen across all assistant_finished events in this turn.
// "stop" / "tool_calls" are the normal ones; "length" / "aborted" / "error"
// are the signal that the LLM didn't actually return a clean response.
let lastAssistantFinishReason: string | null = null;

// Idempotency guard: per CLAUDE.md "every `listen()` site must be idempotent".
// Tauri's listen() is async; double-mount in dev (or future StrictMode re-enable)
// would otherwise register two listeners for the "llm" channel and double-apply
// every text_delta / reasoning_delta / audit event. The first call installs
// the handler and caches the unlisten fn; subsequent calls return the same
// cached unlisten fn without registering again. The caller is expected to
// invoke unlisten() exactly once per register().
let llmListenUnlisten: UnlistenFn | null = null;
let llmListenPromise: Promise<UnlistenFn> | null = null;

let listenerEpoch = 0;
export function cancelPendingLlmListenerInstall(): void {
  if (llmListenPromise && !llmListenUnlisten) { listenerEpoch++; llmListenPromise = null; }
}

// ─── 恢复缓冲硬预算(2026-11-12,内存泄漏修复 Task 2)────────────────
//
// installLlmListener 恢复期间把 ALL 事件缓冲在 listener 闭包内,恢复结束后
// 按序重放。旧实现重放后从不清理数组,listener 生命周期内强引用全部原始
// payload(内存泄漏)。现规则:
//   - 条数 + UTF-8 wire 字节双硬预算;计费用
//     TextEncoder.encode(JSON.stringify(payload)).byteLength,只留标量,
//     不保留序列化结果;
//   - 正常 drain / attach 拒绝 / handle 失败 / 会话失效 / dispose 都必须
//     把数组与标量记账清零;
//   - 超限事件**不入队也不丢**:同一 listen 回调内作废旧 recovery epoch
//     (挂起的 attach/recover 异步结果不得再应用)、置 restoring=false、
//     已缓冲事件按序 live 处理、当前事件 live 处理。后续事件自然 live,
//     存储不再增长。
// listener 仍是 payload 的唯一属主;下面的 test-only 出口只读标量、只改
// 预算覆盖,不持有任何 payload 引用。

/** 恢复缓冲的条数硬预算。 */
const RECOVERY_BUFFER_MAX_EVENTS = 1024;
/** 恢复缓冲的 UTF-8 wire 字节硬预算(8 MiB)。 */
const RECOVERY_BUFFER_MAX_BYTES = 8 * 1024 * 1024;

/** 按 UTF-8 计费单条 payload 的 wire 字节;序列化失败按 0 计费。 */
function recoveryWireBytes(payload: unknown): number {
  try {
    const json = JSON.stringify(payload);
    return json ? new TextEncoder().encode(json).byteLength : 0;
  } catch {
    // 畸形 payload(如 throwing getter)无法序列化 → 按 0 计费,drain 时
    // 按条 try/catch 丢弃,不阻断其余事件。
    return 0;
  }
}

/** 当前安装 listener 的恢复缓冲标量统计源(test-only 出口用)。 */
interface RecoveryBufferStatsSource {
  count(): number;
  bytes(): number;
  overflows(): number;
}
let recoveryBufferStatsRef: RecoveryBufferStatsSource | null = null;
/** test-only 预算覆盖;null = 生产默认(1024 条 / 8 MiB)。 */
let recoveryBufferBudgetOverride: { count?: number; bytes?: number } | null = null;

/**
 * Test-only:覆盖恢复缓冲预算(仅条数 / 字节标量)。
 * Production code MUST NOT call this.
 * @internal
 */
export function __setRecoveryBufferBudgetForTests(
  budget: { count?: number; bytes?: number } | null,
): void {
  recoveryBufferBudgetOverride = budget;
}

/**
 * Test-only:读取当前安装 listener 的恢复缓冲标量统计。
 * 未安装或已 reset 时返回 null;绝不暴露任何 payload。
 * Production code MUST NOT call this.
 * @internal
 */
export function __getRecoveryBufferStatsForTests(): {
  count: number;
  bytes: number;
  overflows: number;
} | null {
  if (!recoveryBufferStatsRef) return null;
  return {
    count: recoveryBufferStatsRef.count(),
    bytes: recoveryBufferStatsRef.bytes(),
    overflows: recoveryBufferStatsRef.overflows(),
  };
}

export async function registerLlmEventListener(): Promise<UnlistenFn> {
  if (llmListenUnlisten) return llmListenUnlisten;
  // Round-96 (2026-07-09): activate the previously-dead promise cache
  // to close a parallel-call race. Two concurrent register() calls
  // before either resolves both pass the synchronous unlisten-cache
  // guard (it's null) and would each install their own listener —
  // double-registering the "llm" channel. By caching the in-flight
  // Promise itself, the second concurrent call awaits and returns
  // the SAME Promise as the first, sharing one install. Pre-fix
  // this branch was dead code (llmListenPromise declared + checked
  // + reset but never assigned); the only test covering it was
  // it.skip with the comment "branch 133 true 是死代码". Lock:
  // src/lib/__tests__/llmEventListener.test.ts::"并发调用仅安装
  // 一次监听(分支合并 lock)".
  if (llmListenPromise) return llmListenPromise;
  const epoch = listenerEpoch;
  llmListenPromise = (async () => {
    const raw = await installLlmListener(epoch);
    if (epoch !== listenerEpoch) { raw(); return () => {}; }
    // Wrap the raw unlisten so calling it clears the cache: a test (or
    // component unmount) that unlistens + re-registers gets a fresh
    // listener the next time. Without this, the second register returns
    // the stale unlisten and never installs a new handler.
    const wrapped: UnlistenFn = () => {
      if (llmListenUnlisten === wrapped) {
        listenerEpoch++;
        llmListenUnlisten = null;
      }
      raw();
    };
    llmListenUnlisten = wrapped;
    // Once settled, the promise cache is no longer needed — subsequent
    // calls hit the synchronous unlisten cache above. Cleared here (not
    // in unlisten) so a parallel-call that joined late still gets the
    // resolved value.
    llmListenPromise = null;
    return wrapped;
  })();
  return llmListenPromise;
}

/**
 * Test-only reset hook. The idempotency guard in `registerLlmEventListener`
 * caches the unlisten fn module-globally so a real second-mount in
 * production doesn't double-register. In tests that means a failed
 * assertion (which never reaches `unlisten()`) leaves the cache
 * populated, and the next test's `register` call returns the cached
 * unlisten without re-invoking `listen()` — so the test shim's
 * `capturedHandler` stays null and `sendLlmEvent` throws.
 *
 * Tests should call this in `beforeEach` (after `setup.ts`'s
 * `listenMock.mockReset`) so each test gets a clean install.
 * Production code MUST NOT call this.
 * @internal
 */
export function __resetLlmListenerForTests(): void {
  listenerEpoch++;
  reconcilingTurns = false;
  llmListenUnlisten = null;
  // Round-97 (2026-07-09): clear the in-flight install Promise too.
  // The round-96 fix activated `llmListenPromise` as a real cache for
  // the parallel-call race (between 132 and 146 in this file). The
  // test reset hook at this function is the only thing keeping
  // llmListenUnlisten empty between tests; without also clearing
  // llmListenPromise, a test that errors mid-install would leave a
  // stale Promise in the cache that the NEXT test's register()
  // would silently await (and return the wrong unlisten, because
  // the cached Promise resolves to the pre-reset wrapped fn).
  // Lock: tests added at llmEventListener.test.ts around line
  // 1622 ("reset hook clears the parallel-call promise cache")
  // assert this invariant.
  llmListenPromise = null;
  appliedTurnSequences.clear();
  knownTurnIdentities.clear();
  observedHolders.clear();
  rejectedHolderSequences.clear();
  lifecycleEpoch = null;
  terminalRuntimeTurns.clear();
  __resetModelRejectionFallbackForTests();
  clearRecoveryTicket();
  // 恢复缓冲(2026-11-12 Task 2):测试间清空统计引用与预算覆盖,不残留
  // 上一用例的小预算(否则下一用例按 1 条预算提前 overflow)。
  recoveryBufferStatsRef = null;
  recoveryBufferBudgetOverride = null;
  // Reset the per-turn accumulators + turn state so a previous test's
  // currentTurn / dropUntilNextTurnStart flag doesn't leak into the
  // next. The previous test's `clearTurnContext` flips
  // `dropUntilNextTurnStart = true`; without resetting here the next
  // test's events would be silently dropped by the conversation_id
  // guard at the top of installLlmListener.
  globalFinishGeneration = 0;
  lastSettledGlobalGeneration = -1;
  currentTurn = null;
  pendingDesktopTurn = false;
  pendingInlineOptimizeTurn = null;
  turnWindows.length = 0;
  inlineTurnActivity.clear();
  // 回合作用域(2026-10-25,PR #131 Task 3):外部回合登记与历史 inline
  // 映射都按「本页回合」语义,测试间必须清空 —— 否则上一用例的回合身份
  // 会让下一用例的事件被判 external / inline。
  externalTurns.clear();
  externalHolders.clear();
  inlineScopes.clear();
  completedInlineAttempts.clear();
  desktopTurnOwnedStoreIds.clear();
  dropUntilNextTurnStart = false;
  pendingToolCallIds = new Set();
  pendingToolCallMeta = new Map();
  pendingReasoning.clear(); // round-115: see setTurnContext comment
  llmCallCount = 0;
  lastAssistantFinishReason = null;
  rustMsgIdToStoreId.clear();
  pendingUserCommits.clear(); // Task 9b:测试间不串 pending 标记
}

/**
 * Test-only: force the listener's per-event `currentTurn` to a known
 * value WITHOUT going through the store's `currentConversationId`. E2E
 * specs use this to drive the listener with a hardcoded conv_id
 * (e.g. "c_e2e") that doesn't match the random id returned by the
 * shim's `llm_new_conversation`. Without this, the per-event
 * conversation_id filter at the top of `installLlmListener` drops
 * every synthetic event the spec emits.
 *
 * Production code MUST NOT call this — `runAgent` sets currentTurn
 * via `setTurnContext` at the top of every turn. This is purely a
 * back door for e2e tests to bridge the gap between the shim's
 * random `c_<ts>_<rand>` ids and the spec's hardcoded conv_id.
 * @internal
 */
export function __setTestTurnContext(
  sessionId: string,
  conversationId: string,
): void {
  const startMs = Date.now();
  // 回合身份(2026-10-24 review 阻塞项 2):与 setTurnContext 同款 —— 每个
  // 回合窗口都有独立身份,作废/标记按它精确命中。
  const turnId = createTurnId();
  pendingDesktopTurn = false;
  currentTurn = { sessionId, conversationId, startMs, turnId };
  // 回合窗口同样登记(与 setTurnContext 同款)—— e2e 里驱动的提案事件
  // 靠它归属到这一次回合(普通回合 → 聊天入口)。
  recordTurnWindow({
    conversationId,
    startMs,
    turnId,
    inlineAgent: null,
    attemptId: null,
  });
  // 与 setTurnContext 同款:桌面回合不与同会话外部回合互斥(2026-10-25
  // fix round 1,Important #1)—— 归属按 turnId 分流,登记不因桌面回合介入
  // 而消失。
  dropUntilNextTurnStart = false;
  rustMsgIdToStoreId.clear();
  desktopTurnOwnedStoreIds.clear();
  pendingUserCommits.clear(); // Task 9b:见 setTurnContext 注释
  pendingToolCallIds = new Set();
  pendingToolCallMeta = new Map();
  pendingReasoning.clear(); // round-115: see setTurnContext comment
  llmCallCount = 0;
  lastAssistantFinishReason = null;
}

function restoreScopeSnapshot(turn: TurnSnapshot, allowHolder: boolean): void {
  const identity = turn.identity;
  if (!identity.turn_id) return;
  knownTurnIdentities.set(identity.runtime_turn_id, identity);
  appliedTurnSequences.set(identity.runtime_turn_id, turn.watermark);
  const store = useStore.getState();
  const visible = identity.conversation_id === store.currentConversationId && (!identity.chat_session_id || identity.chat_session_id === store.chatSessionId);
  const ticket = recoveryTicket();
  const modelRejectionFallback = !identity.inline_optimize_attempt_id
    && identity.turn_id === ticket?.turn_id && identity.owner_view_id === ticket?.owner_view_id;
  const mapping = visible ? restoreTurnDisplay(turn, { modelRejectionFallback }) : new Map<string, string>();
  let scope: MessageScope;
  if (allowHolder && turn.current_holder && observedHolders.get(identity.conversation_id)?.runtime === identity.runtime_turn_id && turn.live && !turn.ui_finished && identity.owner_view_id === recoveryTicket()?.owner_view_id && identity.turn_id === recoveryTicket()?.turn_id) {
    saveRecoveryTicket({ conversation_id: identity.conversation_id, chat_session_id: identity.chat_session_id!, owner_view_id: identity.owner_view_id!, turn_id: identity.turn_id, process_epoch: identity.process_epoch, runtime_turn_id: identity.runtime_turn_id, inline_optimize_attempt_id: identity.inline_optimize_attempt_id ?? undefined });
    globalFinishGeneration++;
    currentTurn = { recovered: true, sessionId: identity.chat_session_id!, conversationId: identity.conversation_id, startMs: Date.now(), turnId: identity.turn_id, inlineOptimizeAttemptId: identity.inline_optimize_attempt_id ?? undefined, identifiedOnWire: true };
    pendingDesktopTurn = false;
    dropUntilNextTurnStart = false;
    rustMsgIdToStoreId.clear();
    desktopTurnOwnedStoreIds.clear();
    scope = currentDesktopScope();
    store.setLLMStreaming(true);
  } else if (identity.inline_optimize_attempt_id) {
    scope = inlineScope(identity.inline_optimize_attempt_id, identity.conversation_id);
  } else {
    registerExternalTurn(identity.conversation_id, identity.turn_id, turn.current_holder && observedHolders.get(identity.conversation_id)?.runtime === identity.runtime_turn_id);
    scope = externalTurns.get(`${identity.conversation_id}:${identity.turn_id}`)!.scope;
    // 历史desktop恢复只有显示权，不能领取当前全局代际。
    if (identity.turn_origin === "desktop" || !turn.current_holder) scope.globalFinishGeneration = -1;
  }
  scope.identity = identity;
  for (const [rustId, storeId] of mapping) rememberScopeMessage(scope, rustId, storeId);
  if (!turn.live || turn.ui_finished) {
    const failed = turn.display_events.some(
      (event) => event.kind === "chat_finished" && !!(event.error || event.finish_reason === "error"),
    );
    const succeeded =
      !failed &&
      turn.display_events.some(
        (event) =>
          event.kind === "chat_finished" &&
          isDesktopSucceededFinish(event.error, event.finish_reason),
      );
    finishRecoveredScope(identity, scope, failed, succeeded);
  }
}

/** 快照认领的桌面上下文可被后来的真实holder事实降级；旧工具scope仍保留。 */
function demoteRecoveredDesktop(): void {
  if (!currentTurn?.recovered) return;
  const old = currentTurn;
  const identity = [...knownTurnIdentities.values()].find((identity) => identity.turn_id === old.turnId && identity.conversation_id === old.conversationId);
  const scope: MessageScope = { ...currentDesktopScope(), identity, globalFinishGeneration: -1, messages: new Map(rustMsgIdToStoreId), ownedIds: new Set(desktopTurnOwnedStoreIds) };
  if (old.inlineOptimizeAttemptId) inlineScopes.set(old.inlineOptimizeAttemptId, scope);
  else externalTurns.set(`${old.conversationId}:${old.turnId}`, { turnId: old.turnId, scope });
  currentTurn = null;
  rustMsgIdToStoreId.clear(); desktopTurnOwnedStoreIds.clear();
  withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
}

function isDesktopSucceededFinish(
  error?: string | null,
  finishReason?: string | null,
): boolean {
  return !(error || finishReason === "error" || finishReason === "aborted");
}

function clearDesktopRetryStateOnSuccess(): void {
  const store = useStore.getState();
  store.setLastSentText(null);
  setLastSentImages(null);
  store.clearRetryActions();
}

function inferAnchoredMessagesOutcome(
  _messages: Array<Record<string, any>>,
  messagesTerminal?: string | null,
): { failed: boolean; succeeded: boolean } {
  if (messagesTerminal === "succeeded") return { failed: false, succeeded: true };
  if (messagesTerminal === "failed") return { failed: true, succeeded: false };
  return { failed: false, succeeded: false };
}

function finishRecoveredScope(
  identity: TurnIdentity,
  scope?: MessageScope,
  failed = false,
  succeeded = false,
): void {
  const store = useStore.getState();
  if (scope?.ownedIds) store.markPendingToolCallsStopped([...scope.ownedIds]);
  if (identity.inline_optimize_attempt_id) {
    inlineScopes.delete(identity.inline_optimize_attempt_id);
    markInlineAttemptCompleted(identity.inline_optimize_attempt_id);
    void import("./configOptimize").then((module) => module.noteInlineOptimizeTurnFinishedByAttempt(identity.inline_optimize_attempt_id!, failed, identity.conversation_id)).catch(() => {});
  }
  const ticket = recoveryTicket();
  const isCurrentDesktopTurn =
    !identity.inline_optimize_attempt_id &&
    identity.conversation_id === store.currentConversationId &&
    (!identity.chat_session_id || identity.chat_session_id === store.chatSessionId) &&
    ((currentTurn?.turnId === identity.turn_id &&
      currentTurn?.conversationId === identity.conversation_id) ||
      (ticket?.turn_id === identity.turn_id &&
        ticket?.owner_view_id === identity.owner_view_id &&
        ticket?.conversation_id === identity.conversation_id));
  if (succeeded && !failed && isCurrentDesktopTurn) {
    clearDesktopRetryStateOnSuccess();
  }
  if (identity.turn_id) releaseExternalTurn(identity.conversation_id, identity.turn_id);
  if (currentTurn?.turnId === identity.turn_id && ticket?.runtime_turn_id === identity.runtime_turn_id) {
    currentTurn = null;
    withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
  }
  markRuntimeTerminal(identity.runtime_turn_id);
  knownTurnIdentities.delete(identity.runtime_turn_id);
  if (![...knownTurnIdentities.values()].some((known) => known.conversation_id === identity.conversation_id) && currentTurn?.conversationId !== identity.conversation_id) observedHolders.delete(identity.conversation_id);
}

let reconcilingTurns = false;
async function reconcileTurnScopes(disposed: () => boolean): Promise<void> {
  if (reconcilingTurns || knownTurnIdentities.size === 0) return;
  reconcilingTurns = true;
  const known = [...knownTurnIdentities.values()];
  const session = useStore.getState().chatSessionId;
  try {
    const snapshot = await llmTurnLifecycleSnapshot();
    if (disposed() || !snapshot || useStore.getState().chatSessionId !== session) return;
    observeSnapshotHolders(snapshot.turns, snapshot.process_epoch, snapshot.watermark, true);
    for (const identity of known) {
      if (knownTurnIdentities.get(identity.runtime_turn_id) !== identity) continue;
      const live = snapshot.turns.find((turn) => turn.identity.runtime_turn_id === identity.runtime_turn_id && turn.identity.process_epoch === identity.process_epoch);
      if (live && !live.current_holder && currentTurn?.turnId === identity.turn_id) demoteRecoveredDesktop();
      if (live?.live && !live.ui_finished) continue;
      const recovered = await llmTurnRecover(identity);
      if (disposed() || useStore.getState().chatSessionId !== session || knownTurnIdentities.get(identity.runtime_turn_id) !== identity) return;
      // 终态投影先合并，再清scope；排队中的<=watermark尾巴不会重复追加。
      if (recovered?.turns?.length) { observeSnapshotHolders(recovered.turns, recovered.process_epoch, recovered.watermark); for (const turn of recovered.turns) restoreScopeSnapshot(turn, false); }
      else {
        const scope = identity.inline_optimize_attempt_id ? inlineScopes.get(identity.inline_optimize_attempt_id) : externalTurns.get(`${identity.conversation_id}:${identity.turn_id}`)?.scope ?? (currentTurn?.turnId === identity.turn_id ? currentDesktopScope() : undefined);
        const outcome = inferAnchoredMessagesOutcome(recovered?.messages ?? [], recovered?.messages_terminal);
        if (recovered?.messages?.length && identity.conversation_id === useStore.getState().currentConversationId && (!identity.chat_session_id || identity.chat_session_id === session)) restoreAnchoredMessages(identity, recovered.messages, recovered.watermark);
        finishRecoveredScope(identity, scope, outcome.failed, outcome.succeeded);
      }
    }
  } catch { /* 查询失败不是死亡证据，保留全部scope。 */ }
  finally { reconcilingTurns = false; }
}

async function installLlmListener(epoch: number): Promise<UnlistenFn> {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let disposed = false;
  const valid = () => !disposed && listenerEpoch === epoch;
  let restoring = recoveryTicket() !== null || useStore.getState().messages.some((message) => !!message.rustMessageId && !!message.turnIdentity?.runtime_turn_id);
  // 本地恢复 epoch:overflow 时自增,作废旧 attach/recover 异步结果
  // (它们的应用必须检查 epoch 未变,防回滚水位 / 复活状态 / 覆盖较新
  // holder 事实)。dispose / 全局 epoch 仍由 valid() 负责。
  let recoveryEpoch = 0;
  const countLimit = recoveryBufferBudgetOverride?.count ?? RECOVERY_BUFFER_MAX_EVENTS;
  const byteLimit = recoveryBufferBudgetOverride?.bytes ?? RECOVERY_BUFFER_MAX_BYTES;
  // listener 拥有的唯一 payload 缓冲;只留 count/bytes 标量记账。
  const buffered: any[] = [];
  let bufferedBytes = 0;
  let overflowCount = 0;
  let overflowToastShown = false;
  recoveryBufferStatsRef = {
    count: () => buffered.length,
    bytes: () => bufferedBytes,
    overflows: () => overflowCount,
  };
  const releaseBuffer = () => {
    buffered.length = 0;
    bufferedBytes = 0;
  };
  const handle = (evt: any) => {
    if (!valid()) return;
    if (evt.kind === "handoff_accepted") {
      const state = useStore.getState();
      if (currentTurn && evt.conversation_id === state.currentConversationId &&
          evt.conversation_id === currentTurn.conversationId &&
          evt.turn_id === currentTurn.turnId &&
          typeof evt.handoff_id === "string" && evt.handoff_id === state.pendingHandoffId) {
        state.setPendingHandoffSummary(null);
      }
      return;
    }
    const identity = evt.turn_identity as TurnIdentity | undefined;
    if (identity?.runtime_turn_id && typeof evt.event_seq === "number") {
      if (lifecycleEpoch && lifecycleEpoch !== identity.process_epoch) return;
      lifecycleEpoch ??= identity.process_epoch;
      if ((terminalRuntimeTurns.has(identity.runtime_turn_id) && isTurnScopedEvent(evt.kind)) || evt.event_seq <= (appliedTurnSequences.get(identity.runtime_turn_id) ?? 0)) return;
      appliedTurnSequences.set(identity.runtime_turn_id, evt.event_seq);
      knownTurnIdentities.set(identity.runtime_turn_id, identity);
      if (typeof evt.current_holder === "boolean") evt = { ...evt, current_holder: observeHolderEvent(identity, evt.event_seq, evt.current_holder) };
      if (currentTurn?.recovered && currentTurn.conversationId === identity.conversation_id && ((evt.current_holder === true && currentTurn.turnId !== identity.turn_id) || (evt.current_holder === false && currentTurn.turnId === identity.turn_id))) demoteRecoveredDesktop();
      evt = { ...evt, turn_id: evt.turn_id ?? identity.turn_id, turn_origin: evt.turn_origin ?? identity.turn_origin, inline_optimize_attempt_id: evt.inline_optimize_attempt_id ?? identity.inline_optimize_attempt_id };
      const ticket = recoveryTicket();
      if (ticket?.turn_id === identity.turn_id && ticket.owner_view_id === identity.owner_view_id) saveRecoveryTicket({ ...ticket, process_epoch: identity.process_epoch, runtime_turn_id: identity.runtime_turn_id });
    }
    const store = useStore.getState();

    // 新回合登记(2026-10-25,PR #131 Task 3):带身份的**外部** user commit
    // 是「这个会话开了一轮新的 IM / remote 回合」的直接证据 ——
    // 在会话闸门之前登记,新 commit 替换同会话旧轮。之后的 delta /
    // finish 靠它判归属(闸门对 user commit 本就豁免)。
    registerExternalTurnFromCommit(evt);

    // ─── 身份先于展示闸解析(2026-10-25 fix round 1,review Important #2)──
    // 已识别回合(当前桌面 / 已登记外部)的 `chat_finished` 即使不属于
    // 当前可见会话(用户切走了)或被 ⏹ 的 drop 闸拦住,也**必须**完成
    // 自己那回合的登记 / 工具 / streaming 收尾 —— 否则 UI 永久 streaming、
    // running 卡片永久转圈。展示闸只决定「上不上屏」,不决定「收不收尾」。
    if (evt.kind === "user_message_committed" && !evt.turn_id && !evt.inline_optimize_attempt_id && !currentTurn && !pendingDesktopTurn && globalFinishGeneration <= lastSettledGlobalGeneration) globalFinishGeneration++;
    const ownership = resolveEventOwnership(evt);
    if (ownership.kind !== "stale" && identity) {
      ownership.scope.identity = identity;
      const mapped = typeof evt.message_id === "string" ? ownership.scope.messages.get(evt.message_id) : undefined;
      if (mapped) store.updateMessage(mapped, { turnIdentity: identity, rustMessageId: evt.message_id, lastEventSeq: evt.event_seq });
      if (evt.kind === "user_message_committed") {
        const optimistic = store.messages.find((message) => message.role === "user" && !message.rustMessageId && message.turnIdentity?.turn_id === identity.turn_id && message.turnIdentity?.owner_view_id === identity.owner_view_id && message.turnIdentity?.chat_session_id === identity.chat_session_id);
        if (optimistic) rememberScopeMessage(ownership.scope, evt.message_id, optimistic.id);
        if (ownership.kind === "current-desktop") confirmChatThread(identity);
      }
    }
    const historicalInline = ownership.kind === "inline";
    const staleTurnEvent =
      ownership.kind === "stale" && isTurnScopedEvent(evt.kind);
    const recognizedTurn =
      ownership.kind === "current-desktop" || ownership.kind === "external";
    let displaySuppressed = false;
    // 历史inline仅在原conversation仍被查看时写messages；完成信号仍收自己的相位。
    if (historicalInline && evt.conversation_id !== store.currentConversationId && isTurnScopedEvent(evt.kind)) {
      if (evt.kind === "chat_finished") displaySuppressed = true;
      else return;
    }


    // Per-event conversation_id guard. Without this, late events from a
    // previous turn (e.g. a chat_finished that arrives 50ms after the user
    // clicked ⏹ and started a new turn on a different conversation) get
    // applied to the new turn's store state — see Fix #8 in the review
    // session. The audit events are also recorded under the WRONG
    // sessionId because they read currentTurn (which was just reset by the
    // new turn's setTurnContext). Skip the event if its conversation_id
    // doesn't match the current turn's. user_message_committed is exempt
    // because it's a confirmation of the user message we just sent, not
    // an LLM turn event.
    //
    // Three states matter for the filter:
    //   (a) initial / natural finish (currentTurn null and
    //       dropUntilNextTurnStart false) → allow events whose
    //       conversation_id matches the currently-viewed conversation
    //       (store.currentConversationId);store.currentConversationId
    //       为 "" 时(无活动会话:⏹ 后 stopAgent 清空 / 新对话 / 全新
    //       桌面)放行一切 —— 「当前查看会话」只在 id 非空时才有意义,
    //       ⏹ 后用户虽仍看着被中止会话的 transcript,但 store 里的
    //       活动会话 id 已清空。2026-08-23 review:此前自然态
    //       放行一切带 conversation_id 的事件,飞书镜像 turn(不经
    //       runAgent,无 currentTurn)里**其他会话**的 text_delta /
    //       tool_call_* / reasoning_delta 会 pushMessage 进当前查看
    //       会话并经 messagesPersist 落盘,造成真实数据污染 —— 当时
    //       只有 user_message_committed 有 conversation 过滤(见下方
    //       case 内),其余事件没有。跨会话数据在 Rust 侧 conversation
    //       不丢,UI 不回补是已记录的限制。
    //   (b) active turn (currentTurn != null) → only allow events whose
    //       conversation_id matches currentTurn.conversationId
    //   (c) post-stop (dropUntilNextTurnStart true) → drop all events.
    //       Otherwise a late text_delta 100ms after stopAgent would find
    //       no entry in rustMsgIdToStoreId (just cleared) and pushMessage
    //       a phantom new assistant message.
    //
    // tui_control_grant_requested 与 user_message_committed 一样豁免闸门:
    // 它是需要用户交互的授权弹窗,被闸门(turn 不匹配 / ⏹ 后 drop)静默
    // 丢弃会让 Rust 侧「已向用户请求授权」的 host marker 落空 —— LLM 等
    // 用户、用户看不到弹窗,两边死等(review P2-4, 2026-08-16)。
    // agent_config_edit_requested(P2-F1)同理豁免。
    // schedule_change_requested(v41, 2026-09-02)同理豁免:同为需要用户
    // 决策的授权卡片事件,被闸门丢弃会让 LLM 侧「已发起确认卡片」的
    // marker 落空。
    // agent_config_optimize_proposed / agent_config_optimize_confirmed
    // (2026-10-21 通用 Agent 配置优化)同理豁免:前者是建议卡(用户逐条
    // 勾选后才落盘),后者把建议卡翻「已生效」—— 被闸门丢弃会让建议卡
    // 不出现、或卡片永远停在「等待状态栏确认」;两者都不携带正文内容
    // (items 已双层脱敏),放行不会污染当前会话视图。
    // queue_mutation_requested(2026-09-19 任务队列)同理豁免:
    // create/dispatch/report 在回合进行中到达即落 store,被闸门丢弃会让
    // 派发/验收状态机停在 pending/running 永卡(spec B-1)。
    // task_mutation_requested(2026-10-04 task_list 受控写)同理豁免:
    // create 在回合进行中到达即落 store,被闸门丢弃会让工具侧
    // 「已提交,等待前端校验执行」的受理 marker 落空(工具返回成功,
    // 清单却没动静)。
    // user_message_committed 还额外承担解锁职责:⏹ 后到达的提交事件是
    // 「外部 surface(飞书)发起了新回合」的证据,据此解除 drop 闸门
    // (见下方 case 内注释,I4, 2026-08-22)。
    if (
      evt.kind !== "user_message_committed" &&
      evt.kind !== "tui_control_grant_requested" &&
      evt.kind !== "agent_config_edit_requested" &&
      evt.kind !== "agent_config_optimize_proposed" &&
      evt.kind !== "agent_config_optimize_confirmed" &&
      evt.kind !== "schedule_change_requested" &&
      evt.kind !== "queue_mutation_requested" &&
      evt.kind !== "task_mutation_requested" &&
      evt.conversation_id
    ) {
      const gated =
        dropUntilNextTurnStart ||
        (!!currentTurn && evt.conversation_id !== currentTurn.conversationId) ||
        (!currentTurn &&
          store.currentConversationId !== "" &&
          evt.conversation_id !== store.currentConversationId);
      if (gated && !historicalInline) {
        if (evt.kind === "chat_finished" && recognizedTurn) {
          // 不上屏,但仍走 chat_finished 的归属收尾(见上方注释)。
          displaySuppressed = true;
        } else {
          return;
        }
      }
      // 状态 (a) 自然态(currentTurn null、drop 闸门未置位 —— 飞书镜像
      // turn 的运行态):仅放行当前查看会话的事件;其他会话的
      // text_delta / tool_call_* / reasoning_delta 不上屏不落盘
      // (review 2026-08-23,跨会话污染修复)。豁免事件(上方三种)与
      // 无 conversation_id 的事件语义不变。
      // 2026-08-23 round-2:currentConversationId === "" 表示「无活动
      // 会话」(⏹ 后 / 新对话 / 全新桌面),此时没有可守护的「当前查看
      // 会话」,一律放行 —— 否则飞书镜像 turn 在这三种状态下对桌面
      // 完全不可见(I4 回归:stopAgent 置位闸门 ⟹ id 已清空,严格
      // 相等校验把飞书 turn 的所有事件全部丢掉)。
      // 已知残余(round-3 review,刻意取舍,不改行为):空 id 且绑定过
      // 多个 IM chat 时,非当前查看 chat 的 turn 事件仍会进当前视图
      // 并落盘 —— 这是 v2.1.0 全态放行的收窄残留(从「任何状态都
      // 污染」收窄到「仅空 id 时可能」),触发条件苛刻,接受。
    }

    // 2026-10-24:inline 回合的**活性心跳** —— TTL 兜底只该回收「回合
    // 真的没动静」的尝试(缺陷 3:纯墙钟 5 分钟会把「仍在跑但偏慢」的
    // 分析整条丢掉:相位被清、busy 闸解除、随后到达的提案被丢弃)。
    // 回合还在吐事件 → 续期 → 不回收。
    // 2026-10-25:事件自带 attempt id 时以它为准(重载前发起的回合),
    // 否则沿用「当前回合 + 同会话」的旧判定。stale 与已完成尝试不得
    // 重新写入活性表;完成后的合法迟到提案也不需要续期。
    if (!staleTurnEvent) {
      const eventInlineAttemptId =
        typeof evt.inline_optimize_attempt_id === "string"
          ? evt.inline_optimize_attempt_id
          : "";
      if (eventInlineAttemptId) {
        if (!completedInlineAttempts.has(eventInlineAttemptId)) {
          noteInlineTurnActivity(eventInlineAttemptId);
        }
      } else if (
        currentTurn?.inlineOptimizeAttemptId &&
        evt.conversation_id === currentTurn.conversationId
      ) {
        noteInlineTurnActivity(currentTurn.inlineOptimizeAttemptId);
      }
    }

    // ─── 回合身份归属(2026-10-25,PR #131 Task 3)───────────────────
    // 已在入口(展示闸之前)解析:`ownership` 用于区分「已识别回合」与
    // 「旧回合迟到」;stale 的回合类事件一律丢弃 —— 不清新回合的
    // streaming / 工具 / 映射 / 审计 / queue,也不往新气泡追加。
    if (staleTurnEvent) return;
    // 非回合类事件(授权卡 / 提案 / queue / task)不受归属闸约束,
    // 不用 scope;给一个占位作用域仅为类型完备。
    const scope: MessageScope =
      ownership.kind === "stale"
        ? legacyScope(evt.conversation_id ?? "")
        : ownership.scope;
    switch (evt.kind) {
      case "user_message_committed": {
        // I4(2026-08-22,飞书镜像回合可见性):stopAgent 置位的
        // dropUntilNextTurnStart 原本只由下一个桌面 turn 的
        // setTurnContext 解除 —— 但飞书发起的 turn 不经过 runAgent,
        // 其后续 text_delta / tool 事件会在闸门下被静默吞掉,违反
        // spec §0-4「飞书发起的 turn 在桌面聊天面板实时可见」。
        // 外部来源的 user_message_committed 是「新回合确实已开始」的
        // 直接证据:Rust 侧该事件在 turn 最开头同步发出(inbound.rs
        // 手动补发 / llm_commands.rs 步骤 2),且同一 Rust 进程到同一
        // WebView 监听器按 emit 序 FIFO 投递。因此不会复活已中止桌面
        // turn 的陈旧事件 —— 那些事件的 emit 时间早于 ⏹ 本身,FIFO 下
        // 必然先于任何更晚发出的飞书提交事件投递完毕并被本闸门丢弃;
        // 而 Rust 对已 abort 的 turn 不会重新发出提交事件(llm_chat
        // 步骤 2 每 turn 恰好一次)。解锁后进入「自然态」(currentTurn
        // null + flag false):事件放行,audit 记录由各 recordEvent 处
        // 的 if (currentTurn) 守卫自然跳过,不会写错 sessionId。
        // Task 9b(2026-08-22,飞书镜像对齐):该事件有两条来源路径 ——
        //   1. 桌面 llm_chat:runAgent 已乐观上屏并登记 pending 标记,
        //      这里消费标记即可,绝不能双重上屏。
        //   2. 渠道(飞书)镜像 turn(inbound.rs 手动补发):无乐观追加,
        //      补用户气泡 —— 但仅限当前正在查看的会话;别的会话的消息
        //      不污染当前视图(数据在 Rust 侧 conversation 不丢,UI 不
        //      回补是已记录的限制)。无活动会话(id 为 "")时不受此限,
        //      见下方校验注释。
        // 历史 inline 按自身身份落地:不消费新回合的 pending 标记、不受
        // 当前查看会话限制,也不能解开新回合的 drop 闸。
        if (
          !historicalInline &&
          consumePendingUserCommit(evt.conversation_id, evt.content, evt.turn_origin === "desktop" ? evt.turn_id : undefined)
        ) {
          break;
        }
        // 2026-08-23 round-2:无活动会话(currentConversationId === "",
        // 即 ⏹ 后 / 新对话 / 全新桌面)时放行任一会话的提交 —— 此前
        // 此处要求严格相等,而 ⏹ 后闸门置位 ⟹ id 已被 stopAgent 清空,
        // 提交事件的 conversation_id 恒非空,必然在此 break,下方
        // 解锁沦为死代码,飞书镜像 turn 对桌面完全不可见(I4 回归)。
        const viewedConvId = useStore.getState().currentConversationId;
        if (
          !historicalInline &&
          viewedConvId !== "" &&
          evt.conversation_id !== viewedConvId
        ) {
          break;
        }
        // 解锁位置(2026-08-23 review):此前 `dropUntilNextTurnStart =
        // false` 在 consume / conversation 校验之前无条件执行,一条
        // 陈旧或其他会话的 commit 也能在无合法新 turn 时解开闸门,
        // 后续事件随之放行。只有「确属当前查看会话(或无活动会话时
        // 任一会话)的新回合提交」才是有效解锁证据(桌面路径的
        // pending 消费 above 已 break,其闸门由 setTurnContext 负责
        // 解除,不依赖这里)。
        // 已知残余(round-3 review,记录不改):桌面 commit 在 invoke 后
        // 毫秒级发出,若 ⏹ 恰好落在「commit 已发出但未投递」窗口,
        // pending 标记已被 clearTurnContext 清掉,这条陈旧桌面 commit
        // 会被空 id 豁免当作外部提交 —— 解锁 + 重复用户气泡。v2.1.0
        // 同样存在该行为(解锁原本在 case 顶部无条件执行),窗口极窄、
        // 危害有界(abort 后 loop 不再产出),不为它再动闸门逻辑。
        if (!historicalInline && dropUntilNextTurnStart) {
          dropUntilNextTurnStart = false;
        }
        // store 现状:pushMessage 自己生成 id 并打 createdAt = 本机到达
        // 时刻,不接受外部 ts。刻意不消费 evt.ts —— 两条事件路径的 ts
        // 单位不一致(IM 镜像侧是秒级 timestamp(),桌面 llm_chat 侧是
        // 毫秒 timestamp_millis()),而 createdAt 的语义本来就是「气泡
        // 上屏时间」。
        const storeId = pushTurnMessage(
          store,
          {
            role: "user",
            content: evt.content,
          },
          scope,
        );
        // 登记桥映射,与 text_delta / tool_call_* 的关联语义对齐 ——
        // 2026-10-25:写进**本事件所属回合**的作用域,历史 inline 的
        // message_id 不会串进桌面 / IM 回合的气泡;同时记进本回合的
        // 归属集合(工具清扫只收这一批)。
        rememberScopeMessage(scope, evt.message_id, storeId);
        break;
      }

      case "text_delta": {
        // Rust sends snake_case: evt.message_id, evt.delta
        const mid: string = evt.message_id;
        const existingStoreId = scope.messages.get(mid);
        if (existingStoreId) {
          store.appendToMessage(existingStoreId, evt.delta);
        } else {
          const storeId = pushTurnMessage(
            store,
            {
              role: "assistant",
              content: evt.delta,
            },
            scope,
          );
          rememberScopeMessage(scope, mid, storeId);
        }
        break;
      }

      case "reasoning_delta": {
        const mid: string = evt.message_id;
        const storeId = scope.messages.get(mid);
        if (storeId) {
          store.appendReasoning(storeId, evt.delta);
        } else {
          const placeholderId = pushTurnMessage(
            store,
            {
              role: "assistant",
              content: "",
            },
            scope,
          );
          rememberScopeMessage(scope, mid, placeholderId);
          store.appendReasoning(placeholderId, evt.delta);
        }
        // round-114 (P1-7): reasoning chunks used to be written to
        // the audit JSONL *per delta* (~20 events/sec during a
        // thinking-mode turn → ~1200 IPC + spawn_blocking +
        // fsync-equivalent writes per minute). We now accumulate
        // the per-message reasoning text in module scope during
        // the turn and dump it ONCE at `chat_finished` as the
        // existing `assistant-turn` event's `reasoning` field.
        // The legacy `reasoning-chunk` events are still wired
        // into `AuditEvent` (kept in auditTypes.ts and Rust's
        // audit/io.rs's unknown-kind skip) so old audit JSONL
        // files still replay cleanly. New turns never emit
        // them — see `chat_finished` below.
        // 2026-10-25:只有**当前桌面回合**的推理才进审计累加器 —— 历史
        // inline / 外部回合的事件不得污染本回合的 assistant-turn 审计。
        if (ownership.kind === "current-desktop") {
          pendingReasoning.append(mid, evt.delta);
        }
        break;
      }

      case "tool_call_started": {
        const mid: string = evt.message_id;
        const storeId = scope.messages.get(mid);
        if (storeId) {
          store.setToolCall(storeId, {
            id: evt.tool_call_id,
            name: evt.name,
            args: evt.args,
            status: "running",
            startedAt: evt.ts,
          });
        } else {
          const placeholderId = pushTurnMessage(
            store,
            {
              role: "assistant",
              content: "",
            },
            scope,
          );
          rememberScopeMessage(scope, mid, placeholderId);
          store.setToolCall(placeholderId, {
            id: evt.tool_call_id,
            name: evt.name,
            args: evt.args,
            status: "running",
            startedAt: evt.ts,
          });
        }
        // Audit: track that this tool_call_id was part of the current
        // turn, so the assistant-turn event can include all ids. Also
        // cache the name + args so we can emit the matching
        // tool-call-decided event when tool_call_completed arrives.
        // 2026-10-25:只归当前桌面回合(历史 inline / 外部回合不写)。
        if (ownership.kind === "current-desktop") {
          pendingToolCallIds.add(evt.tool_call_id);
          pendingToolCallMeta.set(evt.tool_call_id, {
            name: evt.name,
            args: (evt.args ?? {}) as Record<string, unknown>,
          });
        }
        break;
      }

      case "tool_call_output_delta": {
        const storeId = scope.messages.get(evt.message_id);
        if (storeId && typeof evt.delta === "string" && evt.delta.length > 0) {
          store.appendToolCallOutput(storeId, evt.tool_call_id, evt.delta);
        }
        break;
      }

      case "tool_call_completed": {
        // 任务队列:观察本回合是否有成功的 terminal_write(dispatching
        // settle 的判定依据,B-2)。name 从 pendingToolCallMeta join。
        // 放在 case 顶部(而非 updateToolCall 之后):本 case 有 error /
        // done 两个 updateToolCall 分支与「已停止」提前 break,顶部
        // 放置覆盖全部出口。动态 import 防环,同下方 queueMutations 先例。
        // 2026-09-21(e2e Task 15 抓获):meta join 必须在 case 顶部同步
        // 求值 —— 本 case 尾部(tool-call-decided 审计后)会
        // `pendingToolCallMeta.delete(evt.tool_call_id)`,放进 .then 里
        // 现查必然落空(microtask 跑时条目已删),terminal_write 的
        // wroteOk 永远置不上,派发 settle 一律误判「没写进去」回滚。
        const queueToolName = pendingToolCallMeta.get(evt.tool_call_id)?.name ?? null;
        // 2026-10-25:历史 inline 回合不写任务队列的「本回合计账」——
        // 它不是派发回合,写进去会把真实派发的 settle 判据带偏。
        if (ownership.kind === "current-desktop") {
          const queueTurn = captureQueueTurnIdentity();
          void import("./handoffDispatch")
            .then((m) => m.noteQueueToolCall(queueToolName, !evt.error, queueTurn))
            .catch(() => {});
        }
        const mid: string = evt.message_id;
        const storeId = scope.messages.get(mid);
        if (!storeId) break;
        if (evt.error) {
          // Defense-in-depth: Rust emits the structured `ToolErrorInfo`
          // shape (`{ code, message, isPermanent }`), but tolerate the
          // bare-string form too so a future wire-shape drift doesn't
          // silently make `.tc-error-banner` stop rendering. Without this
          // normalization, a string error gives `evt.error.message ===
          // undefined` → tc.error = undefined → MessageItem's banner
          // condition `tc.status === "error" && tc.error` short-circuits
          // → tool card shows red dot but no message (screenshot
          // incident 2026-06-30, same root cause as the 4 chat.spec.ts
          // tests we just fixed).
          const errObj =
            typeof evt.error === "string"
              ? { message: evt.error, isPermanent: false }
              : evt.error;
          const errMeta = (evt.result?.metadata ?? {}) as Record<string, unknown>;
          store.updateToolCall(storeId, evt.tool_call_id, {
            status: "error",
            error: errObj.message,
            ...(evt.result?.output ? { output: evt.result.output } : {}),
            ...(typeof errMeta.exitCode === "number" ? { exitCode: errMeta.exitCode } : {}),
            finishedAt: evt.ts,
          });
          if (errObj.isPermanent && errObj.message) {
            // 2026-09-07(review round-1 F1):toast 也是用户可见面 ——
            // deny 的 `[policy:*]`/`[safety:*]` 前缀是 LLM 契约,与
            // tc-error-banner 同一套人话映射;非 deny 的永久错误
            // (Tavily key 无效等)原文上屏。
            // round-2 D1:`&& errObj.message` 守卫 —— 畸形 wire payload
            // (缺 message)下 friendlyToolErrorKey(undefined) 会抛
            // TypeError;无 message 也不发空 toast(与 banner 的
            // `tc.error` 短路条件同款防御)。
            const friendlyKey = friendlyToolErrorKey(errObj.message);
            toast.error(
              friendlyKey ? i18n.t(`chat:${friendlyKey}`) : errObj.message,
            );
          }
        } else {
          // Round-91 review fix (Frontend H4): stopAgent 标 stop-pending
          // tool calls 为 'error' 后,Rust chat loop 紧跟的
          // tool_call_completed 事件不能再盲目覆盖成 'done' —— 否则
          // user 在 ⏹ 按下后看到 tool card 闪 "已停止" → "完成" → "输出",
          // 违反 stop 语义。
          //
          // 检查 current status:如果已经是 'error' (从 markPendingToolCallsStopped
          // 走),跳过这个 patch(保留 'error' 状态)。
          const messages = useStore.getState().messages;
          const msg = messages.find((m) => m.id === storeId);
          const tc = msg?.toolCalls?.find((t) => t.id === evt.tool_call_id);
          if (tc?.status === "error") {
            // 已经被 user 主动 stop 标 error,后续 completed 不覆盖
            break;
          }
          const meta = (evt.result?.metadata ?? {}) as Record<string, unknown>;
          const finalOutput =
            (evt.result?.output || undefined) ?? tc?.output ?? evt.result?.output;
          const preservedTruncated =
            !evt.result?.output && tc?.outputTruncated === true;
          store.updateToolCall(storeId, evt.tool_call_id, {
            status: "done",
            output: finalOutput,
            redactions: evt.result?.redactions,
            exitCode: typeof meta.exitCode === "number" ? meta.exitCode : undefined,
            timedOut: meta.timedOut === true,
            outputTruncated: meta.truncated === true || preservedTruncated,
            hadRedactions: meta.hadRedactions === true,
            finishedAt: evt.ts,
          });
        }
        // Audit: record tool-call-completed. The audit trail is the
        // ground truth for the audit-eval anomaly heuristics
        // (network-without-redaction, env-without-redaction, etc.).
        // 2026-10-25:审计只归**当前桌面回合** —— 历史 inline / 外部
        // 回合的事件不得写进本回合的审计会话。
        if (ownership.kind === "current-desktop" && currentTurn) {
          const output = evt.result?.output ?? "";
          const redactions = (evt.result?.redactions ?? []) as Array<{
            category: string;
            count: number;
          }>;
          // Tool name + per-tool metadata are needed by tool-specific
          // anomaly rules in `auditEval.ts` (e.g. the Tavily
          // `tavily_with_large_output_and_no_redaction` rule gates on
          // `name === "tavily_*"` and reads `metadata.policyStage` /
          // `metadata.truncated`). The Rust side passes
          // `ToolResultPayload.metadata` through as `evt.result?.metadata`
          // — we forward it unchanged so the rule sees the same shape
          // the Rust tool wrote. `name` is looked up from the per-turn
          // `pendingToolCallMeta` (populated by `tool_call_started`),
          // matching the lookup already done below for `tool-call-decided`.
          const toolMeta = pendingToolCallMeta.get(evt.tool_call_id);
          // Same defense-in-depth as above — tolerate string-shaped errors
          // so the audit log records the actual message, not null.
          const errMsgForAudit =
            typeof evt.error === "string"
              ? evt.error
              : (evt.error?.message ?? null);
          const toolTouchedLocalAgy =
            (evt.result?.metadata as Record<string, unknown> | undefined)
              ?.localAgy === true;
          if (toolTouchedLocalAgy) {
            currentTurn.desktopOnlyLocalAgy = true;
          }
          recordEvent({
            kind: "tool-call-completed",
            ts: evt.ts ?? Date.now(),
            sessionId: currentTurn.sessionId,
            toolCallId: evt.tool_call_id,
            name: toolMeta?.name,
            status: evt.error ? "error" : "done",
            output: output.slice(0, 2000),
            outputLength: output.length,
            outputTruncated: output.length > 2000,
            redactions,
            metadata: (evt.result?.metadata ?? undefined) as
              | Record<string, unknown>
              | undefined,
            error: errMsgForAudit,
            ...(currentTurn.desktopOnlyLocalAgy
              ? { desktopOnlyLocalAgy: true }
              : {}),
          });
          // Audit: also emit tool-call-decided. The Rust side stamps a
          // structured `stage` on every ToolCallCompleted (see events.rs)
          // — "exec" on success, "policy" / "safety" for the 4-stage
          // pipeline denials, "timeout" / "exec" / "invalid_args" /
          // "not_found" for runtime failures. The audit-eval deterministic
          // replay needs to distinguish policy/safety denials (decision =
          // "deny", replay can re-derive) from runtime failures (decision =
          // "allow" for the gate, runtime fail is separate) — see
          // auditEval.ts::evaluateDeterministic. Using the structured
          // stage avoids the prefix-parsing that previously missed
          // "blocked by safety" entirely.
          const meta = pendingToolCallMeta.get(evt.tool_call_id);
          if (meta) {
            const errStr = errMsgForAudit ?? "";
            const rustStage = (evt.stage ?? "exec") as string;
            // Decision: deny ONLY when the gate actually denied (i.e. an
            // error is set AND the stage is one of the gate classifications
            // "policy" / "safety"). A successful whitelist allow stamps
            // `stage: "policy"` too (via `policy_stage_label` collapsing
            // Whitelist+Blacklist → "policy"), but with no error — the gate
            // let it through, so the audit must record `decision: "allow"`.
            // A timeout / exec / invalid_args / not_found is a runtime
            // failure (gate would have allowed); recording it as "deny"
            // would make the audit-eval replay show spurious drift.
            // Round-7 fix (2026-06-23): previously `isPolicyOrSafetyBlock`
            // fired on `stage` alone, so every legitimate whitelist allow
            // (e.g. `ls -la /tmp`) was recorded as `decision: "deny"` in
            // the JSONL — corrupting the audit log on every tool call.
            const isGateDenial =
              errStr !== "" &&
              (rustStage === "policy" || rustStage === "safety" || rustStage === "workspace_denied");
            const decision: "allow" | "deny" = isGateDenial ? "deny" : "allow";
            // Stage for the audit event: prefer the structured Rust stage
            // (cleaner for downstream consumers); fall back to "exec" for
            // any unknown value. The 2026-06-18 code review caught a bug
            // where both branches returned "exec" — `rustStage === "exec"
            // ? "exec" : "exec"` was a typo, which collapsed Rust's
            // `"trusted_read"` (content reads allowed under
            // `~/.kaya/`) to `"exec"` and broke the audit
            // judge's `reader-without-redaction` skip clause.
            // (historical note: the old code intended to map
            // timeout / invalid_args / not_found → "exec" since those
            // are runtime issues not policy decisions; the same is
            // true for trusted_read / trusted_download — the LLM is
            // just running an allowed read / download. Pass the
            // structured stage through. Round-57 (2026-06-28) added
            // "trusted_download" to the passthrough set; without it
            // the auditEval `reader-without-redaction` skip clause
            // silently never fired on legitimate curl downloads.)
            // 2026-08-13 code review: "aborted" must pass through too —
            // orphan completions (turn died before the tool ran) are
            // not gate decisions; auditEval skips replay on
            // `stage === "aborted"`, and collapsing it to "exec"
            // re-introduced spurious drift on every aborted turn.
            const stage = isGateDenial
              ? rustStage
              : rustStage === "exec" ||
                  rustStage === "workspace" ||
                  rustStage === "trusted_read" ||
                  rustStage === "trusted_download" ||
                  rustStage === "aborted"
                ? rustStage
                : "exec"; // timeout / invalid_args / not_found / target_not_found → "exec" for audit
            recordEvent({
              kind: "tool-call-decided",
              ts: evt.ts ?? Date.now(),
              sessionId: currentTurn.sessionId,
              toolCallId: evt.tool_call_id,
              name: meta.name,
              args: meta.args,
              decision,
              stage,
              reason: errStr || undefined,
              ...(currentTurn.desktopOnlyLocalAgy
                ? { desktopOnlyLocalAgy: true }
                : {}),
            });
            pendingToolCallMeta.delete(evt.tool_call_id);
          }
        }
        break;
      }

      case "codex_turn_phase": {
        if (ownership.kind !== "current-desktop" || ownership.scope.hidden || displaySuppressed) break;
        const phase = evt.phase;
        useStore.setState({
          codexTurnPhase: phase === "compacting" || phase === "retrying"
            ? { conversationId: evt.conversation_id, phase }
            : null,
        });
        break;
      }
      case "assistant_finished": {
        // Native emits this per model call. Codex can emit several display
        // segments per call. The text_delta branch owns the text and this
        // handler records the finish reason and count for audit.
        // 2026-10-25:计数只归当前桌面回合(历史 inline / 外部回合的
        // assistant_finished 不得混进本回合的 llmCallCount)。
        if (ownership.kind === "current-desktop") {
          llmCallCount += 1;
          lastAssistantFinishReason = evt.finish_reason ?? "stop";
        }
        break;
      }

      case "tui_control_grant_requested": {
        void handleControlGrantRequest({
          tab_id: evt.tab_id,
          agent_id: evt.agent_id,
          pid: evt.pid,
          conversation_id: evt.conversation_id,
          ...(evt.grant_id !== undefined ? { grant_id: evt.grant_id } : {}),
          ...(evt.device_id !== undefined ? { device_id: evt.device_id } : {}),
          ...(evt.device_name !== undefined ? { device_name: evt.device_name } : {}),
          ...(evt.generation !== undefined ? { generation: evt.generation } : {}),
          ...(evt.preview !== undefined ? { preview: evt.preview } : {}),
          ...(evt.grant_id && evt.device_id ? { grant_source: "desktop_llm" as const } : {}),
        }).catch((e) => {
          console.error("[control-grant] request handling failed", e);
        });
        if (!evt.device_id) {
          void import("./handoffDispatch")
            .then((m) => m.noteQueueGrantRequested(evt.tab_id))
            .catch(() => {});
        }
        break;
      }

      case "agent_config_edit_requested": {
        // P2-F1 (2026-08-17): agent_config 的 edit 命中未授权。向消息流
        // append 一张授权卡片(ConfigEditCard),用户点卡片按钮后经
        // agent_config_edit_respond 回写 Rust 授权表。
        // .catch 同 tui_control_grant_requested:失败 = 卡片没出现,
        // LLM 重试时会重发请求。
        void handleConfigEditRequest({
          conversation_id: evt.conversation_id,
          agent_id: evt.agent_id,
          path: evt.path,
          keys: evt.keys,
        }).catch((e) => {
          console.error("[config-edit-grant] request handling failed", e);
        });
        break;
      }

      case "agent_config_optimize_proposed": {
        // 新 wire 自带 inline 尝试身份,提案归属不依赖本页内存;旧事件
        // 才退回回合窗口。带 turn_id 但窗口未知时绝不按时间戳认领新回合。
        const inlineRoute: ProposalRoute | undefined = attributeProposalTurn(
          evt.conversation_id,
          evt.ts,
          evt.turn_origin,
          evt.turn_id,
          evt.inline_optimize_attempt_id,
        );
        void import("./configOptimize")
          .then((mod) =>
            mod.handleConfigOptimizeProposed(
              {
                conversation_id: evt.conversation_id,
                proposal_id: evt.proposal_id,
                agent_id: evt.agent_id,
                path: evt.path,
                items: evt.items,
                ts: evt.ts,
                turn_origin: evt.turn_origin,
                turn_id: evt.turn_id,
                inline_optimize_attempt_id: evt.inline_optimize_attempt_id,
              },
              inlineRoute,
            ),
          )
          .catch((e) => {
            console.error("[config-optimize] proposal handling failed", e);
          });
        break;
      }

      case "agent_config_optimize_confirmed": {
        // 2026-10-21(Phase 2):状态栏解析命中待生效确认 → 卡片翻「已生效」。
        void import("./configOptimize")
          .then((mod) =>
            mod.handleConfigOptimizeConfirmed({
              proposal_id: evt.proposal_id,
              dimensions: evt.dimensions,
            }),
          )
          .catch((e) => {
            console.error("[config-optimize] confirmation handling failed", e);
          });
        break;
      }

      case "schedule_change_requested": {
        if (rejectReadOnlyMutation(evt.kind, evt)) break;
        // v41 (2026-09-02): schedule_manage 的 mutation(add/remove/
        // set_enabled)需要用户确认。向消息流 append 一张授权卡片
        // (ScheduleChangeCard),批准后卡片 handler 直接调 store action
        // (schedules 真相源在前端,无 Rust 侧 respond 命令)。
        // .catch 同 tui_control_grant_requested:失败 = 卡片没出现,
        // LLM 重试时会重发请求。
        void handleScheduleChangeRequest({
          change_id: evt.change_id,
          conversation_id: evt.conversation_id,
          action: evt.action,
          schedule_id: evt.schedule_id,
          enabled: evt.enabled,
          prompt: evt.prompt,
          schedule_kind: evt.schedule_kind,
          interval_minutes: evt.interval_minutes,
          daily_time: evt.daily_time,
          max_runs: evt.max_runs,
        }).catch((e) => {
          console.error("[schedule-change] request handling failed", e);
        });
        break;
      }

      case "queue_mutation_requested": {
        if (rejectReadOnlyMutation(evt.kind, evt)) break;
        // 2026-09-19(任务队列;2026-09-21 跨 Agent ToDoList 重设计后
        // action = create/dispatch/report,新字段见 QueueMutationEvt):
        // task_queue 的 mutation 直接落 store(无授权卡)。动态 import 防
        // test/setup.ts 静态拉入导致的 mock 失效。
        void import("./queueMutations")
          .then((m) => m.handleQueueMutation(evt))
          .catch((e) => console.error("[queue] mutation handling failed", e));
        break;
      }

      case "task_mutation_requested": {
        if (rejectReadOnlyMutation(evt.kind, evt)) break;
        // 2026-10-04(task_list 受控写):task_list 的 create 直接落
        // store(无授权卡,校验在前端 taskMutations)。动态 import 同
        // queueMutations:防 test/setup.ts 静态拉入导致的 mock 失效。
        void import("./taskMutations")
          .then((m) => m.handleTaskMutation(evt))
          .catch((e) => console.error("[tasks] mutation handling failed", e));
        break;
      }

      case "chat_finished": {
        // ── 归属闸(2026-10-25,PR #131 Task 3;fix round 1 收口)──────
        //   - 历史 inline(事件自带 attempt id):只收自己的工具 / 映射、
        //     隐藏 warning / error 与设置页相位;绝不走全局收尾
        //     (streaming / 审计 / queue)。
        //   - 无 id 旧 finish:仅在「不存在已识别活动回合」时走旧路径 ——
        //     否则会误杀在途的 IM / 桌面回合(streaming 被清、running
        //     卡片被翻成「已停止」)。
        //   - current-desktop / external:完整收尾**自己的**回合(自己的
        //     running 卡片 + 自己的映射 + 自己的登记),无论这条 finish
        //     是否上屏(`displaySuppressed` 只关展示面)。全局状态
        //     (streaming / queue)只由**持有者**收 —— 桌面回合
        //     永远收,外部回合在桌面回合仍在跑时不提前收。
        // stale 已在入口按身份丢弃。
        if (ownership.kind === "legacy" && hasIdentifiedActiveTurn()) {
          break;
        }
        const ownsGlobalState = ownsGlobalTurnState(ownership);
        const desktopOwned = ownership.kind === "current-desktop";
        const externalTurnId =
          ownership.kind === "external" ? ownership.turnId : null;
        const historicalInlineAttemptId =
          ownership.kind === "inline" ? ownership.attemptId : null;

        // ① 自己的卡片 / 映射 / 登记:任何归属都只收自己的作用域。
        // 孤儿 tool card 修复(defense in depth):流中途报错 / idle_timeout /
        // abort 时,Rust 可能来不及为已 started 的工具补发
        // tool_call_completed(老版本 Rust 早退路径直接 finish)。turn 结束时
        // 仍停在 "running"/"pending" 的卡片必须翻成 error,否则用户看到
        // 「执行中…」永远转圈。与手动 ⏹ 同语义,直接复用
        // markPendingToolCallsStopped —— 正常结束的 turn 没有 running 卡片,
        // 这里是 no-op;手动 ⏹ 路径已经标过 error,这里也是 no-op(只翻
        // pending/running,不覆盖 done/error)。
        // 2026-10-25 fix round 1(review Minor 1):按**本回合自己创建的**
        // message id 限定(`scope.ownedIds`),共享映射里别的来源写下的
        // id 不得误伤;无身份的旧 wire 回合没有作用域可言,保持全量旧行为。
        store.markPendingToolCallsStopped(
          ownership.kind === "legacy" || !scope.ownedIds
            ? undefined
            : Array.from(scope.ownedIds),
        );
        // The Rust side emits chat_finished exactly once per assistant
        // turn (run_chat_loop returns immediately after). After this
        // event, no further text_delta / reasoning_delta / tool_call_*
        // events will arrive for any of this turn's messageIds, so
        // the per-turn message map entries are dead weight. Clearing
        // here keeps the maps bounded across a long session (each
        // entry ~50 bytes, but unbounded growth across thousands of
        // turns is a leak).
        //
        // BUT — we still need the values for the assistant-turn
        // audit lookup below (it scans messages whose id is in the
        // map's values). Snapshot BEFORE clearing so the lookup
        // doesn't return empty.
        const turnStoreIdsSnapshot = new Set(scope.messages.values());
        scope.messages.clear();
        scope.ownedIds?.clear();
        if (externalTurnId) {
          releaseExternalTurn(scope.conversationId, externalTurnId);
        }
        if (historicalInlineAttemptId) {
          inlineScopes.delete(historicalInlineAttemptId);
          markInlineAttemptCompleted(historicalInlineAttemptId);
        }

        if (historicalInline) {
          const attemptId =
            ownership.kind === "inline" ? ownership.attemptId : "";
          if (attemptId) {
            const failed = !!(evt.error || evt.finish_reason === "error");
            void import("./configOptimize")
              .then((m) =>
                m.noteInlineOptimizeTurnFinishedByAttempt(
                  attemptId,
                  failed,
                  evt.conversation_id,
                ),
              )
              .catch(() => {});
          }
        }

        // ② 全局状态(llmStreaming / 队列 settle):
        // 只有**持有**全局状态的回合才收 —— 桌面回合永远收(不会「永不收」),
        // 外部回合在桌面回合仍在跑时不提前收;历史 inline 从不碰。
        const queueTurn = captureQueueTurnIdentity();
        if (ownsGlobalState) {
          lastSettledGlobalGeneration = scope.globalFinishGeneration ?? globalFinishGeneration;
          store.setLLMStreaming(false);
        }

        // 队列 settle 是回合生命周期收尾,不是展示副作用:即使这条 finish
        // 被展示闸挡住,持有全局状态的回合仍必须完成它。
        // 动态 import 防 test setup 静态求值环;历史 inline 不持有全局状态。
        if (ownsGlobalState) {
          void import("./handoffDispatch")
            .then((m) => m.settleQueueTurn(queueTurn))
            .catch((e) => console.error("[queue] settle failed", e));
        } else if (ownership.kind === "external") {
          // 任何通过身份核验的有效 external finish 都是容量释放事实。
          // host 已进入 invoke 后 setTurnContext 会清 pendingDesktopTurn，
          // 不能只在 busy 预检窗口唤醒；非 owner 仍不得收 desktop streaming/queue。
          void import("./codingReports")
            .then((m) => m.resumeCodingReportsAfterTurn())
            .catch((e) => console.error("[coding-reports] finish resume failed", e));
        }

        // ③ 展示面:这条 finish 不属于当前可见会话(切走 / ⏹ 后)⇒
        // 生命周期已收尾,剩余横幅 / 审计等展示副作用仍受闸。
        if (displaySuppressed) break;

        // 2026-09-07(review round-3 G-1):守卫放行 finish_reason="error"
        // 的无详情事件 —— Rust 侧存在 chat_finished{finish_reason:"error",
        // error:None} 的发射点(agent.rs:2161,provider SSE FinishReason::
        // Error 空文本),旧守卫 `if (evt.error)` 会让这条 banner 分支静默
        // 跳过。⚠️ review round-4 I-6 核实:该 Rust 发射点当前是全仓
        // 零生产者的 vestigial 防御(rig 流错误走 Err(LlmError),
        // yunhou_chat 错误事件也走 Err,均带文本)—— 本分支是给未来
        // provider/上游变更留的保险,不是活路径;保留它因为守卫 + 三处
        // null-safe 的成本趋近于零,而漏掉时用户看到回合无声结束。
        // 下方三处 sentinel `.includes` 与 audit error 字段均已
        // null-safe;无 error 时走 default 分支的 noDetail 回落。
        if (evt.error || evt.finish_reason === "error") {
          // Round-138 review round-1:内置模式 provider 侧 /chat 401 走
          // chat_finished 事件(llm_chat invoke 在 spawn 后立即 resolve,
          // provider 错误永远不进 runAgent 的 .catch)。缓存命中的
          // access_token 被服务端作废后,10min TTL 内每次重试都命中同一
          // 个死 token(用户看到"请重新登录"但登录态其实完好)—— 事件
          // 路径这里补清缓存,下次重试走 /auth/refresh 拿新 token。
          //
          // ⚠️ 契约:匹配 yunhou_chat.rs `map_http_error(401)` 的中文
          // 字面量「登录已过期」—— 跨进程字符串契约,由
          // llmEventListener.test.ts 的「/chat 401 chat_finished 触发
          // auth_clear_chat_token_cache」测试锁定。Rust 侧文案改版该
          // 测试先红(行为静默失效前暴露)。
          // 2026-08-04 review:刷新器(/auth/refresh)在 turn 中途 401 时错误
          // 是英文 `entitlement: session expired, please log in again`
          // (chat_access_error_text),也要清缓存 + friendly 引导 —— 否则
          // 长工具循环中 token 过期显示裸英文红 banner。
          // 2026-10-25:历史 inline 回合只渲染文案,不做全局恢复动作
          // (清 token 缓存是当前聊天回合的重试自愈路径)。
          // AA5: Rust 凭据持有方已在 401 刷新失败或二次 401 时按被拒 token 执行 CAS 清理；
          // 前端迟到终态不再无条件调用 auth_clear_chat_token_cache，防止误清已换代的新有效凭据。
          // 2026-06-18: distinguish "model exhausted its budget" /
          // "stream stalled" from "actual error". The Rust side now
          // emits dedicated finish_reason values ("tool_limit",
          // "idle_timeout") so we can pick a clearer banner per case.
          // Round-73 (2026-07-06) added "handshake_timeout" — a
          // distinct case for "the provider's DNS / TCP / TLS
          // handshake stalled for 30s" vs "the stream went silent
          // mid-response" (idle_timeout) vs "the API actually
          // returned an error" (default). All are non-fatal from
          // the user's POV (they can re-prompt) but they want to
          // know WHICH happened — the previous "LLM 出错了: hit
          // MAX_TOOL_STEPS=12" was easy to miss under 14 tool cards.
          let bannerContent: string;
          let bannerKind: "warning" | "error";
          switch (evt.finish_reason) {
            case "tool_limit":
              // Round-117 Task 6: tool_limit is now exceptional
              // final-synthesis failure (the 12th no-tools request came
              // back empty), NOT normal "model exhausted its tool-call
              // budget". The wire string stays the same so existing
              // audit / alert logic doesn't drift; the banner copy
              // matches the new semantics. The previous "模型可能卡在
              // 反复尝试被 gate 拦下的命令" line was misleading under
              // the new flow — final synthesis is the LLM's actual
              // attempt to answer, and an empty return there means the
              // provider couldn't produce a text answer after the tool
              // phase ended, not that the model looped on a denied
              // command (that's covered by the SecondDenial
              // forced-final path, which still emits chat_finished
              // "stop" with normal assistant text).
              //
              // 2026-09-07(简单有效原则):三条 warning banner 不再拼
              // `— ${truncateForBanner(evt.error)}` —— Rust 内部英文错误
              // 句("final no-tools synthesis failed — …" / "no LLM event
              // for 30s — turn aborted …")是给模型/排查用的,用户无法
              // 据此行动,上屏纯噪音。完整 evt.error 仍写进下方 audit
              // JSONL error 事件(排查面不丢)。generic error 分支
              // (default)保留 truncateForBanner —— 那里错误本身就是
              // banner 唯一信息。
              // review round-1 F7:文案迁 i18n(chat:finishBanner.*),
              // 此前硬编码中文,en 用户也看到中文 banner。
              bannerContent = i18n.t(
                evt.error === CODEX_TOOL_BUDGET_EXHAUSTED
                  ? "chat:finishBanner.codexToolLimit"
                  : "chat:finishBanner.toolLimit",
              );
              bannerKind = "warning";
              break;
            case "idle_timeout":
              bannerContent = i18n.t("chat:finishBanner.idleTimeout");
              bannerKind = "warning";
              break;
            case "handshake_timeout":
              bannerContent = i18n.t("chat:finishBanner.handshakeTimeout");
              bannerKind = "warning";
              break;
            default:
              // review 修复:provider 错误文本可能含 ANSI / 多行 / 超长
              // 内容 —— 统一走 truncateForBanner(剥 ANSI + 截断),避免
              // 破坏 banner 布局。
              // 2026-09-07(review round-2 E2):最高频错误 banner 迁
              // i18n(chat:finishBanner.generic,{{error}} 插值保留细节,
              // F4 契约)—— 此前硬编码中文,en 用户也看到中文。
              // F-5:无 error 字段(或剥完 ANSI 为空)时回落 i18n noDetail。
              // Phase 3 Task 5(review I3):运行期凭据哨兵经
              // `LlmError::Api` 上抛(文本 "API error: <哨兵>")——
              // localizeChatError 剥前缀 + 本地化;非哨兵文本原样保留。
              bannerContent = i18n.t("chat:finishBanner.generic", {
                error:
                  localizeChatError(
                    truncateForBanner(evt.error, 200),
                    i18n.t,
                  ) || i18n.t("chat:finishBanner.noDetail"),
              });
              bannerKind = "error";
          }
          // Round-2026-08-04 review:内置模式 provider 侧 /chat 401(缓存命
          // 中的 access_token 被服务端作废)或刷新器 /auth/refresh 401(英文
          // `session expired` 文本)走 chat_finished 事件而非 invoke
          // rejection —— 上面已清缓存(重试自愈)。默认分支渲染裸
          // "LLM 出错了: API error: ..." 红 banner,无登录引导。
          // 与 runAgent 的 entitlement 映射对齐:渲染 friendly 文案 + 引导
          // 打开设置。文案里的「已清理缓存,重试或到设置重新登录」提示用户
          // 重试即可(缓存清后重试走 /auth/refresh 换新 token)。
          if (
            evt.error?.includes("登录已过期") ||
            evt.error?.includes("session expired")
          ) {
            // 2026-09-07(review round-2 E2):迁 i18n(zh 文案与原硬编码
            // 逐字节一致)。
            bannerContent = i18n.t("chat:finishBanner.loginExpired");
            bannerKind = "warning";
            // 历史 inline 回合不弹设置页(它不该把用户从当前上下文带走)。
            if (!historicalInline) {
              void import("./auth").then(({ useAuth }) => {
                useAuth.getState().setRequestSettingsOpen(true);
              });
            }
          } else {
            const entitlementMatch = evt.error?.match(/entitlement:\s*.+$/);
            if (entitlementMatch) {
              const reason = entitlementMatch[0].replace(/^entitlement:\s*/, "");
              bannerContent = entitlementFriendlyText(entitlementMatch[0]);
              bannerKind = "warning";
              if (!historicalInline) {
                void import("./auth").then(({ useAuth }) => {
                  void useAuth.getState().checkEntitlement().catch(() => {});
                  if (!reason.startsWith("session rotated")) {
                    useAuth.getState().setRequestSettingsOpen(true);
                  }
                });
              }
            }
          }
          // 2026-08-04 review:长工具循环中途 keychain Deny —— new_refreshing
          // provider 在 turn 中途(stream_chat 每轮现取 token)调
          // chat_access_token,用户 Deny → PlatformFailure → chat_finished
          // error 是 "API error: keychain get refresh (transient): …"。与
          // llm.ts invoke 路径的 transient 映射对齐:渲染友好文案,不是裸
          // "LLM 出错了: API error: keychain get refresh (transient): …OSStatus…"。
          // 不是登录问题:不清缓存(缓存无辜,是 keychain 读被拒)、不引导设置。
          if (evt.error?.includes("keychain get refresh (transient)")) {
            // W5(2026-08-25):文案平台化 —— Windows 的 Credential Manager
            // 无「系统弹窗允许」概念(见 platform.ts::keychainTransientText)。
            bannerContent = keychainTransientText();
            bannerKind = "warning";
          }
          // model picker(2026-09-28,需求文档 §3.3):显式选择的内置模型被
          // 服务端拒 —— sentinel 由 yunhou_chat.rs 在「选了 model 且 400/403」
          // 时打出(跨进程字符串契约,与「登录已过期」同款,测试锁定)。
          // 400 unknown_model(模型下线 / 目录缓存过期):静默清除本地选择、
          //   回退「跟随默认」、强制刷新目录一次(E4 限流下唯一允许绕过
          //   TTL/退避的路径);不打断当前对话 —— banner 是 warning 且挂
          //   「重试」(重试时已回退默认,直接恢复)。
          // 403 model_not_allowed(套餐降级 / 授权收回):同上 + 文案指引
          //   套餐升级入口(设置)。
          if (evt.error?.includes("builtin_model_rejected:")) {
            const notAllowed = evt.error.includes("model_not_allowed");
            // 2026-10-25:历史 inline 回合只渲染文案 —— 不清内置模型选择、
            // 不触发目录刷新(那是当前聊天回合的恢复动作,改了会连带影响
            // 用户正在用的模型)。
            if (!historicalInline) {
              const selectedModel = useStore.getState().builtinChatModel;
              if (selectedModel !== "") {
                const claim = claimModelRejectionFallback(identity, selectedModel);
                if (claim !== "none") {
                  store.setBuiltinChatModel("");
                  if (claim === "fresh") {
                    void import("./chatModels").then(({ useChatModels }) => {
                      void useChatModels.getState().refresh(true);
                    });
                  }
                }
              }
            }
            bannerContent = i18n.t(
              notAllowed
                ? "chat:finishBanner.modelNotAllowed"
                : "chat:finishBanner.modelUnknown",
            );
            bannerKind = "warning";
          }
          const codexCode = parseCodexRuntimeErrorCode(evt.error);
          if (codexCode) {
            bannerContent = formatCodexRuntimeError(codexCode, i18n.t);
            bannerKind = "error";
          }
          // 2026-09-14(上游拒绝自愈):502 rejected 终态 banner 带
          // 「开新会话」动作按钮(Message.action = "new_session",
          // MessageItem 渲染,点击走 newChatSession())—— 替代让用户
          // 自己敲 /new。Rust 侧到此已做过一次自动压缩重试(agent.rs
          // 压缩重试臂),仍失败才发这个终态。sentinel 用服务端诊断原文
          // "rejected by upstream"(map_http_error 的 detail 恒带,
          // 不受分类文案改版影响)。
          const isUpstreamRejected =
            bannerKind === "error" &&
            (evt.error?.includes("rejected by upstream") ?? false);
          // 2026-09-15(review round-5 M2):内容审核 / 额度不足两类终态
          // 不挂「开新会话」按钮 —— 开新会话对这两类无益,与分类文案
          // 自身的指引(调整内容 / 续费)矛盾。前缀与 yunhou_chat.rs
          // map_http_error_with_upstream 的分类文案一一对应(该处有
          // 逐类文案测试锁,改文案需两侧同步)。
          const rejectedNoNewSession =
            (evt.error?.includes("内容被上游审核拦截") ?? false) ||
            (evt.error?.includes("内置模型额度不足") ?? false);
          // 2026-10-03 设计修订(400 引导闭环):带图回合被上游 400 拒绝、
          // 且当前条目 vision="on"(用户显式声明了「支持看图」)时,错误
          // banner 追加设置引导 —— 声明很可能就是错的来源,引导用户把它
          // 改回「自动」或「不支持」。三个条件缺一不可:400(BYOK 上游
          // 400 文案两路形态:HttpError arm 的「上游返回错误 (400 …)」与
          // ProviderError arm Display 的「status code: 400 / status code
          // 400」,见 openai_compatible.rs map_rig_error —— 2026-10-04
          // range I1:只认 "(400" 会让 streaming 生产路径失配)、该回合
          // 带图(E51 图片暂存,与重试同一口径)、vision === "on"
          // (auto/off 时能力闸已尽责,无需引导)。只挂在 error banner 上
          // (warning 类终态文案已另行改写,不拼尾巴)。
          const errText400 = evt.error ?? "";
          const is400 =
            errText400.includes("(400") ||
            errText400.includes("status code: 400") ||
            errText400.includes("status code 400");
          if (
            bannerKind === "error" &&
            is400 &&
            (getLastSentImages()?.length ?? 0) > 0 &&
            (store.modelProfiles.find((p) => p.id === store.activeModelId)
              ?.vision ?? "auto") === "on"
          ) {
            bannerContent += i18n.t("chat:finishBanner.visionOnRejectedHint");
          }
          // E51(2026-09-18):除「上游拒绝」终态外,错误/超时 banner 挂
          // 「重试」动作 —— 数据源是 store.lastSentText(runAgent 入口暂存
          // 的用户原文;MessageItem.RetryAction 点击后重新 runAgent)。
          // 只在桌面回合(currentTurn 非空)挂:IM 渠道回合的错误 banner
          // 重试桌面暂存文本语义不通;暂存为空(reload 后 / 刚被成功回合
          // 清掉)不挂死按钮。「上游拒绝」维持 new_session 单动作
          // (审核/额度两类连 new_session 都不挂,重试同文同样必败)。
          const retryText =
            desktopOwned && currentTurn !== null ? store.lastSentText : null;
          // 图片快照只认本回合:重试时绝不借用后一回合的全局暂存。
          let retryImages =
            desktopOwned && currentTurn !== null ? getLastSentImages() : null;
          const retryHadImages = (retryImages?.length ?? 0) > 0;
          // 错误横幅的 retryImages 也是新增图片引用,挂载前过同一预算闸:
          // 凑不够缺口就不挂快照(保留 retryHadImages,后续重试按「图片已
          // 丢失」拒绝),不允许连续重试无限挂同图快照突破 32 MiB。
          if (retryImages?.length) {
            const verdict = enforceImageBudgetForAddition(retryImages);
            if (!verdict.ok) retryImages = null;
          }
          pushTurnMessage(
            store,
            {
              role: "system",
              content: bannerContent,
              kind: bannerKind,
              turnEventKey: "finish-error",
              ...(isUpstreamRejected && !rejectedNoNewSession
                ? { action: "new_session" as const }
                : !isUpstreamRejected && retryText !== null
                  ? {
                      // v2.3.3 review R1:原文快照钉进消息条目 —— RetryAction
                      // 优先读它,旧 banner 的「重试」不会重发更晚发送的文本。
                      // 图片同口径钉进条目(retryImages),缺快照时由
                      // retryHadImages 拒绝重试,绝不借用别回合的图片。
                      action: "retry" as const,
                      retryText,
                      ...(retryImages?.length ? { retryImages } : {}),
                      ...(retryHadImages ? { retryHadImages: true } : {}),
                    }
                  : {}),
            },
            scope,
          );
          // Audit: error event for this turn(只归当前桌面回合)。
          if (desktopOwned && currentTurn) {
            recordEvent({
              kind: "error",
              ts: evt.ts ?? Date.now(),
              sessionId: currentTurn.sessionId,
              // finish_reason=error 可无 error 字段(G-1,agent.rs:2161),
              // audit 落空串保持 schema 稳定;judge 按 context 区分。
              error: evt.error ?? "",
              context: `chat_finished:${evt.finish_reason ?? "unknown"}`,
            });
          }
        }
        // E51(2026-09-18):桌面回合成功收尾(非 error)→ 清掉重试暂存。
        // 「重试成功」场景也走这里 —— 暂存清空后,陈旧错误 banner 上的
        // 「重试」按钮自动消失(RetryAction 订阅 lastSentText),防误点
        // 重发旧文本。IM 镜像回合(currentTurn 为 null)不动桌面暂存;
        // error 收尾刻意不清(重试入口要活到下一次成功)。
        // 2026-10-04(perf D3):lastSentImages 一并清 —— base64 大图
        // (单张可达 ~5MB × 4)此前在成功收尾后仍被模块级暂存永久钉住
        // (直到下一次发送覆写);重试入口已随 lastSentText 关闭,暂存
        // 再无读者。图片落盘副本(tmp-images)不受影响。
        if (
          desktopOwned &&
          isDesktopSucceededFinish(evt.error, evt.finish_reason)
        ) {
          // C2 + AA2: 正常收尾与恢复收尾共用同一成功终态判定与幂等清理入口（排除 error 与 aborted）。
          clearDesktopRetryStateOnSuccess();
        }
        // Round-60 (2026-06-29): soft warnings from `self_report`.
        // The Rust chat loop detects "model said tavily_search but
        // didn't actually call it" (debug log s_8a6f2940/turn-3) and
        // attaches a user-actionable hint to `ChatFinished.warnings`.
        // Render the first one as a yellow banner so the user can
        // see the model wasn't actually searching. Additional warnings
        // (rare) are stacked as separate banners — keeps the message
        // stream linear and audit-log-friendly.
        //
        // We render these AFTER the error banner so an error
        // finish_reason still wins visibility (the user needs to know
        // the request failed first, then verify any partial output).
        const warnings = (evt.warnings ?? []) as string[];
        for (const [warningIndex, w] of warnings.entries()) {
          pushTurnMessage(
            store,
            {
              role: "system",
              content: `⚠️ ${w}`,
              kind: "warning",
              turnEventKey: `finish-warning:${warningIndex}`,
            },
            scope,
          );
        }
        // 历史 inline 的作用域与工具已在入口清扫;展示收尾到此为止:
        // 只保留自己的隐藏横幅 + 按 attempt id 收尾设置页相位,绝不写
        // 当前桌面回合的审计 / 重试暂存等全局状态。
        if (historicalInline) break;
        // Audit: record the assistant-turn once chat_finished arrives.
        // The final assistant message in the store has the full text
        // (text deltas are appended in the text_delta branch above).
        // We find it by scanning for the last assistant message in
        // the current session — the per-turn message map maps Rust
        // messageIds to store ids but we want any message that was
        // updated during this turn, so fall back to "last assistant
        // message with non-empty content".
        if (desktopOwned && currentTurn) {
          const messages = store.messages;
          // Find the assistant message most recently updated during
          // this turn: the one whose id is in the snapshot of
          // rustMsgIdToStoreId values (any value, including ones
          // from this turn). Use the snapshot, not the live Map,
          // because we just cleared it above.
          const assistantMsg = [...messages]
            .reverse()
            .find(
              (m) =>
                m.role === "assistant" &&
                turnStoreIdsSnapshot.has(m.id) &&
                m.content.length > 0,
            );
          // Reasoning-only fallback: a turn that hit MAX_TOOL_STEPS=12 with
          // thinking-mode on might produce 2KB of reasoning but never a
          // text_delta. The first filter (m.content.length > 0) excludes
          // it; the audit would then record text: '' and the LLM-as-judge
          // has nothing to evaluate. Fall back to the same turn's reasoning
          // text as a best-effort signal so the audit knows the model
          // produced something for the user.
          const reasoningMsg = !assistantMsg
            ? [...messages]
                .reverse()
                .find(
                  (m) =>
                    m.role === "assistant" &&
                    turnStoreIdsSnapshot.has(m.id) &&
                    (m.reasoning?.length ?? 0) > 0,
                )
            : undefined;
          const text = assistantMsg?.content ?? reasoningMsg?.reasoning ?? "";
          const toolCallIds = Array.from(pendingToolCallIds);
          // round-114 (P1-7): flush the per-message reasoning accumulator
          // into the assistant-turn audit event. The accumulator was
          // populated at every `reasoning_delta` (line ~340 below); we
          // concatenate all per-message bodies with `\n` separators so the
          // judge transcript builder (`auditEval.ts::collectReasoningText`,
          // which joins by messageId) sees the same shape it saw under
          // the pre-P1-7 per-delta `reasoning-chunk` events.
          const reasoningText = pendingReasoning.flush();
          recordEvent({
            kind: "assistant-turn",
            ts: evt.ts ?? Date.now(),
            sessionId: currentTurn.sessionId,
            text,
            ...(reasoningText ? { reasoning: reasoningText } : {}),
            finishReason: evt.finish_reason ?? "stop",
            toolCallIds,
            // Count of assistant_finished events: model calls in Native,
            // visible assistant segments in Codex.
            llmCallCount,
            // Last model's own finish_reason (assistant_finished event),
            // distinct from the loop-level ChatFinished finish_reason.
            // The loop-level is what the audit semantic cares about, but
            // having both helps the judge spot "loop capped at MAX_TOOL_STEPS
            // but model wanted to keep going" cases.
            lastAssistantFinishReason,
            // SystemPromptFingerprint is a noop placeholder for now —
            // the Rust side does not currently emit a fingerprint, so
            // audit eval just sees v5 / 0 bytes. The Rust prompt module
            // could fill this in later.
            systemPromptFingerprint: computeSystemPromptFingerprint(""),
            durationMs: (evt.ts ?? Date.now()) - currentTurn.startMs,
            ...(currentTurn.desktopOnlyLocalAgy
              ? { desktopOnlyLocalAgy: true }
              : {}),
          });
          // 2026-10-22(配置优化内联进设置页):inline 回合结束 → 通知
          // configOptimize 终结设置页卡内「分析中」相位(提案已到达的
          // 回合此处是 no-op;无提案 → no_suggestions / failed)。
          // 动态 import 同其它分发点(防 test setup 静态求值环)。
          if (!currentTurn.inlineOptimizeAgent && currentTurn.inlineOptimizeAttemptId) {
            const attempt = currentTurn.inlineOptimizeAttemptId;
            void import("./configOptimize").then((module) => module.noteInlineOptimizeTurnFinishedByAttempt(attempt, !!(evt.error || evt.finish_reason === "error"), evt.conversation_id)).catch(() => {});
          }
          if (currentTurn.inlineOptimizeAgent) {
            const inlineAgent = currentTurn.inlineOptimizeAgent;
            const inlineRoute = currentTurn.inlineOptimizeAttemptId
              ? {
                  attemptId: currentTurn.inlineOptimizeAttemptId,
                  conversationId: currentTurn.conversationId,
                }
              : undefined;
            const failed = !!(evt.error || evt.finish_reason === "error");
            void import("./configOptimize")
              .then((m) =>
                m.noteInlineOptimizeTurnFinished(inlineAgent, failed, inlineRoute),
              )
              .catch(() => {});
          }
          // 当前桌面 inline 也要留完成 tombstone:否则 currentTurn 清空后,
          // 迟到的回合事件会按 historical inline 重建作用域并制造幽灵气泡。
          if (currentTurn.inlineOptimizeAttemptId) {
            const attemptId = currentTurn.inlineOptimizeAttemptId;
            inlineScopes.delete(attemptId);
            markInlineAttemptCompleted(attemptId);
          }
          // Reset the per-turn audit state.
          currentTurn = null;
          pendingToolCallIds = new Set();
          pendingToolCallMeta = new Map();
          pendingReasoning.clear(); // round-115: see setTurnContext comment
          llmCallCount = 0;
          lastAssistantFinishReason = null;
        }
        break;
      }
    }
  };
  // 按序 live 处理已缓冲事件并彻底释放缓冲(terminate-and-drain 与正常
  // 收尾共用)。单条 handle 失败只丢该条(count-only warn),不阻断其余
  // 事件,也保证 buffered 与记账在任何失败路径下都归零。
  const drainBufferedLive = () => {
    if (buffered.length === 0) {
      bufferedBytes = 0;
      return;
    }
    const pending = buffered.splice(0, buffered.length);
    bufferedBytes = 0;
    for (const evt of pending) {
      try {
        handle(evt);
      } catch {
        console.warn("[llm] recovery buffer: dropping malformed buffered event during drain");
      }
    }
  };
  const persistedRecoveryEpoch = recoveryEpoch;
  const attachEpoch = recoveryEpoch;
  const unlisten = await listen<any>("llm", (event) => {
    if (!restoring) {
      handle(event.payload);
      return;
    }
    const size = recoveryWireBytes(event.payload);
    if (buffered.length + 1 <= countLimit && bufferedBytes + size <= byteLimit) {
      buffered.push(event.payload);
      bufferedBytes += size;
      return;
    }
    // 硬预算超限:当前事件不入队也不丢。同一同步回调内终止恢复缓冲 —
    // 作废旧 recovery epoch(挂起的 attach/recover 结果不得再应用、
    // 不得回滚水位 / 复活 streaming / 覆盖较新 holder),置 restoring=false,
    // 已缓冲事件按序 live 处理,当前事件 live 处理。此后事件自然 live,
    // 存储不再增长;recovery ticket 与 Rust holder 刻意保留。
    //
    // ticket 保留的准确语义(2026-11-15 澄清;不要改成「overflow 即清
    // ticket」):overflow 只终止**这一轮恢复缓冲**,不是回合终态证据。
    // - ticket 仍在 ⇒ 下一次 reload / listener 重建会重新进入 restoring
    //   并再缓冲一轮(RECOVERY_BUFFER_MAX_* 有界)。这是保守保序取舍:
    //   宁可多缓冲一轮,也不在没有 chat_finished / 回合收尾证据时丢掉
    //   身份锚(之后到达的回合事件会失去归属)。
    // - 清 ticket 只发生在真实回合终态(见 chat_finished 分支)。
    // - overflow 之后的 display 收敛不依赖本 ticket:install 收尾与
    //   「迟到 attach 被 epoch 闸作废」两条路径都会调用既有 reconcile
    //   (display-only,单飞),所以这里不额外发起一次 —— reconcileTurnScopes
    //   以 knownTurnIdentities 为入口,重复调用只会立即被 reconcilingTurns
    //   或空集短路。残留边界(已知、未修):若本轮 overflow 时**没有任何**
    //   活跃身份事件把某个 persisted 回合重新登记进 knownTurnIdentities,
    //   它的 Rust 侧终态投影要等下一次该回合的 identified 事件(或下一轮
    //   reload)才会应用;用现有 API 补主动重放不可行 —— 唯一有界的入口
    //   以 known 身份为键,而直接对 persisted 身份重跑 llmTurnRecover 正是
    //   上面刻意作废的路径(会把 appliedTurnSequences 回滚成快照水位)。
    recoveryEpoch += 1;
    restoring = false;
    overflowCount += 1;
    if (!overflowToastShown) {
      overflowToastShown = true;
      toast.warning(i18n.t("chat:recoveryBuffer.overflow"));
    }
    // 零内容诊断:只记溢出序号、已缓冲计数与预算,不记 payload / turn /
    // 正文 / 凭据。
    console.warn(
      `[llm] recovery buffer overflow #${overflowCount}: buffered ${buffered.length} events / ${bufferedBytes} bytes exceeded budget ${countLimit} events / ${byteLimit} bytes; draining live`,
    );
    drainBufferedLive();
    handle(event.payload);
  });
  const reconcile = () => { if (valid()) void reconcileTurnScopes(() => !valid()); };
  const ticket = recoveryTicket();
  const initialSelection = { session: useStore.getState().chatSessionId, conversation: useStore.getState().currentConversationId, turn: ticket?.turn_id };
  const persistedIdentities = new Map<string, TurnIdentity>();
  for (const message of useStore.getState().messages) {
    const anchor = message.turnIdentity;
    if (!message.rustMessageId || !anchor?.process_epoch || !anchor.runtime_turn_id || !anchor.turn_id || anchor.conversation_id !== initialSelection.conversation) continue;
    if (anchor.turn_origin === "desktop" && (!ticket || anchor.owner_view_id !== ticket.owner_view_id || anchor.chat_session_id !== initialSelection.session)) continue;
    persistedIdentities.set(anchor.runtime_turn_id, anchor as TurnIdentity);
  }
  // persisted recovery 轮的准入 epoch:capture 在 listen 之前。任何 overflow
  // (无论发生在 listen 注册窗口、attach 在途还是某条 recover 在途)都会自增
  // recoveryEpoch,此后整轮 persisted recovery 视为失效 —— 不再对未见于
  // drain 的持久身份发起 llmTurnRecover:其结果落回时只会复验 session/ticket,
  // 而复期间该身份的真实事件已 live handle(内容追加、水位前进),盲目应用会把
  // appliedTurnSequences 覆写成快照 watermark(回滚)并用投影整篇覆盖
  // 消息(丢增量、被回滚水位导致重投重复)。剩余收敛交给 reconcile。
  if (ticket && ticket.conversation_id === useStore.getState().currentConversationId && ticket.chat_session_id === useStore.getState().chatSessionId) {
    try {
      const recovery = await llmAttachCurrentTurn(ticket);
      if (attachEpoch !== recoveryEpoch) {
        // overflow 已把缓冲 drain 成 live 并登记 knownTurnIdentities;迟到的
        // attach 结果不得应用(回滚水位 / 复活 currentTurn-streaming / 覆盖
        // 窗口内确立的较新 holder 事实)。改为经既有 reconcile 机制做
        // display-only 重新同步:不碰授权 / queue / audit,不起模型请求。
        reconcile();
      } else if (valid() && !pendingDesktopTurn && recoveryTicket()?.turn_id === ticket.turn_id && useStore.getState().chatSessionId === ticket.chat_session_id && useStore.getState().currentConversationId === ticket.conversation_id && !recovery.recovery_unavailable) {
        for (const event of buffered) {
          // 畸形缓冲事件(字段 getter 抛错)只跳过它的 holder 观测,不拖垮
          // 整个 attach 应用;它会在随后的 drain 里按条丢弃。
          try {
            if (event.turn_identity && typeof event.event_seq === "number" && typeof event.current_holder === "boolean") observeHolderEvent(event.turn_identity, event.event_seq, event.current_holder);
          } catch { /* count-only:不记 payload */ }
        }
        observeSnapshotHolders(recovery.turns, recovery.process_epoch, recovery.watermark);
        for (const turn of recovery.turns) restoreScopeSnapshot(turn, true);
        if (recovery.messages.length && ticket.process_epoch && ticket.runtime_turn_id) {
          const identity = (recovery.messages[0]?.turn_identity as TurnIdentity) ?? {
            process_epoch: ticket.process_epoch,
            runtime_turn_id: ticket.runtime_turn_id,
            conversation_id: ticket.conversation_id,
            turn_id: ticket.turn_id,
            turn_origin: "desktop",
            inline_optimize_attempt_id: ticket.inline_optimize_attempt_id ?? null,
            chat_session_id: ticket.chat_session_id,
            owner_view_id: ticket.owner_view_id,
          };
          restoreAnchoredMessages(identity, recovery.messages, recovery.watermark);
          const outcome = inferAnchoredMessagesOutcome(recovery.messages, recovery.messages_terminal);
          finishRecoveredScope(identity, undefined, outcome.failed, outcome.succeeded);
        }
      }
    } catch { /* 查询失败保持fail-closed，不新建模型请求 */ }
  }
  for (const identity of persistedIdentities.values()) {
    if (recoveryEpoch !== persistedRecoveryEpoch) break;
    if (!valid() || pendingDesktopTurn || useStore.getState().chatSessionId !== initialSelection.session || useStore.getState().currentConversationId !== initialSelection.conversation || recoveryTicket()?.turn_id !== initialSelection.turn) break;
    if (knownTurnIdentities.has(identity.runtime_turn_id) || terminalRuntimeTurns.has(identity.runtime_turn_id)) continue;
    const recoverEpoch = recoveryEpoch;
    try {
      const recovered = await llmTurnRecover(identity);
      if (recoverEpoch !== recoveryEpoch) break;
      if (!valid() || pendingDesktopTurn || useStore.getState().chatSessionId !== initialSelection.session || useStore.getState().currentConversationId !== initialSelection.conversation || recoveryTicket()?.turn_id !== initialSelection.turn) break;
      if (recovered?.turns?.length) { observeSnapshotHolders(recovered.turns, recovered.process_epoch, recovered.watermark); for (const turn of recovered.turns) restoreScopeSnapshot(turn, false); }
      else if (recovered?.messages?.length) {
        restoreAnchoredMessages(identity, recovered.messages, recovered.watermark);
        const outcome = inferAnchoredMessagesOutcome(recovered.messages, recovered.messages_terminal);
        finishRecoveredScope(identity, undefined, outcome.failed, outcome.succeeded);
      }
      else if (recovered?.recovery_unavailable) {
        // 本进程无此精确lease（含旧epoch）：保留正文，只终止这条身份的残留工具。
        const owned = useStore.getState().messages.filter((message) => message.turnIdentity?.runtime_turn_id === identity.runtime_turn_id && message.turnIdentity.process_epoch === identity.process_epoch).map((message) => message.id);
        useStore.getState().markPendingToolCallsStopped(owned);
        markRuntimeTerminal(identity.runtime_turn_id);
      }
    } catch { /* 未经验证不恢复旧身份 */ }
  }
  restoring = false;
  drainBufferedLive();
  window.addEventListener("focus", reconcile);
  document.addEventListener("visibilitychange", reconcile);
  const interval = window.setInterval(reconcile, 30_000);
  reconcile();
  return () => { disposed = true; releaseBuffer(); unlisten(); clearInterval(interval); window.removeEventListener("focus", reconcile); document.removeEventListener("visibilitychange", reconcile); };
}

/** Export for use by llm.ts to synchronise the active conversation ID. */
export function setActiveConversationId(id: string): void {
  useStore.getState().setCurrentConversationId(id);
}
