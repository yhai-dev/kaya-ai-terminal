// 同机/跨机的薄接入层：只做寻址与既有操作适配，不持有任务或调度状态。
import i18n from "i18next";
import { isTerminalOnlyAgent } from "./antigravity";
import { interactionAnswer } from "./tauri";
import { getRunningAgent, parseRemotePaneId, type RunningAgentInfo } from "./runningAgents";
import { listPeerDevices } from "./peerSync";
import { peerAgentRead, peerInteractionAnswer } from "./peer";
import { entitlementFriendlyText, isEntitlementError } from "./auth";

const V2_ERROR_KEY_MAP: Record<string, string> = {
  access_denied: "peer_agent_denied",
  out_of_scope: "peer_agent_denied",
  stale_instance: "peer_agent_stale",
  busy: "peer_agent_busy",
  bad_request: "peer_agent_bad_request",
  ambiguous: "peer_agent_ambiguous",
  internal: "peer_agent_failed",
};

function accessError(error: unknown): Error {
  const raw = error instanceof Error ? error.message : String(error);
  if (isEntitlementError(error)) {
    return new Error(entitlementFriendlyText(raw));
  }
  const mapped = V2_ERROR_KEY_MAP[raw] ?? raw;
  const key = `chat:agentAccess.errors.${mapped}`;
  const message = i18n.t(key);
  return new Error(
    message === key || message === `agentAccess.errors.${mapped}`
      ? i18n.t("chat:agentAccess.errors.peer_agent_failed")
      : message,
  );
}

function remoteAccess(paneId: string) {
  const target = parseRemotePaneId(paneId);
  const agent = getRunningAgent(paneId);
  if (!target || !agent?.origin || agent.origin.deviceId !== target.deviceId || !agent.generation) {
    throw new Error(i18n.t("common:agentsSidebar.remoteGone"));
  }
  const device = listPeerDevices().find((d) => d.device_id === target.deviceId);
  if (device?.incompatible_version) {
    throw new Error(i18n.t("chat:agentAccess.upgradeRequired"));
  }
  if (!device?.online) {
    throw new Error(i18n.t("chat:agentAccess.offline"));
  }
  return { ...target, agent, generation: agent.generation };
}

/** 远程仅呈现当前实例的可执行选项；仅 accessMode === "control" 时允许应答确认菜单。 */
export function canAnswerAgentInteraction(agent: RunningAgentInfo): boolean {
  return !agentInteractionUnavailableReason(agent);
}

export function agentInteractionUnavailableReason(agent: RunningAgentInfo): string | undefined {
  if (isTerminalOnlyAgent(agent.agentId)) return i18n.t("chat:agentAccess.useNativeTerminal");
  if (!agent.origin) return undefined;
  const device = listPeerDevices().find((d) => d.device_id === agent.origin!.deviceId);
  if (device?.incompatible_version) return i18n.t("chat:agentAccess.upgradeRequired");
  if (!device?.online) return i18n.t("chat:agentAccess.offline");
  if (agent.accessMode !== "control") {
    return i18n.t("chat:agentAccess.observeOnly", {
      defaultValue: i18n.t("chat:agentAccess.errors.peer_agent_denied"),
    });
  }
  if (!agent.generation || !agent.waitingToken || agent.state !== "waiting") {
    return i18n.t("chat:agentAccess.staleInteraction");
  }
  return undefined;
}

export async function answerAgentInteraction(paneId: string, key: string): Promise<string> {
  const instance = getRunningAgent(paneId);
  if (instance && isTerminalOnlyAgent(instance.agentId)) {
    throw new Error(i18n.t("chat:agentAccess.useNativeTerminal"));
  }
  if (!parseRemotePaneId(paneId)) return interactionAnswer(paneId, key);
  const { deviceId, tabId, agent, generation } = remoteAccess(paneId);
  const reason = agentInteractionUnavailableReason(agent);
  if (reason) {
    throw new Error(reason);
  }
  const option = agent.options.find((opt) => opt.key === key);
  if (!/^[1-9]$/.test(key) || !option) {
    throw new Error(i18n.t("chat:agentAccess.staleInteraction"));
  }
  await peerInteractionAnswer({
    deviceId,
    paneId: tabId,
    agentId: agent.agentId,
    generation,
    waitingToken: agent.waitingToken!,
    key,
  }).catch((error: unknown) => {
    throw accessError(error);
  });
  return option.label || key;
}

export async function readRemoteAgentOutput(
  paneId: string,
  mode: "screen" | "report" = "screen",
): Promise<string> {
  const { deviceId, tabId, agent, generation } = remoteAccess(paneId);
  const res = await peerAgentRead({
    deviceId,
    paneId: tabId,
    agentId: agent.agentId,
    generation,
    mode,
  }).catch((error: unknown) => {
    throw accessError(error);
  });
  const current = remoteAccess(paneId).agent;
  if (current.agentId !== agent.agentId || current.generation !== agent.generation) {
    throw new Error(i18n.t("common:agentsSidebar.remoteGone"));
  }
  return res.text;
}
