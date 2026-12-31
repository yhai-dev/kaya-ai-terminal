import { useSyncExternalStore } from "react";
import { agentsList, type AgentLaunchReadiness } from "./agents";
import type { TerminalTab } from "./store";
import { useStore } from "./store";
import { agentLaunchObservation, appendAppLog, writeToShell, type AgentLaunchIdentity } from "./tauri";

export interface InitialAgentLaunch {
  attemptId: string;
  agentId: string;
  command: string;
}

export type AgentLaunchRequestResult =
  | { state: "queued"; tabId: string; paneId: string }
  | { state: "unavailable"; reason: Exclude<AgentLaunchReadiness, "ready"> }
  | { state: "cancelled" };
export type AgentLaunchPhase = "queued" | "sending" | "sent" | "observed" | "exited" | "unconfirmed" | "not_sent";
export type AgentLaunchTabOptions = { cwd?: string; initialAgentLaunch?: InitialAgentLaunch };

type Attempt = {
  reservation: Reservation;
  phase: AgentLaunchPhase;
  paneId?: string;
  tabId?: string;
  sessionId?: string;
  claimed: boolean;
  stop?: () => void;
  expiry?: ReturnType<typeof setTimeout>;
};
const attempts = new Map<string, Attempt>();
type Reservation = symbol;
type PanePhase = { phase: AgentLaunchPhase; sessionId?: string };
const byPane = new Map<string, PanePhase>();
const subscribers = new Set<() => void>();
const subscribe = (fn: () => void) => { subscribers.add(fn); return () => { subscribers.delete(fn); }; };
const notify = () => { for (const fn of subscribers) fn(); };
const pendingAgents = new Map<string, Reservation>();
const OBSERVE_MS = 20_000;
const MAX_ACTIVE = 16;

function release(agentId: string, reservation: Reservation) {
  if (pendingAgents.get(agentId) === reservation) pendingAgents.delete(agentId);
}

function phase(launch: InitialAgentLaunch, attempt: Attempt, value: AgentLaunchPhase, show = true) {
  attempt.phase = value;
  if (attempt.paneId && show) {
    byPane.set(attempt.paneId, { phase: value, sessionId: attempt.sessionId });
    while (byPane.size > 128) byPane.delete(byPane.keys().next().value!);
    notify();
  }
  void appendAppLog("agent_launch", "info", {
    phase: value, agent_id: launch.agentId, attempt_id: launch.attemptId,
    ...(attempt.paneId ? { pane_id: attempt.paneId } : {}),
  }).catch(() => {});
}

function finish(launch: InitialAgentLaunch, attempt: Attempt, value?: AgentLaunchPhase, show = true) {
  if (attempts.get(launch.attemptId) !== attempt) return;
  if (value) phase(launch, attempt, value, show);
  if (attempt.expiry) clearTimeout(attempt.expiry);
  attempt.stop?.();
  attempts.delete(launch.attemptId);
  release(launch.agentId, attempt.reservation);
}

// UI receipts stay with the pane and the session that earned them.
useStore.subscribe((value, previous) => {
  if (previous.terminal.tabs === value.terminal.tabs || !byPane.size) return;
  const sessions = new Map(value.terminal.tabs.flatMap((tab) => Object.values(tab.panes).map((pane) => [pane.id, pane.sessionId] as const)));
  let changed = false;
  for (const [id, receipt] of byPane) {
    if (!sessions.has(id) || (receipt.sessionId && sessions.get(id) !== receipt.sessionId)) {
      byPane.delete(id);
      changed = true;
    }
  }
  if (changed) notify();
});

export function useAgentLaunchPhase(paneId?: string): AgentLaunchPhase | undefined {
  return useSyncExternalStore(subscribe, () => paneId ? byPane.get(paneId)?.phase : undefined);
}

