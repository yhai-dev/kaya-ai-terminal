import { useStore, type TerminalTab } from "./store";
import type { PtyHostStatusDto } from "./tauri";

export interface HostedBootReconcileResult {
  healedPaneIds: string[];
  adoptedPaneIds: string[];
}

function uniqueAdoptedTabId(paneId: string, existingTabIds: Set<string>): string {
  if (!existingTabIds.has(paneId)) return paneId;
  let candidate = `recovered-${paneId}`;
  let suffix = 2;
  while (existingTabIds.has(candidate)) {
    candidate = `recovered-${paneId}-${suffix}`;
    suffix += 1;
  }
  return candidate;
}

/**
 * Boot-time hosted PTY store reconciliation (runs BEFORE `pruneHistoryOrphans`,
 * `copyGlobalHistoryToTab`, `reconcileTodoList`, and `prewarmPendingTabs`):
 * 1. Self-heals persisted panes marked `"dead"` (or `"alive"` without a GUI
 *    `sessionId`) back to `"pending"` when `kaya-pty-host` reports them alive.
 * 2. Adopts any surviving `live_pane_ids` missing from persisted tabs as new
 *    leaf tabs so orphaned host processes remain visible and controllable.
 * Applies to both `"hosted"` and `"degraded"` (draining hosts still alive).
 */
export function reconcileHostedTabsAtBoot(
  status: PtyHostStatusDto,
): HostedBootReconcileResult {
  if (status.mode === "in_process" || status.live_pane_ids.length === 0) {
    return { healedPaneIds: [], adoptedPaneIds: [] };
  }
  const survivingOrdered: string[] = [];
  const survivingSet = new Set<string>();
  for (const rawId of status.live_pane_ids) {
    if (typeof rawId === "string" && rawId.length > 0 && !survivingSet.has(rawId)) {
      survivingSet.add(rawId);
      survivingOrdered.push(rawId);
    }
  }
  if (survivingOrdered.length === 0) {
    return { healedPaneIds: [], adoptedPaneIds: [] };
  }

  const state = useStore.getState();
  const existingPaneIds = new Set<string>();
  const existingTabIds = new Set<string>();
  const healedPaneIds: string[] = [];
  let changed = false;

  const updatedTabs: TerminalTab[] = state.terminal.tabs.map((tab) => {
    existingTabIds.add(tab.id);
    let tabChanged = false;
    const nextPanes = { ...tab.panes };
    for (const [pid, pane] of Object.entries(tab.panes)) {
      existingPaneIds.add(pid);
      if (
        survivingSet.has(pid) &&
        (pane.status === "dead" || (pane.status === "alive" && !pane.sessionId))
      ) {
        nextPanes[pid] = { ...pane, status: "pending", sessionId: "" };
        healedPaneIds.push(pid);
        tabChanged = true;
      }
    }
    if (!tabChanged) return tab;
    changed = true;
    return { ...tab, panes: nextPanes };
  });

  const adoptedPaneIds: string[] = [];
  const fallbackCwd = state.shell.cwd || "";
  const now = Date.now();
  for (const paneId of survivingOrdered) {
    if (existingPaneIds.has(paneId)) continue;
    const tabId = uniqueAdoptedTabId(paneId, existingTabIds);
    existingTabIds.add(tabId);
    existingPaneIds.add(paneId);
    updatedTabs.push({
      id: tabId,
      layout: { kind: "leaf", paneId },
      activePaneId: paneId,
      createdAt: now,
      panes: {
        [paneId]: {
          id: paneId,
          sessionId: "",
          title: "shell",
          cwd: fallbackCwd,
          hasForeground: false,
          status: "pending",
          createdAt: now,
        },
      },
    });
    adoptedPaneIds.push(paneId);
    changed = true;
  }

  if (changed) {
    useStore.getState().setTerminalTabs(updatedTabs);
    const curActive = useStore.getState().terminal.activeTabId;
    if (updatedTabs.length > 0 && !updatedTabs.some((t) => t.id === curActive)) {
      useStore.getState().setActiveTabId(updatedTabs[0]!.id);
    }
  }
  return { healedPaneIds, adoptedPaneIds };
}
