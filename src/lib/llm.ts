import { clearRecoveryTicket, ownerViewId, saveRecoveryTicket } from "./turnRecovery";
// src/lib/llm.ts
//
// Thin shell over the Rust-side LLM client.
//
// All real LLM work (streaming, tool execution, conversation history)
// happens in src-tauri/src/llm/ (Rust).
// The frontend only:
//   1. Collects user input and calls llmChat
//   2. Listens for llm: events and updates the store
//   3. Calls llmAbort to stop a running turn
//   4. Builds the audit-judge model + provider options (the only path still
//      using Vercel AI SDK v6 — see src/lib/auditEval.ts::evaluateLlmJudge)

import { createOpenAICompatible } from "@ai-sdk/openai-compatible";
import { createJudgeFetch } from "./judgeTransport";
import i18n from "i18next";
import { llmChat, llmAbort, llmNewConversation, llmConvBusy, buildChatOptions, type AgentTargetArg, type QueueSnapshotItem } from "./llmClient";
import { channelSyncTasks, channelSyncTodos } from "./channelClient";
import { paneLabelsSync, type PaneLabelEntry } from "./agents";
import { getRunningAgent, listRunningAgents, narrowInstanceNumber, parseRemotePaneId, subscribeRunningAgents } from "./runningAgents";
import { isTerminalOnlyAgent } from "./antigravity";
import { clearCodingReports, resumeCodingReportsAfterTurn } from "./codingReports";
import { useStore, confirmChatThread, flushPersistedState, type AgentTargetBinding, type Task, type TaskFolder, type AgentTodo, type AgentTodoState, type TerminalTab } from "./store";
import {
  codexModelConfigurationChanged,
  invalidateChatRuntimeSwitch,
  parseCodexRuntimeErrorCode,
  formatCodexRuntimeError,
} from "./codexRuntime";
import {
  setActiveConversationId,
  setTurnContext,
  clearTurnContext,
  releaseTurnContext,
  markPendingUserCommit,
  getCurrentInlineOptimizeAgent,
  noteInlineOptimizeTurnStart,
  notifyInlineOptimizeTurnAborted,
  createInlineAttemptId,
  abandonFailedTurnWindow,
  beginDesktopTurn,
  createTurnId,
  getRecoveredDesktopTurn,
  releasePendingDesktopTurn,
} from "./llmEventListener";
import { isBuiltinProvider } from "./builtinProvider";
import { hasUsableApiKeyCredential } from "./modelStatus";
import { recordEvent } from "./audit";
import { applyUserInputGuard } from "./userInputGuard";
import { keychainTransientText } from "./platform";
import { imageAttachmentsStage } from "./tauri";
import { getAgentActivity } from "./agentActivity";
import { entitlementFriendlyText, subscribeLoginChange, useAuth } from "./auth";
import { localizeChatError } from "./agentErrors";
import { showToast } from "./toast";
import { isChatModelSelectionMissing, chatModelSelectionError } from "./modelLibrary";
import { imageCapability, providerOfActiveModel } from "./imageCapability";
import { enforceImageBudgetForAddition, reserveImageBudget } from "./imageBudget";
import { useChatModels, selectionDisplayName } from "./chatModels";
import { withSelfInducedStreamingReset } from "./streamingReset";

/** 回合**未起跑**时的自行复位(2026-10-23 review round-8 阻塞 1):
 *  runAgent 在起跑前的失败路径(建会话失败 / 代际自检 / conv-busy 预检 /
 *  llm_chat 前置拒绝)会把 streaming 复位,凭空造出一条 true→false 沿 ——
 *  那不是回合边界。给这次沿打标,controlGrants 的 deferred resume 订阅据此
 *  跳过它(见 ./streamingReset);否则 ≥2 条待办会互相点火,把 busy 重试
 *  预算在毫秒内烧光。真实回合结束(chat_finished)与用户 ⏹ 不走这里。 */
function resetStreamingAfterFailedStart(notifyCodingReports: boolean): void {
  releasePendingDesktopTurn();
  withSelfInducedStreamingReset(() =>
    useStore.getState().setLLMStreaming(false),
  );
  // 普通 Chat 起跑失败没有 chat_finished；容量既然已经释放，就要显式
  // 促评待发 Coding 汇报。Coding 自己的只读回合不传 true，避免自触发循环。
  if (notifyCodingReports) resumeCodingReportsAfterTurn();
}

/** SYSTEM_PROMPT is set in Rust (llm_commands.rs), not here. */
export const SYSTEM_PROMPT = null;

function readOnlyReportMentionsLocalAgy(text: string): boolean {
  const lower = text.toLowerCase();
  return (
    lower.includes('"agent_id":"antigravity-cli"') ||
    lower.includes('"agent_id": "antigravity-cli"') ||
    lower.includes('"agy_status"') ||
    lower.includes('"read_only":true') ||
    lower.includes('"read_only": true')
  );
}

// isBuiltinProvider 已拆至 ./builtinProvider 叶子模块(2026-08-22,
// 消除 llm ↔ channelClient 静态环);此处 re-export 保持既有 import 路径不变。
export { isBuiltinProvider } from "./builtinProvider";

/** 任务清单投影(2026-09-21 跨 Agent ToDoList,v50 重设计):folder 投影
 *  还原(数据源回到 tasks/taskFolders 两 slice)—— 文件夹只投影名字
 *  (不传 id),未分组条目**不带 folder 键**;归档不上 wire;只带
 *  title/completed/in_progress/folder —— id/时间戳对 LLM 无意义。
 *  runAgent 快照与 IM 渠道同步(channel_sync_tasks)共用同一实现,两处
 *  必须同口径。 */
export function taskSnapshotItems(tasks: Task[], folders: TaskFolder[]) {
  return tasks
    .filter((t) => !t.archived)
    .map((t) => {
      const folderName = t.folderId
        ? folders.find((f) => f.id === t.folderId)?.name
        : undefined;
      return {
        title: t.title,
        completed: t.completed,
        in_progress: t.inProgress === true,
        ...(folderName ? { folder: folderName } : {}),
      };
    });
}

/** 任务队列投影(2026-09-21 跨 Agent ToDoList,v50 重设计,spec §8;
 *  2026-10-10 感知底座 spec §7 修订):**活跃**投影 todoList —— 只投
 *  pending/running/failed;done 持久留痕但不进 LLM 上下文(感知结论
 *  已闭环,继续占用上下文只会诱导 LLM 对已完成条目重复 report);
 *  failed 保留 fail_reason + fail_cause(2026-10-10:结构化失败分类,
 *  帮 LLM 区分「执行失败」与「感知不明」)供 agent 向用户说明;seq 在
 *  过滤后重编号(report 按 item_id 引用,重编号安全)。带 id,与 tasks
 *  刻意不带 id 不同。 */
export function queueSnapshotItems(todoList: AgentTodo[]): QueueSnapshotItem[] {
  return todoList
    .filter((t): t is AgentTodo & { state: Exclude<AgentTodoState, "done"> } => t.state !== "done")
    .map((t, i) => ({
    seq: i + 1,
    id: t.id,
    title: t.title,
    brief: t.brief,
    state: t.state,
    target_agent_id: t.target.agentId,
    // 可选字段缺省 = 键不出现(undefined 序列化时虽也会被 JSON 丢弃,
    // 但显式不带键让「不上 wire」在对象层即成立,测试可锁死;v50 wire
    // 从 precondition_state/dispatch_mode 改为 precondition/fail_reason)。
    ...(t.target.paneId ? { target_pane_id: t.target.paneId } : {}),
    ...(t.target.deviceId ? { target_device_id: t.target.deviceId } : {}),
    ...(t.precondition ? { precondition: t.precondition } : {}),
    ...(t.failReason ? { fail_reason: t.failReason } : {}),
    // 2026-10-10(spec §7):failed 条目的结构化失败分类;state 收窄后
    // 这里是 failCause 的等价判别,显式写 state 闸让语义自足。
    ...(t.state === "failed" && t.failCause ? { fail_cause: t.failCause } : {}),
    // 2026-09-25(commander spec §6.3):failed 条目的归因随快照上 wire,
    // LLM 在后续回合可见;ts 是前端展示用,不上 wire。
    ...(t.reflection
      ? { reflection: { cause: t.reflection.cause, suggestion: t.reflection.suggestion } }
      : {}),
  }));
}

// stopAgent 作废尚未返回的预检。只有进入派发点的票才可发送精确停止。
let turnGeneration = 0;
let sendContextGeneration = 0;
let loginContextGeneration = 0;
subscribeLoginChange((wasSignedIn) => {
  sendContextGeneration += 1;
  loginContextGeneration += 1;
  // 冷启动首次读到登录态不是切号；真正离开原账号后须重新核验会话。
  const pending = useStore.getState().pendingChatThread;
  if (wasSignedIn && pending && pending !== "invalidated" && pending.resumeFingerprint) {
    useStore.setState({ pendingChatThread: "invalidated" });
    flushPersistedState();
  }
  // 登录身份变化(含登出与同账号重新登录)后,原账号留下的重试原文与图片
  // 快照不得借新账号的有效凭据重发:同步撤销全部历史重试动作并清空暂存。
  useStore.getState().clearRetryActions();
  useStore.getState().setLastSentText(null);
  setLastSentImages(null);
});
type DesktopStart = {
  sessionId: string;
  turnId: string;
  dispatchedConversationId?: string;
  followsAgent: boolean;
};
let desktopStart: DesktopStart | null = null;
useStore.subscribe((next, previous) => {
  if (desktopStart && !desktopStart.dispatchedConversationId && (
    codexModelConfigurationChanged(previous, next) || previous.chatWorkspace !== next.chatWorkspace
    || (desktopStart.followsAgent && previous.agentTarget !== next.agentTarget)
  )) sendContextGeneration += 1;
  if (previous.llmStreaming && !next.llmStreaming) desktopStart = null;
});

// 流式标记所有权票据(review round-5 I-1):runAgent 每次置
// llmStreaming=true 即领一张新票;stopAgent 复位标记但不领票。
// 代际闸/撤回分支在「自检退出前复位 streaming」时比对票据 ——
// 票据已易手说明 stopAgent 复位后新回合已领票置位,旧回合再复位就是
// 误杀新回合(回合在途但 Composer 解锁 / ⏹ 隐藏);
// 票据未易手才允许兜底复位(stopAgent 因 conv id 已空跳过复位的
// 奇异时序靠它不留卡死)。
let streamingTicket = 0;

