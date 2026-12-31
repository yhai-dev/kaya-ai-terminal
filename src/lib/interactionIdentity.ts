import { findPaneById, useStore, type InteractionNotice } from "./store";
import { getRunningAgent, type RunningAgentInfo } from "./runningAgents";
import { answerAgentInteraction, canAnswerAgentInteraction } from "./agentAccess";

// Symbol 不参与 JSON/IPC/persist；通知只在本次运行内携带原实例的身份。
const sourceKey = Symbol("interaction-source");
export interface InteractionSource {
  agent: RunningAgentInfo;
  sessionId?: string;
}
type SourcedNotice = InteractionNotice & { [sourceKey]?: InteractionSource };

export function captureInteractionSource(notice: InteractionNotice, agent?: RunningAgentInfo): InteractionNotice {
  const source = agent?.state === "waiting" && agent.agentId === notice.agent_id
    ? { agent, sessionId: agent.origin ? undefined
      : findPaneById(useStore.getState().terminal.tabs, agent.paneId)?.pane.sessionId }
    : undefined;
  return { ...notice, [sourceKey]: source } as SourcedNotice;
}

export function interactionSource(notice: InteractionNotice): InteractionSource | undefined {
  return (notice as SourcedNotice)[sourceKey];
}

export function sameWaitingDecision(captured: RunningAgentInfo, current?: RunningAgentInfo): boolean {
  return !!current && captured.state === "waiting" && current.state === "waiting"
    && captured.paneId === current.paneId && captured.agentId === current.agentId
    && captured.seq === current.seq
    && captured.origin?.deviceId === current.origin?.deviceId
    && captured.generation === current.generation && captured.waitingToken === current.waitingToken
    && captured.waitingRevision === current.waitingRevision
    && captured.excerpt === current.excerpt
    && captured.options.length === current.options.length
    && captured.options.every((option, i) => option.key === current.options[i].key
      && option.label === current.options[i].label);
}

export function interactionSessionCurrent(source: InteractionSource): boolean {
  return !!source.agent.origin || (!!source.sessionId
    && findPaneById(useStore.getState().terminal.tabs, source.agent.paneId)?.pane.sessionId === source.sessionId);
}

const answering = new Set<string>();

/** 消息历史与抽屉共用单飞；在发往原处理器前复验完整身份。 */
export async function answerCurrentInteraction(source: InteractionSource, key: string): Promise<string | undefined> {
  const captured = source.agent;
  const current = getRunningAgent(captured.paneId);
  if (answering.has(captured.paneId) || !interactionSessionCurrent(source)
    || !sameWaitingDecision(captured, current) || !canAnswerAgentInteraction(current!)
    || !captured.options.some((option) => option.key === key)) return undefined;
  answering.add(captured.paneId);
  try {
    return await answerAgentInteraction(captured.paneId, key);
  } finally {
    answering.delete(captured.paneId);
  }
}