export async function launchInNewTab(
  agentId: string,
  createTab: (options: AgentLaunchTabOptions) => Promise<TerminalTab>,
  cwd?: string,
  preflight?: AbortSignal,
): Promise<AgentLaunchRequestResult> {
  if (preflight?.aborted) return { state: "cancelled" };
  if (pendingAgents.has(agentId) || pendingAgents.size >= MAX_ACTIVE || attempts.size >= MAX_ACTIVE) return { state: "cancelled" };
  const reservation = Symbol();
  pendingAgents.set(agentId, reservation);
  const cancel = () => release(agentId, reservation);
  preflight?.addEventListener("abort", cancel, { once: true });
  let launch: InitialAgentLaunch | undefined;
  let attempt: Attempt | undefined;
  try {
    const result = await agentsList();
    // Once creation starts, only the attempt lifecycle may release this reservation.
    preflight?.removeEventListener("abort", cancel);
    if (preflight?.aborted) return { state: "cancelled" };
    const agent = result?.agents?.find((entry) => entry.id === agentId);
    const readiness = !agent ? "unknown" : !agent.installed ? "not_installed" : agent.launch_readiness ?? "unknown";
    if (readiness !== "ready") return { state: "unavailable", reason: readiness };
    if (!agent?.launch_command?.trim()) return { state: "unavailable", reason: "unknown" };
    if (attempts.size >= MAX_ACTIVE) return { state: "cancelled" };
    launch = { attemptId: crypto.randomUUID(), agentId, command: agent.launch_command };
    attempt = { reservation, phase: "queued", claimed: false };
    attempts.set(launch.attemptId, attempt);
    const tab = await createTab({ cwd, initialAgentLaunch: launch });
    attempt.tabId = tab.id;
    attempt.paneId = tab.activePaneId;
    const intent = launch;
    const record = attempt;
    const stopWatching = useStore.subscribe((value) => {
      const pane = value.terminal.tabs.find((t) => t.id === tab.id)?.panes[tab.activePaneId];
      if (!pane) finish(intent, record);
      else if (record.sessionId && pane.sessionId !== record.sessionId) {
        finish(intent, record, record.phase === "sent" || record.phase === "sending" ? "unconfirmed" : undefined, false);
      } else if (pane.status === "dead") {
        finish(intent, record, record.phase === "sent" || record.phase === "sending" ? "unconfirmed" :
          record.phase === "queued" ? "not_sent" : undefined);
      }
    });
    attempt.stop = stopWatching;
    attempt.expiry = setTimeout(() => finish(intent, record, "not_sent"), 60_000);
    phase(launch, attempt, "queued");
    return { state: "queued", tabId: tab.id, paneId: tab.activePaneId };
  } catch {
    if (launch && attempt) finish(launch, attempt);
    if (!launch && preflight?.aborted) return { state: "cancelled" };
    return { state: "unavailable", reason: "unknown" };
  } finally {
    preflight?.removeEventListener("abort", cancel);
    if (!launch || !attempts.has(launch.attemptId)) release(agentId, reservation);
  }
}

/** Claim the tab intent before the first PTY creation await; never carry it into reconnect. */
export function claimInitialAgentLaunch(tabId: string, paneId: string): InitialAgentLaunch | undefined {
  const state = useStore.getState();
  const tab = state.terminal.tabs.find((tab) => tab.id === tabId);
  const launch = tab?.initialAgentLaunch;
  const attempt = launch && attempts.get(launch.attemptId);
  if (!launch || !attempt || attempt.claimed || tab?.activePaneId !== paneId ||
    tab.panes[paneId]?.status !== "pending" || (attempt.paneId && attempt.paneId !== paneId)) return;
  attempt.claimed = true;
  state.setTerminalTabs(state.terminal.tabs.map((t) => t.id === tabId ? { ...t, initialAgentLaunch: undefined } : t));
  return launch;
}

export function launchWire({ attemptId, agentId }: InitialAgentLaunch): AgentLaunchIdentity {
  return { attempt_id: attemptId, agent_id: agentId };
}

export function cancelInitialAgentLaunch(launch: InitialAgentLaunch) {
  const attempt = attempts.get(launch.attemptId);
  if (attempt?.phase === "queued") finish(launch, attempt, "not_sent");
}

export async function deliverInitialAgentLaunch(launch: InitialAgentLaunch, paneId: string, sessionId: string) {
  const attempt = attempts.get(launch.attemptId);
  if (!attempt || !attempt.claimed || attempt.phase !== "queued" || attempt.paneId !== paneId) return;
  const pane = () => useStore.getState().terminal.tabs.find((t) => t.id === attempt.tabId)?.panes[paneId];
  if (pane()?.sessionId !== sessionId) { finish(launch, attempt, "not_sent"); return; }
  attempt.sessionId = sessionId;
  if (attempt.expiry) clearTimeout(attempt.expiry);
  const valid = () => attempts.get(launch.attemptId) === attempt && pane()?.sessionId === sessionId;
  phase(launch, attempt, "sending");
  try {
    await writeToShell(sessionId, `${launch.command}\r`, false, false, launchWire(launch));
  } catch (error) {
    if (valid()) finish(launch, attempt, error === "agent_launch_not_sent" ? "not_sent" : "unconfirmed");
    return;
  }
  if (!valid()) return;
  phase(launch, attempt, "sent");
  const end = performance.now() + OBSERVE_MS;
  let observed: string | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const unsubscribe = attempt.stop;
  attempt.stop = () => { unsubscribe?.(); if (timer) clearTimeout(timer); };
  attempt.expiry = setTimeout(() => finish(launch, attempt, observed ? undefined : "unconfirmed"), OBSERVE_MS);
  const sample = async () => {
    if (!valid() || performance.now() >= end) return;
    const result = await agentLaunchObservation(paneId, sessionId, launch.agentId, launch.attemptId).catch(() => null);
    if (!valid() || performance.now() >= end) return;
    if (result?.state === "observed" && result.generation && !observed) {
      observed = result.generation;
      phase(launch, attempt, "observed");
      release(launch.agentId, attempt.reservation);
    } else if (result?.state === "exited" && result.generation && (!observed || result.generation === observed)) {
      // Rust only reports exited after observing this generation; the WebView
      // can miss the intermediate sample when the CLI exits quickly.
      finish(launch, attempt, "exited");
      return;
    }
    timer = setTimeout(() => void sample(), observed ? 1000 : 300);
  };
  void sample();
}