/** runAgent 的可区分结局(2026-08-28,Important-1):llmChat 的 .catch 把
 *  rejection 转成错误 banner 后正常 resolve,调用方此前无法分辨「回合真
 *  起了」与「前置错误(entitlement/keychain transient/wire,回合未真正
 *  开始)被吞掉」。
 *  - "started":llm_chat 已确认提交，回合交给事件流驱动;
 *  - "failed":回合未真正开始(llm_chat 前置拒绝,或 pre-conversation
 *    窗口内被 stop/新会话废弃);
 *  - "busy":入口即发现 llmStreaming,或 host_turn_skipped —— Rust 侧
 *    发现本 conv 有 IM 渠道在途回合,host 自动回合不抢(signal-prev 会
 *    让飞书用户的回合定格半截),前端静默放弃,语义同属「conv 忙,稍后
 *    再试」(schedules 不推进 lastRunAt,下一 tick 重试)。
 *  llmNewConversation 失败维持 rethrow(不走返回值)。 */
export type RunAgentOutcome = "started" | "failed" | "busy";

/** 粘贴图片(2026-10-02,spec 2026-10-02-chat-image-paste-design.md §2.3):
 *  runAgent 的出站图片条目。dataUrl 为 `data:<mime>;base64,…` 完整形态
 *  (wire 映射层 llmClient.llmChat 剥前缀成 data_base64);bytes 供审计
 *  元信息(N1:只记 mime/bytes,图片内容永不入审计)与 store 消息条目。 */
export interface OutboundImage {
  mime: string;
  dataUrl: string;
  bytes: number;
}

// E51 retry 的图片暂存已抽成叶子模块 ./lastSentImages(2026-10-03:
// llmEventListener 的 400 引导闭环也要读,反向 import 本会成环);
// 这里 re-export 保持既有 import 点(MessageItem)不变。
export { getLastSentImages } from "./lastSentImages";
import { setLastSentImages } from "./lastSentImages";
import { selectedThreadWorkContext, threadWorkContextVersion } from "./coordinationThreadContext";

interface RunAgentArgs {
  userText: string;
  images?: OutboundImage[];
  messageKind?: "host";
  displayText?: string;
  mustReply?: boolean;
  interactionNotice?: { tab_id: string; kind: string };
  /** 自动感知汇报不携带转发绑定或注册 PTY 写工具,输出恒 Strict。 */
  readOnlyReport?: boolean;
  /** 本地回调不进 wire;每个起跑前 await 后重新核验报告归属和当前事实。 */
  isReportCurrent?: () => boolean;
  /** 本回合显式绑定的目标快照（如跨机授权续跑）：隔离全局 store.agentTarget 且不消费切换便签。 */
  agentTargetOverride?: AgentTargetBinding | null;
  /** 本地回调不进 wire;入口与每个起跑前 await 后重新核验目标是否仍有效。 */
  isTargetCurrent?: () => boolean;
  /** 设置页配置分析的产物隐藏在 Chat 外,按 attempt 身份归位。 */
  inlineOptimizeAgent?: string;
  inlineOptimizeAttemptId?: string;
  /** host 感知/反思的有序短引用映射，仅供本回合工具授权上下文使用。 */
  queueItemIds?: string[];
}

