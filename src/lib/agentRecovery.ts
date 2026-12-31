import i18n from "i18next";
import { ANTIGRAVITY_CLI_ID } from "./antigravity";
import { agentsList, type AgentInfo } from "./agents";
import { askConfirm } from "./confirmDialog";
import { getRunningAgent } from "./runningAgents";
import { findPaneById, useStore, type TerminalPane } from "./store";
import { appendAppLog, shellInputIdle, writeAgyResume, writeToShell } from "./tauri";
import { WRITE_DOMAIN_BUSY_ISOLATED_CODE } from "./writeDomainCodes";

export type AgentResumeResult =
  | { kind: "submitted"; agentId: string }
  | { kind: "cancelled" }
  | { kind: "rejected"; reason: "unavailable" | "changed" | "write-failed"; quarantined?: true };

interface ResumeSnapshot {
  sessionId: string;
  cwd: string;
  lastAgentId: string;
}

interface InFlightResume {
  identity: string;
  pending: Promise<AgentResumeResult>;
}

const inFlight = new Map<string, InFlightResume>();

export function resumableAgentFromCatalog(
  agentId: string,
  catalog: readonly AgentInfo[] | null,
): AgentInfo | undefined {
  const agent = catalog?.find((entry) => entry.id === agentId);
  return agent?.installed && agent.runtime_visible === true && agent.resume_command?.trim()
    ? agent
    : undefined;
}

function currentAlivePane(paneId: string): TerminalPane | undefined {
  const pane = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane;
  return pane?.status === "alive" && pane.sessionId ? pane : undefined;
}

function snapshotOf(pane: TerminalPane): ResumeSnapshot | undefined {
  return pane.lastAgentId
    ? { sessionId: pane.sessionId, cwd: pane.cwd, lastAgentId: pane.lastAgentId }
    : undefined;
}

function unchanged(pane: TerminalPane | undefined, expected: ResumeSnapshot): boolean {
  return pane !== undefined
    && pane.sessionId === expected.sessionId
    && pane.cwd === expected.cwd
    && pane.lastAgentId === expected.lastAgentId;
}

function logRejection(
  paneId: string,
  reason: "unavailable" | "changed" | "write-failed",
): void {
  void appendAppLog("agent-recovery", "info", {
    paneId: paneId.slice(0, 8),
    reason,
  }).catch(() => {});
}

async function performResume(paneId: string): Promise<AgentResumeResult> {
  const initial = currentAlivePane(paneId);
  const before = initial && snapshotOf(initial);
  if (!before || getRunningAgent(paneId) || !(await shellInputIdle(paneId, before.sessionId))) {
    logRejection(paneId, "unavailable");
    return { kind: "rejected", reason: "unavailable" };
  }

  let catalog: Awaited<ReturnType<typeof agentsList>>;
  try {
    catalog = await agentsList();
  } catch {
    logRejection(paneId, "unavailable");
    return { kind: "rejected", reason: "unavailable" };
  }

  const idleAfterCatalog = await shellInputIdle(paneId, before.sessionId);
  if (!idleAfterCatalog || !unchanged(currentAlivePane(paneId), before) || getRunningAgent(paneId)) {
    logRejection(paneId, "changed");
    return { kind: "rejected", reason: "changed" };
  }
  const agent = resumableAgentFromCatalog(before.lastAgentId, catalog.agents);
  if (!agent) {
    logRejection(paneId, "unavailable");
    return { kind: "rejected", reason: "unavailable" };
  }

  const directoryResume = agent.id === ANTIGRAVITY_CLI_ID;
  const confirmed = await askConfirm({
    title: i18n.t(directoryResume ? "terminal:recovery.directoryResume" : "terminal:recovery.resumeTitle"),
    message: i18n.t(directoryResume ? "terminal:recovery.directoryResumeConfirm" : "terminal:recovery.resumeConfirm", {
      agent: agent.display_name,
      cwd: before.cwd,
    }),
    position: "shell-pane-center",
  });
  if (!confirmed) return { kind: "cancelled" };

  if (directoryResume) {
    const fresh = await agentsList().catch(() => null);
    const candidate = resumableAgentFromCatalog(agent.id, fresh?.agents ?? null);
    if (!candidate || candidate.resume_command !== agent.resume_command) {
      logRejection(paneId, "changed");
      return { kind: "rejected", reason: "changed" };
    }
  }
  // 等异步空闲证据回来后再读取 pane。其间目录或会话可能已变。
  const idleAfterConfirmation = await shellInputIdle(paneId, before.sessionId);
  if (!idleAfterConfirmation || !unchanged(currentAlivePane(paneId), before) || getRunningAgent(paneId)) {
    logRejection(paneId, "changed");
    return { kind: "rejected", reason: "changed" };
  }

  try {
    const command = `${agent.resume_command}\r`;
    if (directoryResume) await writeAgyResume(before.sessionId, command, before.cwd);
    else await writeToShell(before.sessionId, command, false, true);
    return { kind: "submitted", agentId: before.lastAgentId };
  } catch (error) {
    logRejection(paneId, "write-failed");
    if (directoryResume && error === WRITE_DOMAIN_BUSY_ISOLATED_CODE) {
      return { kind: "rejected", reason: "write-failed", quarantined: true };
    }
    return { kind: "rejected", reason: "write-failed" };
  }
}

export function resumeLastAgent(paneId: string): Promise<AgentResumeResult> {
  const pane = currentAlivePane(paneId);
  const identity = pane ? `${pane.sessionId}\0${pane.lastAgentId}` : null;
  const existing = inFlight.get(paneId);
  if (identity !== null && existing?.identity === identity) return existing.pending;
  const pending = performResume(paneId).finally(() => {
    if (inFlight.get(paneId)?.pending === pending) inFlight.delete(paneId);
  });
  inFlight.set(paneId, { identity: identity ?? "", pending });
  return pending;
}
