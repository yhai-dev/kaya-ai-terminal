import { useMemo, useSyncExternalStore } from "react";
import { useShallow } from "zustand/react/shallow";
import { useStore, type Message } from "./store";
import { listRunningAgents, runningAgentsVersion, subscribeRunningAgents, type RunningAgentInfo } from "./runningAgents";
import { answerCurrentInteraction, interactionSource, sameWaitingDecision } from "./interactionIdentity";

export type DecisionCategory = "grant" | "config-edit" | "interaction" | "task-draft" | "schedule" | "config-optimize";
export type PendingDecision =
  | { kind: "waiting"; agent: RunningAgentInfo }
  | { kind: "message"; messageId: string; category: DecisionCategory; paneId?: string };

export function decisionCategory(message: Message): DecisionCategory | undefined {
  if (message.grantRequest?.status === "pending") return "grant";
  if (message.configEditRequest?.status === "pending") return "config-edit";
  if (message.interactionNotice?.status === "pending") return "interaction";
  if (message.taskDraft?.status === "pending") return "task-draft";
  if (message.scheduleRequest?.status === "pending") return "schedule";
  if (message.configOptimizeProposal?.status === "pending") return "config-optimize";
}

export function collectPendingDecisions(agents: readonly RunningAgentInfo[], messages: readonly Message[]): PendingDecision[] {
  const merged = new Set<string>();
  const decisions: PendingDecision[] = [];
  for (const message of messages) {
    let paneId: string | undefined;
    if (message.interactionNotice) {
      const source = interactionSource(message.interactionNotice);
      if (source) {
        const agent = agents.find((candidate) => candidate.paneId === source.agent.paneId);
        if (!sameWaitingDecision(source.agent, agent)) continue;
        merged.add(source.agent.paneId);
        paneId = source.agent.paneId;
      }
    }
    const category = decisionCategory(message);
    if (!category) continue;
    decisions.push({ kind: "message", messageId: message.id, category, ...(paneId ? { paneId } : {}) });
  }
  return [
    ...agents.filter((agent) => agent.state === "waiting" && !merged.has(agent.paneId))
      .map((agent): PendingDecision => ({ kind: "waiting", agent })),
    ...decisions,
  ];
}

// 流式 delta 每个 token 都会重建 messages 数组(只替换正在增长的最后一条),
// 而待决判定只看卡片状态字段。用对象身份缓存「这条消息是否可能带待决卡片」,
// 让逐 token 的重扫退化成指针 + WeakMap 命中;状态变化必定换消息对象
// (store 的 updateMessage / setMessages 都是不可变更新),缓存不会陈旧。
const candidacy = new WeakMap<Message, boolean>();

function isDecisionCandidate(message: Message): boolean {
  const cached = candidacy.get(message);
  if (cached !== undefined) return cached;
  const candidate = !!(decisionCategory(message) || message.interactionNotice);
  candidacy.set(message, candidate);
  return candidate;
}

// 同一份 messages 快照会被多个订阅者(App / 抽屉)重复取,按数组身份复用结果
// (命中即零读取)。
const candidatesBySnapshot = new WeakMap<readonly Message[], Message[]>();

/** 上一份快照 + 其候选下标(升序),用于增量复用未变前缀。 */
let previousSnapshot: { messages: readonly Message[]; indices: number[] } | null = null;

/** 纯投影:hook 的 selector 与回归共用。
 *
 * 流式 delta 只替换末尾消息(其余槽位保持同一对象),所以先按身份求
 * 「未变公共前缀」—— 前缀里旧快照已判定的候选原样复用、不再检查消息字段,
 * 只对变化后缀跑判定。插入 / 删除 / 换位让前缀在第一个不同处断开,退化为
 * 「从该处起全扫」,仍然正确。数组长度固定时前缀比较的代价是每槽一次指针
 * 比较(没有字段读取、不分配),真正的判定成本只落在变化后缀上。 */
export function pendingCandidates(messages: readonly Message[]): Message[] {
  const cached = candidatesBySnapshot.get(messages);
  if (cached) return cached;
  const previous = previousSnapshot;
  const total = messages.length;
  const indices: number[] = [];
  const candidates: Message[] = [];
  let index = 0;
  // 断点处已读到的消息:交给后缀判定,避免同一槽位读两次。
  let current: Message | undefined;
  if (previous) {
    const limit = Math.min(previous.messages.length, total);
    while (index < limit) {
      current = messages[index]!;
      if (previous.messages[index] !== current) break;
      index += 1;
      current = undefined;
    }
    for (const candidateIndex of previous.indices) {
      if (candidateIndex >= index) break;
      indices.push(candidateIndex);
      candidates.push(previous.messages[candidateIndex]!);
    }
  }
  if (current !== undefined) {
    if (isDecisionCandidate(current)) {
      indices.push(index);
      candidates.push(current);
    }
    index += 1;
  }
  for (; index < total; index += 1) {
    const message = messages[index]!;
    if (isDecisionCandidate(message)) {
      indices.push(index);
      candidates.push(message);
    }
  }
  previousSnapshot = total === 0 ? null : { messages, indices };
  candidatesBySnapshot.set(messages, candidates);
  return candidates;
}

export function usePendingDecisions(): PendingDecision[] {
  const version = useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  const messages = useStore(useShallow((state) => pendingCandidates(state.messages)));
  return useMemo(() => collectPendingDecisions(listRunningAgents(), messages), [version, messages]);
}

export function decisionPayload(message: Message) {
  return message.taskDraft ?? message.grantRequest ?? message.configEditRequest
    ?? message.configOptimizeProposal ?? message.scheduleRequest ?? message.interactionNotice;
}

const responding = new WeakSet<object>();
export async function runMessageDecision(message: Message, action: () => void | Promise<void>): Promise<void> {
  const payload = decisionPayload(message);
  const current = useStore.getState().messages.find((candidate) => candidate.id === message.id);
  if (!payload || !current || decisionPayload(current) !== payload || !decisionCategory(current) || responding.has(payload)) return;
  responding.add(payload);
  try {
    await action();
  } finally {
    responding.delete(payload);
  }
}

export async function answerWaitingDecision(captured: RunningAgentInfo, key: string, sessionId?: string): Promise<void> {
  await answerCurrentInteraction({ agent: captured, sessionId }, key);
}