export async function runAgent({ userText, images, messageKind, displayText, mustReply, interactionNotice, readOnlyReport, isReportCurrent, agentTargetOverride, isTargetCurrent, inlineOptimizeAgent, inlineOptimizeAttemptId, queueItemIds }: RunAgentArgs): Promise<RunAgentOutcome> {
  const ordinaryUserTurn = messageKind !== "host" && !readOnlyReport
    && !inlineOptimizeAgent && !inlineOptimizeAttemptId;
  // host 回合强制忽略图片(机器指令不该带图);空数组视同无图。
  const outboundImages =
    messageKind === "host" || !images?.length ? undefined : images;
  // 预检通过后，建会话和图片暂存仍可能跨越退出或切号，不能把原稿交给新的登录。
  const contextAtStart = sendContextGeneration;
  const loginContextAtStart = loginContextGeneration;
  const workAtStart = threadWorkContextVersion();
  const paidAccessLossEpochAtStart = useAuth.getState().paidAccessLossEpoch;
  const reportIsCurrent = () => !readOnlyReport || !isReportCurrent || isReportCurrent();
  // 登录代际与失权代际适用于所有桌面回合(含 host / 只读汇报 / inline):
  // 自动回合在派发前等待时切号，也不能用新账号凭据发送旧账号发起的内容。
  // 工作项 / 项目 / Agent 等其余目标检查仍按回合类型区分。
  const targetIsCurrent = () => (loginContextGeneration === loginContextAtStart
      && paidAccessLossEpochAtStart === useAuth.getState().paidAccessLossEpoch)
    && (!ordinaryUserTurn ||
      (sendContextGeneration === contextAtStart && threadWorkContextVersion() === workAtStart))
    && (!isTargetCurrent || isTargetCurrent());
  if (!reportIsCurrent() || !targetIsCurrent()) return "failed";
  const queueItemIdsSnapshot = messageKind === "host" && queueItemIds ? [...queueItemIds] : undefined;
  const state = useStore.getState();
  // turn 代际快照:stopAgent 会递增 turnGeneration。本 turn 若在
  // await llmNewConversation() 窗口内被 ⏹ / 新会话废弃,await 返回后
  // 靠比对代际自检退出 —— 否则旧 turn 会把消息写进刚清空的新会话
  // (2026-08-18 review 缺陷 #1)。
  const generation = turnGeneration;

  // 复审修复(2026-08-16):防双发。Composer 的 disabled 依赖 llmStreaming,
  // 首条消息上快速连按两次 Enter,第二次 runAgent 若读到 llmStreaming=false
  // 会再建一个 conversation 并发跑,后建者覆盖 currentConversationId,
  // 先发 turn 的 LLM 事件被 conversation_id 过滤丢弃(用户第一条消息无回复)。
  // 必须【进入即置 true】封死整个窗口 —— 若 setLLMStreaming(true) 放在
  // await llmNewConversation() 之后,await 窗口内的第二次 Enter 仍读到
  // false。llmNewConversation 失败时在 catch 里复位,不留卡死状态。
  if (state.llmStreaming) return "busy";
  let pending = ordinaryUserTurn ? state.pendingChatThread : null;
  if (pending === "invalidated" || (pending && (pending.chatSessionId !== state.chatSessionId ||
      pending.conversationId !== state.currentConversationId))) {
    showToast("warning", i18n.t("chat:commands.resumeUnavailable"));
    return "failed";
  }
  if (pending?.resumeFingerprint && images?.length) {
    showToast("warning", i18n.t("chat:commands.resumeTextOnly"));
    return "failed";
  }
  const modelMissing = () => isChatModelSelectionMissing(useStore.getState(), state.activeModelId);
  const notifyModelMissing = () => {
    if (messageKind !== "host") showToast("warning", i18n.t(chatModelSelectionError(useStore.getState(), state.activeModelId)));
  };
  if (modelMissing()) {
    notifyModelMissing();
    return "failed";
  }
  // 图片新增入口的预算闸必须在这里、在 setLLMStreaming / lastSentImages /
  // 图片落盘之前:预算拒绝是零副作用拒绝,不能先留下暂存引用或文件。
  // lastSent 传本回合即将写入的 images(调用点是 setLastSentImages 之前),
  // 同时账内已有 Composer 的独立待发草稿(enforceImageBudgetForAddition 读)。
  if (outboundImages?.length) {
    const verdict = enforceImageBudgetForAddition(outboundImages, outboundImages);
    if (!verdict.ok) {
      showToast("warning", i18n.t("chat:composer.imageBudgetExceeded"));
      return "failed";
    }
  }
  // 预检通过后到 pushMessage 之间还有建会话 / host 预检 / 图片落盘等
  // await:先把「即将写进消息」的字节预留住,其它粘贴入口的预算检查会
  // 看见这份承诺,不能把同一份额度再花一次。try/finally 保证任何提前
  // 返回或异常都会释放;pushMessage 完成后立即释放(消息本身已入账)。
  const outboundImageBudgetBytes =
    outboundImages?.reduce((sum, image) => sum + image.dataUrl.length, 0) ?? 0;
  const releaseImageBudgetReservation = reserveImageBudget(outboundImageBudgetBytes);
  try {
  const start: DesktopStart = { sessionId: state.chatSessionId, turnId: createTurnId(), followsAgent: agentTargetOverride === undefined };
  desktopStart = start;
  invalidateChatRuntimeSwitch();
  useStore.getState().setLLMStreaming(true);
  beginDesktopTurn();
  // 2026-10-22 review F4-3:inline 标记在**建会话之前**登记 —— stopAgent
  // 的 pre-conversation 分支(conv id 尚为空,回合卡在
  // await llmNewConversation)此刻 currentTurn 还是 null,读不到标记:
  // 「已取消」横幅会落进 Chat 面板,且中止通知发不出去(analyzing 相位
  // 永远挂着 + outcome="failed" 被说成「端点不可用」)。
  // 2026-10-24:attemptId 的**唯一来源** —— `createInlineAttemptId()`
  // (llmEventListener 里的唯一工厂)。此前 llm.ts 与 llmEventListener
  // 各自 `crypto.randomUUID()` 兜底,两处会铸出**不同**的 id:终态按
  // attemptId 判等永远匹配不上(相位卡在 analyzing + busy 闸死锁),
  // 只能等 TTL 回收兜底。现在同一个 id 从建会话前一路带到 TurnContext
  // (注册与携带用的是同一个值)。
  const effectiveInlineAttemptId = inlineOptimizeAgent
    ? (inlineOptimizeAttemptId ?? createInlineAttemptId())
    : undefined;
  const activeInlineAttemptId =
    noteInlineOptimizeTurnStart(
      inlineOptimizeAgent ?? null,
      effectiveInlineAttemptId,
    ) ?? effectiveInlineAttemptId;
  // 领流式标记所有权票据(见模块级 streamingTicket 注释):本回合之后
  // 任何「复位 streaming」的自检都要先确认票据未易手。
  const myStreamingTicket = ++streamingTicket;

  // E51(2026-09-18):暂存用户原文,供出错 banner 的「重试」按钮
  // (Message.action === "retry")重新跑 runAgent。存未 scrub 的原文,
  // 重试时重新走下方 guard 管线(与首次发送同一口径)。
  // host 自动回合(定时任务 / 授权补回合)的 userText 是
  // 给模型的指令而非用户文本,重试语义不通 —— 清掉暂存,防陈旧的用户
  // 原文被挂到 host 回合的错误 banner 上。
  useStore
    .getState()
    .setLastSentText(messageKind === "host" ? null : userText);
  // 2026-10-02 粘贴图片:图片同口径暂存(模块级,见 lastSentImages.ts
  // 注释;host 回合清空)。host 回合强制忽略图片(机器指令不该带图);
  // 空数组视同无图(不上屏 / 不上 wire / 不进 audit)。
  setLastSentImages(messageKind === "host" ? null : (images ?? null));

  // Snapshot the chat session id at the start of the turn — between
  // the start of this call and chat_finished the user could hit "新会话"
  // and switch sessions, which would route events to the wrong audit file.
  // The store-side recording in the event listener reads this snapshot
  // via the closure we pass through.
  const chatSessionIdSnapshot = state.chatSessionId;
  const turnStart = Date.now();

  // Get or create conversation ID — persisted in store so llmEventListener can read it
  let conversationId = state.currentConversationId;
  if (!conversationId) {
    try {
      conversationId = await llmNewConversation();
    } catch (e) {
      // 建会话失败(IPC 断线 / entitlement 拒绝):复位流式标记后抛出 ——
      // 不能留 llmStreaming=true 把 Composer 永久禁掉。
      // 票据门控(v2.3.3 review R3,与代际闸同模式):本 await 窗口内
      // stopAgent 可能已复位 + 用户已立刻再发新回合(领票置位)——
      // 裸复位会误杀新回合的流式标记(turn#1 reject / turn#2 在跑的
      // 竞态,与 R2-4 修的 resolve 路径同族)。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      throw e;
    }
    if (generation !== turnGeneration || !reportIsCurrent() || !targetIsCurrent()) {
      // 起跑已废弃；迟到的空会话从未派发，无需发送停止。
      // 票据门控(v2.3.3 review R2,与下方 host 预检同模式):stopAgent 的
      // pre-conv 分支(R1 起)当时已复位过 streaming,未易手时本复位幂等
      // 无害;但窗口内用户可能已立刻再发新回合(新回合领票置位)——
      // 无守卫的复位会误杀新回合的流式标记。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      // 回合未真正开始 —— 与 llm_chat 前置拒绝同属 "failed"(2026-08-28,
      // Important-1):调用方据此区分回合是否真正开始。
      return "failed";
    }
    state.setCurrentConversationId(conversationId);
    setActiveConversationId(conversationId);
    // 仅分配 ID 还没有普通用户线程。自动回合或首发失败后仍可从当前卡片恢复。
    const fresh = useStore.getState().pendingChatThread;
    if (ordinaryUserTurn && fresh !== "invalidated") pending = fresh;
  }

  // host 自动回合预检(review round-4 I-1):本 conv 有 IM 渠道在途回合时
  // 静默放弃。Rust 的 host_turn 注册点是真正的互斥,但它拦在 llm_chat
  // invoke 时,而乐观 banner 与 audit user-input 在 invoke 前已落 ——
  // schedules 每 60s tick 重试,IM 长回合期间用户会看到一屏「定时任务
  // 触发」假 banner + audit 幽灵。预检把「查询时 IM 已在跑」的常见路径
  // 压成零副作用;fail-open(查询失败照常开火),毫秒级 TOCTOU 窗口由
  // 下方 host_turn_skipped catch 的撤回
  // 兜底。新会话(刚 llmNewConversation 建出的 conv)不可能有在途 IM
  // 回合,跳过查询。
  if (messageKind === "host" && state.currentConversationId) {
    let convBusy = false;
    try {
      convBusy = (await llmConvBusy(conversationId)) === true;
    } catch {
      // fail-open:真正互斥在 Rust 注册点。
    }
    if (generation !== turnGeneration || !reportIsCurrent() || !targetIsCurrent()) {
      // 预检 await 窗口内被 ⏹ / 新会话废弃。注意与 llmNewConversation
      // 后的代际闸**不同**(review round-5 I-1,原「同理」注释是错误
      // 类比):本分支要求 conversationId 非空,stopAgent 的
      // if (conversationId) 守卫必过 —— 它已自行复位 streaming;若此后
      // 新回合已领票置位,这里再复位会误杀新回合的流式标记。只有票据
      // 未易手(无新回合;或 stopAgent 因 conv id 已空跳过复位的奇异
      // 时序)才由本回合兜底复位。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      return "failed";
    }
    if (convBusy) {
      // 票据门控(review round-5 I-1 补齐):await 窗口内标记可能被外部
      // 复位且新回合已领票 —— 此处复位仅限票据未易手。
      // 2026-10-25 注释校准(PR #131 最终复审):外部(IM / remote)回合的
      // chat_finished **不再无条件**清全局 streaming —— 桌面回合在途时
      // 它只收自己回合的状态,只有 `currentTurn === null && !pendingDesktopTurn`
      // (含建会话 await 窗口也没有桌面持有者)时才清
      // (llmEventListener.ts `ownsGlobalTurnState`)。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      return "busy";
    }
  }

  // ════════════════════════════════════════════════════════════════════
  // Round-71 hard PII guarantee: scrub Tier 2 PII (CN id / email /
  // phone / credit-card / SSN) FIRST with a HARDCODED aggressive
  // level — independent of `state.scrubLevel`. This is belt-and-
  // suspenders: whatever value the store field holds, whatever
  // migration ran or didn't run, PII MUST NOT leak into the store /
  // audit JSONL / llm_chat invoke. The user's `scrubLevel` setting
  // still governs the OUTPUT scrubber (run_shell returns, tool
  // outputs) — that's a different threat model and a user choice.
  // But the INPUT scrubber, the one that decides what bytes the LLM
  // sees from the user, is ALWAYS Tier-2 aggressive. No opt-out,
  // no per-session toggle, no v18-migrate-or-not surprise.
  //
  // Background: 2026-07-06 user report — persisted scrubLevel was
  // "aggressive" in Settings but a pasted CN id appeared in chat
  // unscrubbed. Code review showed the path was correct at HEAD
  // (v18 hard-overwrite + `?? "aggressive"` fallback + isLevelEnabled
  // order), so the live bug had to come from one of:
  //   (a) a zustand persist edge case where migrate didn't run
  //   (b) a future refactor accidentally dropping the level arg
  //   (c) some other write path we hadn't audited
  // Whatever the cause, the right fix is to stop trusting
  // `state.scrubLevel` for INPUT — it's a user-facing knob that
  // future code may mis-set; the PII floor must not depend on it.
  //
  // Implementation: scrub first at hardcoded "aggressive", THEN
  // truncate (applyUserInputGuard handles both, but we force the
  // level arg to "aggressive" — no longer `state.scrubLevel ?? "aggressive"`).
  // ════════════════════════════════════════════════════════════════════
  const guarded = applyUserInputGuard(userText, "aggressive");

  // 2026-10-02 粘贴图片 P2(Task 9):发送前把图片落盘到
  // ~/.kaya/tmp-images/<chatSessionId>/(0o600 原子写),返回的绝对路径
  // 直接进初版消息的图片条目,供「发送给 agent」按钮交接给被驾驶的
  // 编程 agent。stage 是本地 IO(毫秒级),放在 pushMessage 之前;
  // 失败只落 console —— 不带 path 继续发送,绝不阻断 LLM 回合
  // (落盘是交接增强,不是发送前置条件)。
  let stagedPaths: string[] | undefined;
  if (outboundImages?.length) {
    try {
      stagedPaths = await imageAttachmentsStage(
        chatSessionIdSnapshot,
        outboundImages.map((i) => ({
          mime: i.mime,
          data_base64: i.dataUrl.slice(i.dataUrl.indexOf(",") + 1),
        })),
      );
    } catch (e) {
      console.warn("[runAgent] image_attachments_stage failed, 不带 path 继续发送", e);
    }
    // 代际闸(2026-10-03 复审修复):stage 的 await 是本函数 guard 之后、
    // pushMessage 之前唯一的无守卫 IPC 窗口 —— 期间用户按「新会话」会
    // stopAgent() bump turnGeneration + 清消息,不重查的话下方
    // pushMessage 会把带图用户消息写进新会话(幽灵消息),回合还对着旧
    // conversation id 跑。照 llmNewConversation / llmConvBusy 处既有
    // 模式:自检退出,票据未易手才复位 streaming。stage 失败的 catch
    // 不 return(继续发送),故守卫放在 try/catch 之后统一覆盖两条路径。
    if (generation !== turnGeneration || !reportIsCurrent() || !targetIsCurrent()) {
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      return "failed";
    }
  }

  if (modelMissing()) {
    notifyModelMissing();
    if (myStreamingTicket === streamingTicket) {
      resetStreamingAfterFailedStart(!readOnlyReport);
    }
    return "failed";
  }

  if (!targetIsCurrent()) {
    if (myStreamingTicket === streamingTicket) {
      resetStreamingAfterFailedStart(!readOnlyReport);
    }
    return "failed";
  }

  // A3 派发前最终能力闸:建会话(`llmNewConversation`)/ 图片暂存
  // (`imageAttachmentsStage`)都是 await 窗口 —— 期间内置模型目录可能从
  // unknown 落定为服务端 `supports_vision=false`。Composer 的预检覆盖不到
  // 这两段,在写入用户消息与派发 llm_chat 之前统一复核(重试入口同路)。
  if (outboundImages?.length) {
    const live = useStore.getState();
    const models = useChatModels.getState().models;
    const cap = imageCapability({
      provider: live.llm.provider,
      byokModel: live.llm.model,
      builtinModelId: live.builtinChatModel,
      builtinDisplayName:
        live.llm.provider === "yunhou"
          ? (selectionDisplayName(models, live.builtinChatModel) ??
            i18n.t("chat:composer.imagesDefaultModel"))
          : "",
      vision:
        live.modelProfiles.find((p) => p.id === live.activeModelId)?.vision ??
        "auto",
      libraryProvider: providerOfActiveModel(
        live.modelLibraryProviders,
        live.activeModelId,
      ),
      builtinCatalogModels: models,
    });
    if (cap.support === "no") {
      showToast(
        "warning",
        cap.builtinBlocked
          ? i18n.t("chat:composer.imagesUnsupportedBuiltin")
          : i18n.t("chat:composer.imagesUnsupported", { model: cap.modelLabel }),
      );
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      return "failed";
    }
  }

  const usingGlobalTarget = !readOnlyReport && agentTargetOverride === undefined;
  const target = readOnlyReport
    ? null
    : agentTargetOverride !== undefined
      ? agentTargetOverride
      : useStore.getState().agentTarget;
  const clearStaleGlobalRemoteTarget = (expected: AgentTargetBinding) => {
    if (!usingGlobalTarget) return;
    const latest = useStore.getState();
    const current = latest.agentTarget;
    if (
      current !== null &&
      current.deviceId === expected.deviceId &&
      current.tabId === expected.tabId &&
      current.agentId === expected.agentId &&
      current.generation === expected.generation
    ) {
      latest.setAgentTarget(null);
      latest.setPendingAgentTargetNote(null);
    }
  };
  if (target && (target.deviceId || parseRemotePaneId(target.tabId))) {
    const parsedRemote = parseRemotePaneId(target.tabId);
    const live = getRunningAgent(target.tabId);
    const validRemoteTarget = Boolean(
      parsedRemote &&
        typeof target.deviceId === "string" &&
        target.deviceId.length > 0 &&
        parsedRemote.deviceId === target.deviceId &&
        typeof target.generation === "string" &&
        target.generation.length > 0 &&
        live &&
        live.origin?.deviceId === target.deviceId &&
        live.agentId === target.agentId &&
        live.generation === target.generation,
    );
    if (!validRemoteTarget) {
      clearStaleGlobalRemoteTarget(target);
      showToast("error", i18n.t("chat:commands.peerForwardBadTarget"));
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      return "failed";
    }
  }

  // Optimistically push the SCRUBBED + TRUNCATED user message (with
  // redactions metadata so the badge can render).
  // displayText(2026-09-07,简单有效):host 指令回合可选的 UI 展示文本 ——
  // banner 只显示这句事实,完整 LLM 指令留在 content 给模型。同样过
  // aggressive guard(与 content 同一管线,文本由 tab 标题 / excerpt 等
  // 不可信片段插值而成)。
  // 2026-10-07(IM 镜像降噪 ①):guarded 后的摘要同时经 wire
  // display_content 上 Rust,随 UserMessageCommitted 扇出到 IM 镜像 ——
  // IM 侧 UserEcho 回显这句摘要而非完整指令全文。
  // userMsgId:host_turn_skipped catch 撤回用(review round-4 I-1)。
  const guardedDisplayText = displayText
    ? applyUserInputGuard(displayText, "aggressive").text
    : undefined;
  const userMsgId = useStore.getState().pushMessage({
    role: "user",
    content: guarded.text,
    redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
    kind: messageKind,
    displayContent: guardedDisplayText,
    // 2026-10-22(配置优化内联进设置页):inline 回合的 user 指令消息
    // 不进 Chat 视图(持久化 / 审计照旧,设置页卡内呈现流程)。
    ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
    // 2026-10-02 粘贴图片:有图才带(id 供 UI 列表 key;内存 only,
    // persist 剥离见 messagesPersist.ts)。Task 9:path 为落盘后的绝对
    // 路径(stage 失败时缺省,按钮不渲染)。
    images: outboundImages?.map((i, idx) => ({
      id: `img_${Date.now()}_${idx}`,
      mime: i.mime,
      dataUrl: i.dataUrl,
      bytes: i.bytes,
      path: stagedPaths?.[idx],
    })),
  });
  const sourceObservedAt = useStore.getState().messages.find(
    (message) => message.id === userMsgId,
  )!.createdAt;
  releaseImageBudgetReservation();

  // Truncation notice as a system message right after the user message,
  // BEFORE recordEvent so the audit JSONL records the same ordering the
  // user sees. Round-26: stamp `kind: "info"` so MessageItem
  // renders the soft-notice banner (blue ℹ) instead of plain
  // markdown — the user sees a distinct, unmissable visual cue
  // that their input was truncated, without the alarm of a
  // `warning` or `error` banner.
  let truncationNoticeId: string | undefined;
  if (guarded.wasTruncated && guarded.truncationNotice) {
    truncationNoticeId = useStore.getState().pushMessage({
      role: "system",
      content: guarded.truncationNotice,
      kind: "info",
      ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
    });
  }

  const desktopOnlyLocalAgyTurn =
    readOnlyReport === true &&
    (readOnlyReportMentionsLocalAgy(userText) ||
      readOnlyReportMentionsLocalAgy(guarded.text) ||
      listRunningAgents().some(
        (agent) => !agent.origin && isTerminalOnlyAgent(agent.agentId),
      ));

  // Record user-input audit event for the audit trail. The Rust backend
  // emits "user_message_committed" but doesn't itself write to the JSONL
  // audit log (only the LLM turn side does that via the event listener).
  recordEvent({
    kind: "user-input",
    ts: Date.now(),
    sessionId: chatSessionIdSnapshot,
    messageId: userMsgId,
    text: guarded.text,
    redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
    // 2026-10-02 粘贴图片(N1):审计只记元信息(mime/bytes),图片内容
    // 永不入审计 JSONL。
    images: outboundImages?.map(({ mime, bytes }) => ({ mime, bytes })),
    ...(desktopOnlyLocalAgyTurn ? { desktopOnlyLocalAgy: true } : {}),
  });

  // Hand the turn-snapshot to the event listener so it can record
  // assistant-turn / reasoning-chunk / tool-call-completed under the
  // SAME session id, even if the user switches sessions mid-turn. The
  // conversationId argument enables the per-event filter in
  // installLlmListener() — late events from a previous turn are dropped
  // before they mutate the new turn's store state.
  // 回合身份预检前已生成，事件窗口与派发沿用同一票。
  // 此前传 (会话, 起始时刻, attemptId?),而普通回合的 attemptId 恒
  // null,判据退化成「同会话 + 同起始毫秒」,同毫秒里起的另一次 inline
  // 回合的窗口会被连带作废(它的迟到提案由此漏进 Chat 屏)。
  const { turnId } = start;
  setTurnContext(
    chatSessionIdSnapshot,
    conversationId,
    turnStart,
    inlineOptimizeAgent,
    activeInlineAttemptId,
    readOnlyReport === true,
    turnId,
    desktopOnlyLocalAgyTurn,
  );
  const recovery = { conversation_id: conversationId, chat_session_id: chatSessionIdSnapshot, owner_view_id: ownerViewId(), turn_id: turnId, inline_optimize_attempt_id: activeInlineAttemptId };
  useStore.getState().updateMessage(userMsgId, { turnIdentity: recovery });


  // 切换便签(2026-08-18 spec):跨 tab 换绑留下的一次性上下文标记,
  // prepend 到出站 user_text —— 用局部变量,不改 guarded.text(它同时是
  // 用户可见消息与 audit user-input 的文本源,见上文 pushMessage /
  // recordEvent)。消费即清空;新读 getState() 而非入口 state 快照
  // (快照在 await 窗口期可能落后)。
  //
  // 2026-11-11(#172 终审):便签是壳层注入的**第三个机器前缀**(前两个是
  // Rust 侧拼的态势块与绑定前缀)。它按 UI locale 渲染、不是用户写的,不得
  // 参与回答语言判定 —— Rust 侧 reply_language 从同一份 locale JSON
  // (commands.targetSwitchedNote)构建期派生固定起始标记并按标记剥离
  // (crates/kaya-core/src/llm/agent_binding.rs::target_switched_note_marker)。
  // 本处拼接行为不变(仍在前端 prepend),只补口径注释。
  const switchNote = usingGlobalTarget
    ? useStore.getState().pendingAgentTargetNote
    : null;
  if (switchNote) useStore.getState().setPendingAgentTargetNote(null);
  // 绑定态结构化快照(2026-09-15,远程访问 Phase 0-C 下沉):此前这里把
  // agentTarget 拼成文本前缀(agent id + tab id + 转译纪律 + 最近状态一
  // 句)prepend 进 outboundText;前缀组装已下沉 kaya-core(agent_binding.rs,
  // 桌面 / IM / 远程三端共用),wire 只传结构化 agent_target,Rust 在
  // scrub 后拼前缀。切换便签保持原路径(一次性上下文,不属于常驻绑定态)。
  // target 已在全部起跑前 await 之后统一解析并校验（远程目标必须具备有效 generation 且匹配活体）。
  // 最近状态锚点(2026-08-28):watcher 报来的最近一条事实状态原样透传
  // (kind + 时间戳),状态句渲染(短标签映射 / 分钟取整 / 未知 kind 忽略)
  // 由 Rust 前缀组装统一负责。activity map 在无依赖的 agentActivity.ts
  // (codingMode 写、这里读)—— 静态 import codingMode 会与 codingMode
  // → llm 成环。
  const activity = target ? getAgentActivity(target.tabId) : undefined;
  const nativeTabId = target
    ? target.deviceId
      ? (parseRemotePaneId(target.tabId)?.tabId ?? target.tabId)
      : target.tabId
    : undefined;
  const agentTarget: AgentTargetArg | undefined =
    target && nativeTabId
      ? {
          tab_id: nativeTabId,
          agent_id: target.agentId,
          display_name: target.displayName,
          label: target.label,
          recent_activity: activity ? { kind: activity.kind, at_ms: activity.at } : undefined,
          ...(target.deviceId ? { device_id: target.deviceId } : {}),
          ...(target.deviceName ? { device_name: target.deviceName } : {}),
          ...(target.generation ? { generation: target.generation } : {}),
        }
      : undefined;
  const outboundText = [switchNote, guarded.text]
    .filter((s): s is string => s !== null)
    .join("\n\n");

  // 飞书镜像去重(2026-08-22,Task 9b):Rust 的 user_message_committed
  // 事件可能在 llm_chat invoke resolve 之前到达 listener,无法靠
  // 「invoke 返回后注册桥」去重。在调 llmChat 前登记 pending 标记,
  // listener 凭此识别「桌面自己发的」并跳过(已乐观上屏),未命中的
  // 按渠道(飞书)来源补用户气泡。content 用 wire 上的 outboundText。
  // 2026-09-15(Phase 0-C):绑定前缀下沉 Rust 后,Rust 的 committed
  // content = 「前缀 + \n\n + outboundText」(前缀在 Rust 侧拼接),
  // 登记的仍是不含前缀的 outboundText —— listener 的
  // consumePendingUserCommit 对「登记内容 = 事件内容的 "\n\n" 后缀」
  // 形态做兜底命中(见 llmEventListener.ts 该函数注释)。Rust 二次
  // guard 在正常路径下是 no-op(前端已 aggressive scrub)。已知边角:
  // switchNote 叠加 32KiB 截断文本会让 Rust 二次截断 → 内容不等 →
  // 该 turn 用户气泡重复一条(可接受,上报为已知限制)。
  markPendingUserCommit(conversationId, outboundText, turnId);

  // 工作目录与输入同时固定，不随焦点或活动终端漂移。
  const chatWorkspace = ordinaryUserTurn ? state.chatWorkspace ?? undefined : undefined;
  // 原生 Codex 档位严格受后端 `native_capabilities_enabled` 能力标志与普通桌面用户回合双重门控；
  // 标志为 false/未就绪或非普通回合时不透传未生效权限档位，且 ReadOnly 下强制关闭外部生态。
  const nativeCodexControls =
    ordinaryUserTurn && state.codexRuntimeStatus?.native_capabilities_enabled === true
      ? {
          codexPermissionMode: state.codexPermissionMode,
          codexCollaborationMode: state.codexCollaborationMode,
          codexReasoningEffort: state.codexReasoningEffort,
          codexAllowExternalEcosystem:
            state.codexPermissionMode === "read_only"
              ? false
              : state.codexAllowExternalEcosystem,
        }
      : {};

  // Call Rust; events drive the actual message display
  // Codex 在提交后确认。IPC 拒绝时还须检查提交事件，防止重复派发。
  start.dispatchedConversationId = conversationId;
  if (pending) {
    // 只有这次普通用户提交的确切回执才能解除首发约束。预检和自动回合不领票。
    useStore.setState({ pendingChatThread: { ...pending, attempt: { turnId, ownerViewId: recovery.owner_view_id } } });
  }
  saveRecoveryTicket(recovery);
  // 恢复票据与 sessionStorage 同 tick 生效，必须同步把最新 chatSessionId /
  // currentConversationId / 用户消息刷入 localStorage，防止未满 500ms 防抖窗口时
  // WebView reload 回水旧会话而拒绝恢复。
  flushPersistedState();
  return llmChat(conversationId, outboundText, {
    // provider 身份字段(model/reasoningModel/thinking/apiKey/baseUrl/
    // scrubLevel/useBuiltinChat/maxContextMessages/locale)由
    // buildChatOptions 统一构造(2026-09-22,Phase 1-c;llmDecide 共用
    // 同一份,两处永不漂移)。传 turn 入口快照 state —— 在途 turn 不随
    // 中途改设置/切 locale 变化(与 chatSessionIdSnapshot 同语义);
    // Round-138 的「内置模式不上发残留 api_key」口径也在 helper 内。
    ...buildChatOptions(state),
    ...nativeCodexControls,
    // 自动感知扩大到完整读屏时仍须恒 Strict,不改变用户手动回合档位。
    ...(readOnlyReport ? { scrubLevel: "aggressive" } : {}),
    // 2026-10-02 粘贴图片:与 tasks/schedules 并列的外层字段(不进
    // buildChatOptions/providerOptionsWire —— 那是 provider 身份字段
    // 专用);wire 的 snake_case 映射与前缀剥离在 llmClient.llmChat。
    // host 回合已强制清空(见 outboundImages 计算)。
    images: outboundImages,
    // Rust 端 debug capture 写盘依赖这两个字段。chatSessionId 必须
    // 用 turn 启动时的 snapshot(同 recordEvent 的理由)—— 用户可能
    // 在 turn 进行中点「新会话」切走,固化在 runAgent 入口的 snapshot
    // 才是这次 turn 真正归属的 session。
    chatSessionId: chatSessionIdSnapshot,
    resumeFingerprint: pending?.resumeFingerprint ?? undefined,
    coordinationContext: messageKind === "host" ? undefined : selectedThreadWorkContext(chatSessionIdSnapshot),
    sourceEvent: {
      event_id: userMsgId,
      observed_at: new Date(sourceObservedAt).toISOString(),
    },
    debugCapture: state.debugCapture,
    // 2026-10-24(review 轮 4 阻塞项):本回合身份(listener 侧 setTurnContext
    // 铸造的 turnId)上行到 Rust —— Rust 原样挂在提案事件上回传,前端据此
    // 把提案**精确**归位到产出它的那一次回合。仅靠「事件 ts 之前最后一个
    // 回合窗口」推断不够:inline 回合被中止(⏹)后同会话又起了普通回合,
    // 被中止回合的迟到提案(ts 更晚)会被算到新回合头上 → inline 产物漏进
    // Chat 屏。
    turnId,
    inlineOptimizeAttemptId: activeInlineAttemptId,
    // 任务清单快照:每次 turn 把当前 tasks 透传给 Rust 的 task_list
    // 只读工具,让 agent 能回答绕过本地意图门(taskIntent.ts)的
    // 「有哪些待办」类问题。投影字段与归档过滤口径见 taskSnapshotItems
    // (v50 起 folder 投影还原,与 IM 渠道同步共用同一实现)。
    tasks: taskSnapshotItems(state.tasks, state.taskFolders),
    // v41(2026-09-02 schedule_manage):定时任务快照,每次 turn 透传给
    // Rust 的 schedule_manage 工具 —— list 分支的数据源;mutation
    // (remove / set_enabled)按 id 引用,所以带 id(与 tasks 刻意不带
    // 不同)。可选字段 undefined 不上 wire(JSON 序列化丢弃,对齐 Rust
    // None);enabled 显式 === true 归一(脏真值 fail-closed,同
    // in_progress 惯例)。
    schedules: state.schedules.map((s) => ({
      id: s.id,
      prompt: s.prompt,
      kind: s.kind,
      interval_minutes: s.intervalMinutes,
      daily_time: s.dailyTime,
      enabled: s.enabled === true,
      last_run_at: s.lastRunAt,
      run_count: s.runCount,
      max_runs: s.maxRuns,
    })),
    // 任务队列快照(2026-09-21 v50):task_queue 工具 list 的数据源,
    // 带 id(report 按 item_id 引用),全量投影口径见 queueSnapshotItems。
    queue_snapshot: queueSnapshotItems(state.todoList),
    queue_item_ids: queueItemIdsSnapshot,
    // coding 模式总闸(2026-08-17):开关关时 Rust 不注册
    // terminal_write,chat 无法向 coding agent tab 写输入;监控
    // (通知卡片 / Agent 工作台)是只读链路,不受影响。快照语义同
    // chatSessionId —— 在途 turn 不随中途扳动开关改变,下一 turn 生效。
    codingMode: state.codingMode && !readOnlyReport,
    readOnlyReport: readOnlyReport === true,
    // host 自动回合标记(2026-09-06,H1 修复):messageKind === "host"
    // 的自动回合(定时任务 / 授权补回合)置 true ——
    // Rust 注册点发现本 conv 有 IM 渠道在途回合时不抢(不 signal-prev),
    // 返回 `host_turn_skipped:` 前缀 Err,由下方 catch 静默放弃。
    // 普通用户回合恒 false(行为与旧版一致)。
    hostTurn: messageKind === "host",
    // IM 镜像降噪 ①(2026-10-07):host 回合把 guarded 摘要上 wire
    // (Rust UserMessageCommitted.display_content → IM UserEcho 只回显
    // 摘要);普通回合的可见正文单独登记，交接时不带随请求拼接的上下文。
    displayContent: messageKind === "host" ? guardedDisplayText : undefined,
    visibleUserText: ordinaryUserTurn ? guarded.text : undefined,
    // IM 镜像降噪 ②(2026-10-07):显式 host 回合(如时机询问)可携带
    // 事件标记,Rust 确认本回合扇出到镜像
    // 后消费掉同 (tab, kind) 的延迟通知,不再「通知 + 镜像」双发。
    interactionNotice: messageKind === "host" ? interactionNotice : undefined,
    // 活动 workspace 的 cwd，缺省不发送。
    chatWorkspace,
    // must_reply(2026-09-29 复审 #3,spec §1.5):「给用户看的」host 回合
    // (时机询问 / 手动汇报 / 定时触发)置 true —— Rust 确认静默后纠偏
    // 重试一次;缺省 / false = host 回合可静默(监控通知等)。
    mustReply: mustReply === true,
    // /agents 绑定目标(2026-09-15,Phase 0-C):结构化快照,绑定前缀由
    // Rust 组装(见上方 agentTarget 注释);未绑定 → undefined 不上 wire。
    agentTarget,
  })
    .then((result): RunAgentOutcome => {
      const queuedWithoutChat = result === "coordination:queued_without_chat";
      if (queuedWithoutChat || result === "coordination:duplicate") {
        abandonFailedTurnWindow(turnId);
        if (generation === turnGeneration && myStreamingTicket === streamingTicket) {
          releaseTurnContext(conversationId);
        }
        // 停止只结束 Chat 等待，不能撤回已经排队的工作项。回执归属以当前会话中仍可见的原消息为准。
        const latest = useStore.getState();
        if (queuedWithoutChat && latest.chatSessionId === chatSessionIdSnapshot &&
            latest.messages.some((message) => message.id === userMsgId && !message.hiddenInChat)) {
          latest.pushMessage({
            role: "system", kind: "warning", content: i18n.t("chat:work.ownerInput.queuedWithoutChat"),
          });
          flushPersistedState();
        }
        if (myStreamingTicket === streamingTicket) {
          resetStreamingAfterFailedStart(!readOnlyReport);
        }
      } else if (pending && typeof result === "string" && result.length > 0) {
        confirmChatThread(recovery);
      }
      return "started";
    })
    .catch((err: unknown): RunAgentOutcome => {
    const failureState = useStore.getState();
    const sessionStillCurrent = failureState.chatSessionId === chatSessionIdSnapshot;
    const turnStillOwned = generation === turnGeneration && myStreamingTicket === streamingTicket;
    if (ordinaryUserTurn && sessionStillCurrent
        && failureState.messages.some((message) => message.id === userMsgId && message.rustMessageId)) {
      // 该消息已收到 Rust 的提交事件。迟到的 IPC 错误不能让用户重复派发。
      return "started";
    }
    // 回合未真正开始(前置拒绝):无前端兜底登记可撤(见上,I2 起结局
    // 由 Rust 专用事件携带),这里只剩回合窗口的精确作废。
    // 回合从未真正开始 → 废弃它登记的回合窗口(2026-10-24 review 阻塞项)。
    // 入口 setTurnContext 已经把窗口登记上,但 llm_chat 在 Rust 注册点被拒
    // (host_turn_skipped / entitlement / 参数校验失败)时回合没有产物;
    // 窗口若留着,同会话后续的 IM / 聊天提案会被误判成「那次 inline 回合
    // 的产物」→ 吞进设置页、从 Chat 消失(违反 I2:聊天入口提案必须可见)。
    // 被用户中止的回合**可能**走到这里(⏹ 之后旧 invoke 才 reject):中止
    // 的窗口须保留给迟到提案归位 —— abandonFailedTurnWindow 按窗口上的
    // aborted 标记跳过它(标记由 clearTurnContext 打)。
    // 按回合身份精确作废(阻塞项 2):只作废本回合那一条,同毫秒里起的
    // 另一次 inline 回合的窗口不受影响。
    abandonFailedTurnWindow(turnId);
    // Coerce non-Error values (Tauri may reject with `{ kind, message }`,
    // a bare string, or undefined for serde failures on the wire format).
    // Without this, a snake_case/camelCase mismatch in llmClient.ts renders
    // as "启动失败: undefined" and we lose the diagnostic.
    const detail =
      err instanceof Error
        ? err.message
        : typeof err === "string"
          ? err
          : (() => {
              try {
                return JSON.stringify(err);
              } catch {
                return String(err);
              }
            })();
    const codexRuntimeCode =
      parseCodexRuntimeErrorCode(err) ?? parseCodexRuntimeErrorCode(detail);

    // 2026-09-06(H1 修复):host 自动回合让位于 IM 在途回合 —— Rust
    // llm_chat 注册点(turn_origins + host_turn)发现本 conv 的在途回合
    // 来自 IM 渠道时不抢,返回此前缀 Err。静默跳过:不 toast、不当错误
    // banner 进 chat;只需复位入口置位的 llmStreaming。返回值归 "busy"
    // (conv 忙语义):schedules 不推进 lastRunAt,等下一 tick。console 留
    // 一行 info 供排查(不是故障,不打 error)。必须在 entitlement /
    // generic 分支之前拦截。
    if (typeof detail === "string" && detail.startsWith("host_turn_skipped:")) {
      // eslint-disable-next-line no-console
      console.info("[runAgent] host turn skipped (IM turn in flight)");
      // review round-4 I-1:撤回乐观上屏。预检(llm_conv_busy)只覆盖
      // 「查询时 IM 已在跑」的常见路径;IM 回合在预检后、invoke 前注册的
      // 毫秒级 TOCTOU 窗口仍会走到这里 —— banner 留着就是「正在让 AI
      // 继续…」的假承诺。audit user-input 是 append-only JSONL 无法
      // 撤回,该窗口的幽灵记录为刻意接受的残留(如实记录了「尝试过」,
      // 系统性放大已由预检压到零)。
      useStore
        .getState()
        .removeMessages(
          truncationNoticeId ? [userMsgId, truncationNoticeId] : [userMsgId],
        );
      // review round-5 I-2:撤回还必须释放 listener 的 turn 上下文 ——
      // 本回合在 Rust 注册点被拒、从未真正开始,但入口 setTurnContext
      // 已把 listener 置成 active-turn 态;不释放的话同 conv 的在途 IM
      // 回合事件会以 active-turn 态穿过滤网,assistant-turn / reasoning /
      // tool-call 审计全部落进桌面会话 JSONL(自然态刻意不记这些)。
      // releaseTurnContext 回「自然态」而非 clearTurnContext 的 lockdown
      // (后者置 drop 闸,会把在途 IM 回合的镜像事件全部丢掉)。
      // 代际已变(invoke 窗口内被 ⏹ / 新会话废弃)时上下文归新回合
      // (stopAgent 清过 + 新 setTurnContext),绝不能动。
      // review round-6 M-1:release 与下方 streaming 复位同享票据门 ——
      // 票据易手而代际不变的路径存在(同 conv 外部回合的 chat_finished
      // 复位 streaming 后 —— 2026-10-25 校准:该复位**只在
      // `currentTurn === null` 时发生**,见 llmEventListener.ts
      // `ownsGlobalTurnState` —— 用户秒发让新回合同 conv 领票起步,
      // setTurnContext 已覆盖
      // currentTurn);此处只挂代际门会把新回合的上下文置 null,整轮
      // assistant-turn / tool-call / reasoning 审计静默缺失。票据已
      // 易手 ⟹ 上下文已归新回合,跳过恒安全。
      if (
        generation === turnGeneration &&
        myStreamingTicket === streamingTicket
      ) {
        releaseTurnContext(conversationId);
      }
      // 流式标记同理(review round-5 I-1):票据易手 = 已归新回合。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      return "busy";
    }

    // 绑定远端的普通消息也由本机 Codex 提交。仅撤回仍归本回合的未提交投影，
    // 并与派发前的同步落盘配对，避免立即重载时恢复已拒绝的用户气泡。
    const staleRemote = typeof detail === "string" && detail.startsWith("stale_remote_target:");
    const isolatedRemote = typeof detail === "string" && detail.startsWith("remote_target_isolated:"); if (turnStillOwned && (ordinaryUserTurn || staleRemote || isolatedRemote || codexRuntimeCode)) releaseTurnContext(conversationId); if (turnStillOwned && sessionStillCurrent && (ordinaryUserTurn || staleRemote || isolatedRemote)) {
      failureState.removeMessages(truncationNoticeId ? [userMsgId, truncationNoticeId] : [userMsgId]);
      flushPersistedState();
    }
    if (staleRemote || isolatedRemote) {
      if (turnStillOwned && sessionStillCurrent) {
        const cur = useStore.getState().agentTarget, sameTarget = Boolean(target && cur && cur.deviceId === target.deviceId && cur.tabId === target.tabId && cur.agentId === target.agentId && cur.generation === target.generation); if (staleRemote && target && (target.deviceId || parseRemotePaneId(target.tabId))) clearStaleGlobalRemoteTarget(target); else if (isolatedRemote && usingGlobalTarget && switchNote && sameTarget && useStore.getState().pendingAgentTargetNote === null) useStore.getState().setPendingAgentTargetNote(switchNote); showToast("error", isolatedRemote ? formatCodexRuntimeError("permission_denied", i18n.t) : i18n.t("chat:commands.peerForwardBadTarget"));
      }
      if (myStreamingTicket === streamingTicket) resetStreamingAfterFailedStart(!readOnlyReport);
      return "failed";
    }

    // Full error to console for debugging; UI banner gets a one-liner.
    // eslint-disable-next-line no-console
    console.error("[runAgent] llmChat rejected:", err);

    // 会话守卫(2026-08-18 review 缺陷 #6):llm_chat invoke 挂起期间用户
    // 可能已切会话(stopAgent + startNewChatSession),旧 turn 的错误
    // banner 不应落入新会话。toast / 登录引导是全局动作,照常执行;
    // 只有 pushMessage 需要按 turn 归属的 session 判定。

    // 2026-10-02 粘贴图片(Task 4 审查 M1):llm_chat 前置校验拒绝的
    // images_* sentinel 前缀(llm_commands.rs validate_images / 内置
    // fail-closed)映射为友好 warning banner —— 防御纵深:正常流程已被
    // Composer 能力闸挡死(粘贴侧不上图 / 发送被禁),这里兜「闸被绕过」
    // 的残余路径,不落入通用「启动失败: images_invalid:…」的裸错文案。
    if (
      typeof detail === "string" &&
      detail.startsWith("images_unsupported_builtin:")
    ) {
      // 票据门控(同 entitlement 分支):invoke 窗口内新回合已领票则不动。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      if (sessionStillCurrent) {
        useStore.getState().pushMessage({
          role: "system",
          content: i18n.t("chat:composer.imagesUnsupportedBuiltin"),
          kind: "warning",
          // 2026-10-22(配置优化内联进设置页):inline 回合的错误横幅同样
          // 不进 Chat 屏(用户正站在 Settings 弹窗里)。
          ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
        });
      }
      return "failed";
    }
    if (typeof detail === "string" && detail.startsWith("images_invalid:")) {
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      if (sessionStillCurrent) {
        useStore.getState().pushMessage({
          role: "system",
          content: i18n.t("chat:composer.imagesInvalid", {
            reason: detail.slice("images_invalid:".length),
          }),
          kind: "warning",
          ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
        });
      }
      return "failed";
    }

    // P1a Task 8:Codex 运行时前置拒绝（`codex_runtime:<code>`）映射为友好
    // warning 横幅；释放入口登记的 turn 上下文/恢复票据/待提交标记，
    // 绝不静默篡改用户所选模型或运行时，且保留 pendingHandoffSummary。
    if (codexRuntimeCode) {
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      if (sessionStillCurrent && turnStillOwned) {
        useStore.getState().pushMessage({
          role: "system",
          content: formatCodexRuntimeError(codexRuntimeCode, i18n.t),
          kind: "warning",
          ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
        });
      }
      return "failed";
    }

    // 2026-08-25 两级门禁后端硬门: Rust `require_login` /
    // `require_paid_access` 失败时 Err 文本以 "entitlement:" 开头。
    // 检测到时给用户 friendly 提示，
    // 不显示 raw error 字符串（"entitlement: not logged in" 对用户没意义）。
    // 切到 Settings 通过 zustand `requestSettingsOpen` flag —— App.tsx
    // 订阅该 flag 翻 true 时调 setSettingsOpen(true)。
    if (typeof detail === "string" && detail.startsWith("entitlement:")) {
      // 票据门控(v2.3.3 review R3,同 R2-4):invoke 挂起窗口内 stopAgent
      // 复位后用户可能已立刻再发新回合 —— 裸复位会误杀其流式标记。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      const reason = detail.replace(/^entitlement:\s*/, "");
      // chat_access_token 的 entitlement: 文本(auth_tauri.rs)——
      // "not logged in"(NoEntry,无 token)/ "subscription expired"(403)/
      // "session expired"(401 + 清理成功,最常见)/ "session rotated"(跨进程
      // 并发 rotate,重试一次即可)。全部落入"请联系客服"兜底会误导用户。
      // Rust 文本全小写,匹配区分大小写。
      // 2026-08-04 review minor #7:transient 错误(keychain Deny/锁定)**不带**
      // entitlement: 前缀,走下方独立的 keychain transient 分支 —— 故本分支
      // 不再有 keychain 文本(删除死分支 "keychain get refresh")。
      // 2026-09-06 门禁优化:全部走 i18n(原 4 条硬编码中文收编);付费门
      // 错误按 Rust 带出的 feature= 分流 —— 内置模型(builtin_chat)给
      // 「续费或切自有模型」双路径(已登录 BYOK 可继续聊),其余
      // feature(remote 等)维持订阅引导。
      const friendly = entitlementFriendlyText(detail);
      // Round-138:登录过期类错误 = 缓存命中的 access_token 可能已被服务端
      // 作废(provider 侧 401 不会回流到 chat_access_token 的 refresh 路径,
      // 不清缓存的话死 token 会在 10min TTL 内反复命中)。清缓存让下次
      // 重试走 refresh 拿新 token;失败则继续走登录引导。
      // AA5: Rust 网关与刷新器已在 401/失权发生点按被拒 token 精确 CAS 清理缓存，
      // 前端迟到错误不再调用无参 auth_clear_chat_token_cache，避免误清已轮换的新凭据。
      void import("./toast").then(({ showToast }) => {
        showToast("warning", friendly);
      });
      if (sessionStillCurrent) {
        useStore.getState().pushMessage({
          role: "assistant",
          content: friendly,
          // inline 回合(设置页「分析配置」)的启动失败横幅不进 Chat 屏。
          ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
        });
      }
      // 通知 App.tsx 打开 Settings（仅 session rotated 属瞬时可重试错误，不强拉设置页）。
      const openSettings = !reason.startsWith("session rotated");
      if (openSettings) {
        void import("./auth").then(({ useAuth }) => {
          useAuth.getState().setRequestSettingsOpen(true);
        });
      }
      return "failed";
    }

    // 2026-08-04:keychain 临时故障(Deny / 锁定,Rust chat_access_token 返回
    // 不带 entitlement: 前缀的 "keychain get refresh (transient): …",见
    // auth_tauri.rs)—— 不是登录问题:不清 chat token 缓存、不引导 Settings,
    // 给友好提示(此前落入 generic 分支渲染 "启动失败: …OSStatus…" 对用户
    // 无意义)。
    if (
      typeof detail === "string" &&
      detail.startsWith("keychain get refresh (transient)")
    ) {
      // 票据门控(v2.3.3 review R3,同 R2-4):invoke 挂起窗口内 stopAgent
      // 复位后用户可能已立刻再发新回合 —— 裸复位会误杀其流式标记。
      if (myStreamingTicket === streamingTicket) {
        resetStreamingAfterFailedStart(!readOnlyReport);
      }
      // W5(2026-08-25):文案平台化 —— Windows 的 Credential Manager
      // 无「系统弹窗允许」概念(见 platform.ts::keychainTransientText)。
      const friendly = keychainTransientText();
      void import("./toast").then(({ showToast }) => {
        showToast("warning", friendly);
      });
      if (sessionStillCurrent) {
        useStore.getState().pushMessage({
          role: "assistant",
          content: friendly,
          // inline 回合(设置页「分析配置」)的启动失败横幅不进 Chat 屏。
          ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
        });
      }
      return "failed";
    }

    // 票据门控(v2.3.3 review R3,同 R2-4):invoke 挂起窗口内 stopAgent
    // 复位后用户可能已立刻再发新回合 —— 裸复位会误杀其流式标记。
    if (myStreamingTicket === streamingTicket) {
      resetStreamingAfterFailedStart(!readOnlyReport);
    }
    // Round-138 review round-1:provider 侧 /chat 401 曾在此清缓存,但
    // llm_chat invoke 在 tokio::spawn 后立即 resolve —— provider 错误
    // 永远走 chat_finished 事件而非 invoke rejection,此分支不可达
    // (review 实证:可达的 rejection 文本全部不含「登录已过期」)。
    // 真正的清缓存 wiring 在 llmEventListener.ts 的 chat_finished error
    // 分支。
    if (sessionStillCurrent) {
      // Phase 3 Task 5:统一 resolver 的固定哨兵(model_provider_not_found /
      // model_provider_chat_no_endpoint / model_provider_chat_model_unavailable
      // / oauth_expired / oauth_not_logged_in / model_provider_no_api_key /
      // oauth_not_startable …)经 localizeChatError 本地化 —— 裸哨兵上屏
      // 即露英文。非哨兵文本原样进 banner(旧行为逐字不变;
      // localizeChatError 未命中时返回原文)。与 chat_finished 的运行期
      // 错误路径共用同一入口(review I3)。
      const localized = localizeChatError(detail || "(unknown error)", i18n.t);
      useStore.getState().pushMessage({
        role: "assistant",
        // 2026-09-07(review round-2 E2):迁 chat:finishBanner.startFailed
        // (zh 文案与原硬编码逐字节一致),en 用户不再看到中文 banner。
        content: i18n.t("chat:finishBanner.startFailed", {
          error: localized,
        }),
        // 2026-10-22(配置优化内联进设置页,review F3):inline 回合(设置页
        // 「分析配置」)的启动失败横幅**不进 Chat 可见消息流** —— 用户正
        // 站在 Settings 弹窗里,横幅落在 Chat 面板上等于把错误说给一个
        // 看不到它的人听。CHANGELOG 声称「该回合产生的全部消息(…错误与
        // warnings banner)打 hiddenInChat 标记」,此前漏了 runAgent 侧
        // 这一条。
        ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
      });
    }
    return "failed";
  });
  } finally {
    releaseImageBudgetReservation();
  }
}

