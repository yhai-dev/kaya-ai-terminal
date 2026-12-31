/** Runtime-only mirror for macOS hosted PTY (`kaya-pty-host`); zero zustand persist fields. */

import { ptyHostStatus, type PtyHostStatusDto } from "./tauri";

const DEFAULT_STATUS: PtyHostStatusDto = {
  mode: "in_process",
  host_count: 0,
  live_sessions: 0,
  live_pane_ids: [],
  live_pane_agents: {},
};

let currentStatus: PtyHostStatusDto = { ...DEFAULT_STATUS };
const survivingPaneIds = new Set<string>();
const hostedSessionToPane = new Map<string, string>();
const pendingPaneDetaches = new Map<string, Set<Promise<unknown>>>();
const listeners = new Set<(status: PtyHostStatusDto) => void>();

function notifyListeners(): void {
  const snap = getPtyHostStatus();
  for (const fn of listeners) {
    try { fn(snap); } catch { /* ignore listener errors */ }
  }
}

function isValidStatusDto(dto: unknown): dto is PtyHostStatusDto {
  return Boolean(
    dto &&
      typeof dto === "object" &&
      typeof (dto as PtyHostStatusDto).mode === "string" &&
      Array.isArray((dto as PtyHostStatusDto).live_pane_ids),
  );
}

export function getPtyHostStatus(): PtyHostStatusDto {
  return {
    ...currentStatus,
    live_pane_ids: [...currentStatus.live_pane_ids],
    live_pane_agents: { ...currentStatus.live_pane_agents },
  };
}

export function setPtyHostStatus(next: PtyHostStatusDto): void {
  currentStatus = {
    mode: next.mode,
    host_count: next.host_count ?? 0,
    live_sessions: next.live_sessions ?? 0,
    live_pane_ids: Array.isArray(next.live_pane_ids) ? [...next.live_pane_ids] : [],
    live_pane_agents: next.live_pane_agents ? { ...next.live_pane_agents } : {},
    ...(next.degraded_reason ? { degraded_reason: next.degraded_reason } : {}),
  };
  survivingPaneIds.clear();
  if (currentStatus.mode !== "in_process") {
    for (const id of currentStatus.live_pane_ids) survivingPaneIds.add(id);
  }
  for (const [sid, pid] of hostedSessionToPane) {
    if (!survivingPaneIds.has(pid)) hostedSessionToPane.delete(sid);
  }
  notifyListeners();
}

export async function refreshPtyHostStatus(): Promise<PtyHostStatusDto> {
  try {
    const dto = await ptyHostStatus();
    if (isValidStatusDto(dto)) setPtyHostStatus(dto);
  } catch { /* retain previous status */ }
  return getPtyHostStatus();
}

/** Authoritative check against Rust's in-memory `pty_host_status` after cold create. */
export async function confirmPaneHostedAfterCreate(
  paneId: string,
  shell: string | undefined,
): Promise<boolean> {
  try {
    const dto = await ptyHostStatus();
    if (isValidStatusDto(dto)) {
      setPtyHostStatus(dto);
      return dto.mode !== "in_process" && dto.live_pane_ids.includes(paneId);
    }
  } catch { /* fall back to local mirror when unmocked in unit tests */ }
  return isHostedMode() && !isPowerShellPath(shell);
}

export function subscribePtyHostStatus(fn: (status: PtyHostStatusDto) => void): () => void {
  listeners.add(fn);
  return () => { listeners.delete(fn); };
}

export function isHostedMode(): boolean { return currentStatus.mode === "hosted"; }
export function isSurvivingHostedPane(paneId: string): boolean { return survivingPaneIds.has(paneId); }
export function getLivePaneAgents(): Record<string, string> { return { ...currentStatus.live_pane_agents }; }
export function isHostedSession(sessionId: string): boolean { return Boolean(sessionId) && hostedSessionToPane.has(sessionId); }
export function getHostedPaneForSession(sessionId: string): string | undefined { return sessionId ? hostedSessionToPane.get(sessionId) : undefined; }
export function clearHostedSession(sessionId: string): void { if (sessionId) hostedSessionToPane.delete(sessionId); }

/** Matches Rust `kaya_core::pty::is_powershell_name` (pwsh / powershell bypass hosted PTY). */
export function isPowerShellPath(shell: string | undefined): boolean {
  if (!shell) return false;
  const base = shell.split(/[/\\]/).pop()?.toLowerCase() ?? "";
  return base === "pwsh" || base === "pwsh.exe" || base === "powershell" || base === "powershell.exe";
}

export function markPaneHostedSession(paneId: string, sessionId: string): void {
  if (!paneId || !sessionId) return;
  for (const [sid, pid] of hostedSessionToPane) {
    if (pid === paneId && sid !== sessionId) hostedSessionToPane.delete(sid);
  }
  hostedSessionToPane.set(sessionId, paneId);
  survivingPaneIds.add(paneId);
  if (currentStatus.mode !== "in_process" && !currentStatus.live_pane_ids.includes(paneId)) {
    const nextIds = [...currentStatus.live_pane_ids, paneId];
    currentStatus = { ...currentStatus, live_pane_ids: nextIds, live_sessions: nextIds.length };
    notifyListeners();
  }
}

export function removeLivePaneId(paneId: string): void {
  if (!paneId) return;
  survivingPaneIds.delete(paneId);
  for (const [sid, pid] of hostedSessionToPane) {
    if (pid === paneId) hostedSessionToPane.delete(sid);
  }
  if (currentStatus.live_pane_ids.includes(paneId)) {
    const nextIds = currentStatus.live_pane_ids.filter((id) => id !== paneId);
    const nextAgents = { ...currentStatus.live_pane_agents };
    delete nextAgents[paneId];
    currentStatus = { ...currentStatus, live_pane_ids: nextIds, live_sessions: nextIds.length, live_pane_agents: nextAgents };
    notifyListeners();
  }
}

export function trackPaneDetach<T>(paneId: string | undefined, promise: Promise<T>): Promise<T> {
  if (!paneId) return promise;
  let set = pendingPaneDetaches.get(paneId);
  if (!set) { set = new Set(); pendingPaneDetaches.set(paneId, set); }
  set.add(promise);
  const done = () => {
    set?.delete(promise);
    if (set && set.size === 0) pendingPaneDetaches.delete(paneId);
  };
  promise.then(done, done);
  return promise;
}

export async function awaitPendingPaneDetaches(paneId: string): Promise<void> {
  for (;;) {
    const set = pendingPaneDetaches.get(paneId);
    if (!set || set.size === 0) return;
    await Promise.allSettled([...set]);
  }
}

export function clearAllHostedSessions(): void {
  hostedSessionToPane.clear();
  survivingPaneIds.clear();
  currentStatus = { ...currentStatus, live_sessions: 0, live_pane_ids: [], live_pane_agents: {} };
  notifyListeners();
}

export function decodeLiveAttachBase64(b64: string): Uint8Array {
  if (!b64) return new Uint8Array(0);
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

export function __resetPtyHostStateForTests(): void {
  currentStatus = { ...DEFAULT_STATUS };
  survivingPaneIds.clear();
  hostedSessionToPane.clear();
  pendingPaneDetaches.clear();
  listeners.clear();
}
