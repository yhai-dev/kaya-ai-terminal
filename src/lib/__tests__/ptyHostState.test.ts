import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  __resetPtyHostStateForTests,
  awaitPendingPaneDetaches,
  clearAllHostedSessions,
  clearHostedSession,
  confirmPaneHostedAfterCreate,
  decodeLiveAttachBase64,
  getHostedPaneForSession,
  getLivePaneAgents,
  getPtyHostStatus,
  isHostedMode,
  isHostedSession,
  isPowerShellPath,
  isSurvivingHostedPane,
  markPaneHostedSession,
  refreshPtyHostStatus,
  removeLivePaneId,
  setPtyHostStatus,
  subscribePtyHostStatus,
  trackPaneDetach,
} from "../ptyHostState";

describe("ptyHostState runtime mirror", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    __resetPtyHostStateForTests();
  });

  it("retains surviving draining-host panes in degraded mode and prunes dead hostedSessionToPane entries", () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 2,
      live_sessions: 2,
      live_pane_ids: ["p1", "p2"],
      live_pane_agents: { p1: "claude-code" },
    });
    markPaneHostedSession("p1", "gui-1");
    markPaneHostedSession("p2", "gui-2");
    expect(isHostedMode()).toBe(true);
    expect(getLivePaneAgents()).toEqual({ p1: "claude-code" });

    // Primary crashes while draining host still holds p1 -> mode is "degraded", live_pane_ids = ["p1"].
    setPtyHostStatus({
      mode: "degraded",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["p1"],
      live_pane_agents: { p1: "claude-code" },
      degraded_reason: "primary_host_disconnected",
    });
    expect(isHostedMode()).toBe(false);
    expect(isSurvivingHostedPane("p1")).toBe(true);
    expect(isHostedSession("gui-1")).toBe(true);
    expect(getHostedPaneForSession("gui-1")).toBe("p1");
    // Dead p2 must be pruned from both survivingPaneIds and hostedSessionToPane.
    expect(isSurvivingHostedPane("p2")).toBe(false);
    expect(isHostedSession("gui-2")).toBe(false);
    expect(getHostedPaneForSession("gui-2")).toBeUndefined();
    expect(getPtyHostStatus().degraded_reason).toBe("primary_host_disconnected");
  });

  it("markPaneHostedSession evicts prior session IDs for the same pane and updates degraded live_pane_ids", () => {
    setPtyHostStatus({
      mode: "degraded",
      host_count: 1,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
    });
    markPaneHostedSession("p1", "gui-old");
    expect(isHostedSession("gui-old")).toBe(true);
    expect(getPtyHostStatus().live_pane_ids).toEqual(["p1"]);

    markPaneHostedSession("p1", "gui-new");
    expect(isHostedSession("gui-old")).toBe(false);
    expect(isHostedSession("gui-new")).toBe(true);
    expect(getHostedPaneForSession("gui-new")).toBe("p1");

    clearHostedSession("gui-new");
    expect(isHostedSession("gui-new")).toBe(false);
    expect(isSurvivingHostedPane("p1")).toBe(true);

    removeLivePaneId("p1");
    expect(isSurvivingHostedPane("p1")).toBe(false);
    expect(getPtyHostStatus().live_pane_ids).toEqual([]);
  });

  it("confirmPaneHostedAfterCreate uses authoritative Rust pty_host_status for FallbackInProcess and Degraded->Hosted recovery", async () => {
    // False-positive guard: JS thinks mode=hosted, but Rust fell back to in-process for p_fallback.
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["p_other"],
      live_pane_agents: {},
    });
    invokeMock.mockResolvedValueOnce({
      mode: "degraded",
      host_count: 0,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
      degraded_reason: "spawn_failed",
    });
    expect(await confirmPaneHostedAfterCreate("p_fallback", "/bin/zsh")).toBe(false);
    expect(getPtyHostStatus().mode).toBe("degraded");

    // False-negative guard: JS thinks mode=degraded + shell=/bad/pwsh, but Rust auto-recovered hosted zsh for p_recovered.
    invokeMock.mockResolvedValueOnce({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["p_recovered"],
      live_pane_agents: {},
    });
    expect(await confirmPaneHostedAfterCreate("p_recovered", "/bad/pwsh")).toBe(true);
    expect(isHostedMode()).toBe(true);
    expect(isSurvivingHostedPane("p_recovered")).toBe(true);

    // Unmocked fallback: invoke returns undefined -> falls back to local mode + !isPowerShellPath.
    invokeMock.mockResolvedValueOnce(undefined);
    expect(await confirmPaneHostedAfterCreate("p_unmocked", "/bin/zsh")).toBe(true);
    invokeMock.mockResolvedValueOnce(undefined);
    expect(await confirmPaneHostedAfterCreate("p_pwsh", "pwsh")).toBe(false);
  });

  it("refreshPtyHostStatus ignores undefined/invalid IPC responses and notifies subscribers on valid updates", async () => {
    const seen: string[] = [];
    const unsub = subscribePtyHostStatus((s) => seen.push(s.mode));
    invokeMock.mockResolvedValueOnce(undefined);
    expect((await refreshPtyHostStatus()).mode).toBe("in_process");
    expect(seen).toEqual([]);

    invokeMock.mockResolvedValueOnce({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["p1"],
      live_pane_agents: {},
    });
    expect((await refreshPtyHostStatus()).mode).toBe("hosted");
    expect(seen).toEqual(["hosted"]);
    clearAllHostedSessions();
    expect(getPtyHostStatus().live_pane_ids).toEqual([]);
    unsub();
  });

  it("trackPaneDetach / awaitPendingPaneDetaches waits for chained in-flight detaches", async () => {
    let resolveFirst!: () => void;
    let resolveSecond!: () => void;
    const p1 = new Promise<void>((r) => { resolveFirst = r; });
    trackPaneDetach("pane-d", p1);

    let settled = false;
    const waiter = awaitPendingPaneDetaches("pane-d").then(() => { settled = true; });
    await Promise.resolve();
    expect(settled).toBe(false);

    // A second detach starts before the first completes.
    const p2 = new Promise<void>((r) => { resolveSecond = r; });
    trackPaneDetach("pane-d", p2);
    resolveFirst();
    await Promise.resolve();
    await Promise.resolve();
    expect(settled).toBe(false);

    resolveSecond();
    await waiter;
    expect(settled).toBe(true);
  });

  it("decodes base64 bytes and detects PowerShell bypass names", () => {
    const raw = new TextEncoder().encode("hello 世界\x1b[32mOK\x1b[0m");
    const b64 = btoa(String.fromCharCode(...raw));
    expect(Array.from(decodeLiveAttachBase64(b64))).toEqual(Array.from(raw));
    expect(Array.from(decodeLiveAttachBase64(""))).toEqual([]);
    expect(isPowerShellPath("pwsh")).toBe(true);
    expect(isPowerShellPath("/opt/homebrew/bin/pwsh")).toBe(true);
    expect(isPowerShellPath("C:\\Windows\\powershell.exe")).toBe(true);
    expect(isPowerShellPath("/bin/zsh")).toBe(false);
  });
});