export function stopAgent(): void {
  // 用户主动停止也取消尚未发送的感知汇报,不能靠收尾沿立刻重新锁住输入。
  clearCodingReports();
  const local = desktopStart;
  desktopStart = null;
  const recovered = local ? null : getRecoveredDesktopTurn();
  clearRecoveryTicket();
  releasePendingDesktopTurn();
  // 无条件递增 turn 代际 —— 即使 currentConversationId 为空
  // (runAgent 正卡在 await llmNewConversation() 窗口)也要让那个
  // in-flight turn 在 await 返回后自检退出。
  turnGeneration += 1;
  invalidateChatRuntimeSwitch();
  const state = useStore.getState();
  const conversationId = state.currentConversationId;
  // 2026-10-22(review S2-4):inline 回合(设置页「优化配置」)的「已取消」
  // 横幅**不进 Chat 可见消息流** —— 用户正站在 Settings 弹窗里,横幅
  // 落在 Chat 面板上等于把消息说给一个看不到它的人听。runAgent 侧 5 类
  // 错误 / 警告横幅都按 inlineOptimizeAgent 打了标,唯独这两处中止横幅
  // 漏了。此刻 clearTurnContext() 还没调用,读到的就是被中止的回合。
  const inlineOptimizeAgent = getCurrentInlineOptimizeAgent();
  if (local && !local.dispatchedConversationId) {
    // 尚未派发时只处理本地起跑，不撤销同会话 IM、handoff 或工具状态。
    state.pushMessage({
      role: "system",
      content: i18n.t("chat:finishBanner.aborted"),
      kind: "info",
      ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
    });
    notifyInlineOptimizeTurnAborted();
    state.setLLMStreaming(false);
    return;
  }
  const dispatch = local?.dispatchedConversationId
    ? { conversationId: local.dispatchedConversationId, sessionId: local.sessionId, turnId: local.turnId }
    : recovered;
  // 预检取消后会话仍在，连续按停止不会再清理该会话。
  if (conversationId && !state.llmStreaming && !dispatch) return;
  // P1a Task 8:中止对话时清理未消费的切换交接摘要与延迟 Codex 会话重置标记，
  // 防止陈旧上下文或状态泄漏到后续新会话。
  if (state.pendingHandoffSummary !== null) {
    state.setPendingHandoffSummary(null);
  }
  if (dispatch?.sessionId === state.chatSessionId && dispatch.conversationId === conversationId) {
    void llmAbort(dispatch.conversationId, dispatch.turnId);
  }
  if (conversationId) {
    // 先把 in-flight tool cards 翻成 "已停止" —— Rust 端 run_shell 工具的
    // 4-stage pipeline(stage 3 = run_subprocess)是独立子进程,不在
    // llm_abort 的覆盖范围内,这条 abort 不会自动触发 tool_call_completed。
    // 不主动翻,UI 上的 tool card 就一直停在 "执行中" 绿点,看起来像 hang。
    state.markPendingToolCallsStopped();
    // E23(2026-09-18):取消反馈。Rust 在 abort 生效后发的
    // chat_finished("aborted") 会被 listener 的 drop 闸门吞掉
    // (clearTurnContext 置位,见 llmEventListener.ts),全链路原本没有
    // 「已取消」确认。在这里(与 markPendingToolCallsStopped 同属
    // 「abort 后立即落地的 UI 收敛」)直接上屏一条 info banner。
    // ⏹ 按钮与 Esc(Composer 内 / App 全局)都走本函数,天然一处生效;
    // 同一按键的双重调用因 conv id 已清而自然幂等(不再重复推 banner)。
    state.pushMessage({
      role: "system",
      content: i18n.t("chat:finishBanner.aborted"),
      kind: "info",
      ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
    });
    // 重要: 立刻清掉 listener 的 currentTurn —— 后续从 Rust 端漂回来的
    // text_delta / chat_finished (50ms 批量 + tokio 调度,有时会到得很慢)
    // 会被 installLlmListener 顶部的 per-event conversation_id 过滤拦截
    // (currentTurn 已 null, 走不到审计事件),不会污染下一个 turn 的 store。
    clearTurnContext();
    state.setLLMStreaming(false);
    // 任务队列:⏹ 不发 chat_finished,settle 在此补。
    void import("./handoffDispatch")
      .then((m) => m.settleQueueTurn())
      .catch((e) => console.error("[queue] settle on stop failed", e));
    // 通常停止后另开 conversation。原线程尚未确认首发时，停止宿主回合或取消
    // 未提交的首发不能替用户放弃恢复；下一次发送仍须让宿主核验原指纹。
    const pending = state.pendingChatThread;
    if (!pending || pending === "invalidated" || !pending.resumeFingerprint) state.setCurrentConversationId("");
  } else if (state.llmStreaming) {
    // pre-conversation 窗口(E23,2026-09-18):runAgent 卡在
    // await llmNewConversation() 时 conv id 仍为空,上方 if 块整体跳过,
    // 该 turn 随后由代际闸自检废弃。用户「发送后秒按 Esc」本意就是取消,
    // 同样给取消反馈(否则回合无声结束,与 conv 非空路径不对称)。
    // 空闲态(conv 空且未流式)保持完全 no-op。
    // v2.3.3 review R1:同步清 llmStreaming —— ① 窗口内二次 Esc/⏹
    // 不再重复推 banner(与 conv 非空路径的幂等语义对齐);② Composer
    // 立即恢复可输入(orphan runAgent 由代际闸废弃,不依赖本标志,
    // 其退出路径也会再置一次 false,幂等)。孤儿自检只认 turnGeneration
    // (见本函数头注释),不受此标志影响。
    state.pushMessage({
      role: "system",
      content: i18n.t("chat:finishBanner.aborted"),
      kind: "info",
      ...(inlineOptimizeAgent ? { hiddenInChat: true } : {}),
    });
    state.setLLMStreaming(false);
    // 2026-10-22 review F4-3:pre-conversation 窗口的中止**也要**通知
    // 配置优化状态机 —— 这一分支不调 clearTurnContext(没有会话上下文
    // 要清),inline 回合的 analyzing 相位会永远停在 store 里(设置页按钮
    // 永久禁用),且 outcome="failed" 会被当成「端点不可用」告知用户。
    notifyInlineOptimizeTurnAborted();
  }
}

export { llmChat, llmAbort, llmNewConversation };

// ─── Base URL normalization ────────────────────────────────────────────────
//
// TS mirror of `kaya_core::llm::openai_compatible::normalize_base_url`.
// Every OpenAI-compatible endpoint mounts its API under `/v1`, and the
// SDK (like rig) appends `/chat/completions` to whatever baseURL it is
// given — so a bare `http://localhost:11434` (Ollama's native root)
// would hit `/chat/completions` and 404. Rule: trim, strip a trailing
// `/`, then append `/v1` only when the URL has no path at all. Explicit
// paths (`/v1`, `/api/v1`, ...) are preserved — proxies may mount the
// compat API on a custom path. Settings.save stores the result, and
// every consumer (Rust chat via `OpenAiCompatibleProvider::new`,
// `buildJudgeModel` here) normalizes on read too, so legacy persisted
// values that predate this helper still work.
export function normalizeBaseUrl(raw: string): string {
  const trimmed = raw.trim().replace(/\/+$/, "");
  if (!trimmed) return "";
  // "No path" ⇔ nothing after the host[:port] — no '/' following the
  // scheme:// authority. IPv6 literal brackets are part of the
  // authority, so a plain '/' scan is safe.
  const afterScheme = trimmed.includes("://")
    ? trimmed.slice(trimmed.indexOf("://") + 3)
    : trimmed;
  return afterScheme.includes("/") ? trimmed : `${trimmed}/v1`;
}

/**
 * TS mirror of `crates/kaya-core/src/llm/openai_compatible.rs::is_local_base_url`
 * —— 2026-10-17(Phase 3 Task 4)起实现搬到叶子模块 `./localEndpoint`
 * (避免 modelStatus ↔ llm 静态环,见该文件头注释),此处 re-export 保持
 * 既有导入路径与测试 mock 不变。
 */
export { isLocalBaseUrl } from "./localEndpoint";

// ─── Audit judge helpers ──────────────────────────────────────────────────
//
// The audit judge is the only place that still uses Vercel AI SDK v6
// (streamText) — see src/lib/auditEval.ts::evaluateLlmJudge. The main chat
// flow moved to Rust. The judge must always run in thinking mode (auditing
// is a critical behavior, not a user preference) — see SettingsAudit.tsx
// for the user-facing rationale.
//
// buildJudgeModel returns a LanguageModelV2 instance bound to the user's
// configured OpenAI-compatible endpoint, with `reasoningModel` selected.
// If `reasoningModel` is empty we fall back to `model` and warn — same
// fallback shape as the legacy `buildModel` so behavior is consistent.
//
// 可用性(Phase 3 Task 4 裁决 8):judge 经 Rust 应用代理 transport 请求上游,需要真实
// apiKey —— 内置模式(无个人 key)与「空 key 且非本地端点」的 BYOK 都返回
// null。**OAuth 激活** 时即使还残留旧 apiKey 也返回 null:oauth token 只在
// Rust 侧(resolve_bearer 解析),前端拿不到,旧 key 不属于当前认证形态。
// 判定复用 `hasUsableApiKeyCredential`(旧空 key 假设的命名形态),与 8 处
// 聊天凭据闸同源但**语义不同**(聊天闸的 OAuth 分支经 hasUsableChatCredential
// 放行,OAuth 凭据不能喂给仅 API Key 的 judge)。

export function buildJudgeModel(): Parameters<
  typeof import("ai").streamText
>[0]["model"] | null {
  const { provider, baseUrl, apiKey, model, reasoningModel } =
    useStore.getState().llm;
  if (isBuiltinProvider(provider)) {
    // 内置模式(yunhou /chat 代理)没有个人 key,judge 走 OpenAI 兼容
    // 端点必然 401。调用方(SettingsAudit)检测 null 后给出明确提示,
    // 不静默失败。
    return null;
  }
  if (!hasUsableApiKeyCredential({ provider, baseUrl, apiKey })) {
    // 空 key 的非本地端点,或 OAuth 激活(包括仍有残留旧 key):judge 不可用。
    return null;
  }
  const providerModel = createOpenAICompatible({
    name: "kaya",
    baseURL: normalizeBaseUrl(baseUrl),
    apiKey,
    fetch: createJudgeFetch(apiKey),
  });
  let m = reasoningModel;
  if (!m) {
    // eslint-disable-next-line no-console
    console.warn(
      "[buildJudgeModel] reasoningModel 为空,fallback 到 model 字段(" +
        model +
        ")。COT 是否真生效取决于该模型本身是否带 reasoning 通道(如 deepseek-v4-flash)。",
    );
    m = model;
  }
  return providerModel(m);
}

export function judgeProviderOptions(llm: { baseUrl: string }):
  | { openai: { reasoning_effort: "medium" } }
  | undefined {
  // OpenAI 端点透传 reasoning_effort(thinking mode 强制),其它端点(DeepSeek /
  // 自建)走 model-id 切换 —— buildJudgeModel 已选好 reasoningModel,这里
  // 不再额外塞 reasoning_effort。
  if (llm.baseUrl.toLowerCase().includes("api.openai.com")) {
    return { openai: { reasoning_effort: "medium" } };
  }
  return undefined;
}

// ─── 任务清单快照同步(2026-08-22 Task 3)────────────────────────────────
//
// 任务清单快照 → Rust 共享:tasks 引用变化后 1s debounce 推送,手动勾选
// 不发消息时 IM 侧也能查到最新清单。Rust 侧 channel_sync_tasks 写入
// ChannelState.shared_tasks,IM turn 的 task_list 与桌面 TaskPanel 读
// 同一份。
let taskSyncTimer: ReturnType<typeof setTimeout> | null = null;
// StrictMode / HMR 下 boot effect 会跑两次,subscribe 去重防重复注册
// (重复注册会导致一次变更触发两条 debounce 链,双发 invoke)。
let taskSyncStarted = false;
export function startTaskSnapshotSync(): void {
  if (taskSyncStarted) return;
  taskSyncStarted = true;
  useStore.subscribe((s, prev) => {
    // v2.4.0(2026-09-23,Task 9):订阅扩展监听 todoList —— 跨 Agent
    // ToDoList 快照(channel_sync_todos,IM 态势块「待办 N 条」数据源)
    // 与 task 清单共用同一条 debounce 链。
    if (
      s.tasks === prev.tasks &&
      s.taskFolders === prev.taskFolders &&
      s.todoList === prev.todoList
    )
      return;
    if (taskSyncTimer) clearTimeout(taskSyncTimer);
    taskSyncTimer = setTimeout(() => {
      const st = useStore.getState();
      // v50:与 runAgent 快照共用同一投影(归档任务同步过滤,folder
      // 投影名字,IM 与桌面的 task_list 口径一致)。
      void channelSyncTasks(
        taskSnapshotItems(st.tasks, st.taskFolders),
      ).catch((e) => console.warn("[task-sync] push failed", e));
      // v2.4.0(2026-09-23,Task 9):todoList 全量投影复用
      // queueSnapshotItems(与 runAgent 的 queue_snapshot 同口径);
      // 推送失败只 warn 不阻断(快照语义,下次变更自然补推)。
      void channelSyncTodos(queueSnapshotItems(st.todoList)).catch((e) =>
        console.warn("[todo-sync] push failed", e),
      );
    }, 1000);
  });
}

// ─── pane 标签与本机实例序号同步(2026-09-24,分层上下文 v2,spec §3.3)───

/** pane 标签投影:拍平 tabs → panes,project trim 后非空才进 wire(注册表
 *  key = paneId)。2026-11-16(远端实例序号同源):同一条目另携带本机
 *  `instance_number`,让对端侧栏显示同一个 `#N` —— 没有项目标签但有
 *  本机 Agent 的 pane 也必须输出条目;远端来源(origin 非空)的条目一律
 *  不回写本机注册表。 */
export function paneProjectLabels(tabs: TerminalTab[]): PaneLabelEntry[] {
  const out: PaneLabelEntry[] = [];
  for (const t of tabs) {
    for (const [paneId, pane] of Object.entries(t.panes)) {
      const project = pane.project?.trim();
      // 远端实例的 paneId 是 `remote:<device>:<tab>` 合成值,永远不会等于
      // 本机 paneId;origin 守卫在此是防御性的(不为远端事实另建本机序号)。
      // 2026-11-21:序号出投影前再过 narrowInstanceNumber —— 存量条目
      // 被异常状态污染(NaN / 0 / 超安全整数)时省去该段,不进 wire。
      const agent = getRunningAgent(paneId);
      const instanceNumber = agent && !agent.origin ? narrowInstanceNumber(agent.instanceNumber) : undefined;
      if (!project && instanceNumber === undefined) continue;
      out.push({
        tab_id: paneId,
        ...(project ? { project } : {}),
        ...(instanceNumber !== undefined ? { instance_number: instanceNumber } : {}),
      });
    }
  }
  return out;
}

let paneLabelsSyncStarted = false;
let paneLabelsTimer: ReturnType<typeof setTimeout> | null = null;

/** project 标签同步(2026-09-24):boot 立即推一帧(冷启动播种可能
 *  先于后续变更);tabs 引用变化走 1s debounce;agent 出现时重发
 *  (pane_labels_sync 只写注册表已有条目,标签先于条目到达时靠
 *  这次重发回填)。推送失败只 warn(快照语义,下次变更自然补推)。 */
export function startPaneLabelsSync(): void {
  if (paneLabelsSyncStarted) return;
  paneLabelsSyncStarted = true;
  const push = () => {
    const st = useStore.getState();
    void paneLabelsSync(paneProjectLabels(st.terminal.tabs)).catch((e) =>
      console.warn("[pane-labels-sync] push failed", e),
    );
  };
  const schedule = () => {
    if (paneLabelsTimer) clearTimeout(paneLabelsTimer);
    paneLabelsTimer = setTimeout(push, 1000);
  };
  push();
  useStore.subscribe((s, prev) => {
    if (s.terminal.tabs === prev.terminal.tabs) return;
    schedule();
  });
  subscribeRunningAgents(schedule);
}
