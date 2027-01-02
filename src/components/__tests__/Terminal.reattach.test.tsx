import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, act } from "@testing-library/react";
import { TerminalPanelMulti } from "../TerminalPanelMulti";
import {
  findPaneById,
  useStore,
  type TerminalPane,
  type TerminalTab,
} from "../../lib/store";
import { __resetShellOutputListenerForTests } from "../../lib/tauri";
import {
  installShellOutputRouter,
  __resetPrewarmForTests,
} from "../../lib/terminalTabs";
import {
  __resetPtyHostStateForTests,
  isHostedSession,
  isSurvivingHostedPane,
  setPtyHostStatus,
} from "../../lib/ptyHostState";
import { invokeMock, listenMock } from "../../test/setup";
import {
  __setD1AttemptTimeoutForTests,
  __setD1RetryDelaysForTests,
  __setD1WaitBoundsForTests,
} from "../Terminal";

const xtermRawWrites = vi.hoisted(() => [] as Uint8Array[]);

vi.mock("@xterm/xterm", () => ({
  Terminal: class MockXTerm {
    cols = 80;
    rows = 24;
    element: HTMLElement | null = null;
    textarea: HTMLTextAreaElement | null = null;
    modes = { mouseTrackingMode: "none" as string };
    _core = {
      _renderService: {
        dimensions: {
          css: {
            cell: { width: 7, height: 14 },
            canvas: { width: 80 * 7, height: 24 * 14 },
          },
        },
      },
    };
    write = vi.fn((data: Uint8Array, cb?: () => void) => {
      xtermRawWrites.push(new Uint8Array(data));
      cb?.();
    });
    clear = vi.fn();
    reset = vi.fn();
    focus = vi.fn();
    loadAddon = vi.fn();
    options: Record<string, unknown> = {};
    constructor(opts: Record<string, unknown> = {}) {
      this.options = opts;
    }
    open = vi.fn(function (this: { element: HTMLElement | null; textarea: HTMLTextAreaElement | null }, el: HTMLElement) {
      this.element = el;
      const ta = document.createElement("textarea");
      ta.className = "xterm-helper-textarea";
      el.appendChild(ta);
      this.textarea = ta;
      const screen = document.createElement("div");
      screen.className = "xterm-screen";
      el.appendChild(screen);
      const rows = document.createElement("div");
      rows.className = "xterm-rows";
      screen.appendChild(rows);
      el.classList.add("xterm");
    });
    onData = vi.fn().mockReturnValue({ dispose: vi.fn() });
    scrollToBottom = vi.fn();
    dispose = vi.fn();
    attachCustomKeyEventHandler = vi.fn().mockReturnValue({ dispose: vi.fn() });
    resize = vi.fn(function (this: { cols: number; rows: number }, c: number, r: number) {
      this.cols = c;
      this.rows = r;
    });
  },
}));

vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class MockFitAddon {
    fit = vi.fn();
  },
}));

if (typeof window !== "undefined") {
  window.ResizeObserver = class MockRO {
    observe = vi.fn();
    unobserve = vi.fn();
    disconnect = vi.fn();
  } as unknown as typeof ResizeObserver;
}

function makeTab(
  id: string,
  over: Partial<TerminalPane> = {},
  tabOver: Partial<TerminalTab> = {},
): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: "",
        title: "shell",
        cwd: "/tmp",
        hasForeground: false,
        status: "pending",
        createdAt: 1,
        ...over,
      },
    },
    activePaneId: id,
    createdAt: 1,
    ...tabOver,
  };
}

function toB64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (let i = 0; i < bytes.length; i += 1) bin += String.fromCharCode(bytes[i]!);
  return btoa(bin);
}

async function waitForCondition(pred: () => boolean, timeoutMs = 4000): Promise<void> {
  const start = Date.now();
  while (!pred()) {
    if (Date.now() - start > timeoutMs) {
      throw new Error("Timed out waiting for condition");
    }
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
  }
}

function Harness() {
  const tabs = useStore((s) => s.terminal.tabs);
  const activeTabId = useStore((s) => s.terminal.activeTabId);
  return <TerminalPanelMulti tabs={tabs} activeTabId={activeTabId} />;
}

let focusSpy: ReturnType<typeof vi.spyOn> | null = null;
let inFocusSpy = false;

beforeEach(() => {
  focusSpy = vi
    .spyOn(HTMLTextAreaElement.prototype, "focus")
    .mockImplementation(function (this: HTMLTextAreaElement) {
      if (inFocusSpy) return;
      inFocusSpy = true;
      try {
        this.dispatchEvent(new FocusEvent("focus", { bubbles: false }));
      } finally {
        inFocusSpy = false;
      }
    });
  useStore.setState(useStore.getInitialState());
  xtermRawWrites.length = 0;
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  __resetShellOutputListenerForTests();
  __resetPrewarmForTests();
  __resetPtyHostStateForTests();
  __setD1RetryDelaysForTests(null);
  __setD1AttemptTimeoutForTests(null);
  __setD1WaitBoundsForTests({ fontsMs: 20, framesMs: 20 });
});

afterEach(() => {
  focusSpy?.mockRestore();
  focusSpy = null;
});

describe("Terminal D1 hosted PTY live reattach", () => {
  it("streams multi-chunk live_snapshot_id raw bytes before live output, discards disk replay, and skips initialCommand", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_reattach"],
      live_pane_agents: {},
    });

    let shellOutputHandler: ((ev: { payload: unknown }) => void) | null = null;
    listenMock.mockImplementation(async (event: string, handler: (ev: { payload: unknown }) => void) => {
      if (event === "shell:output") shellOutputHandler = handler;
      return () => {};
    });
    await installShellOutputRouter();

    // Chunk 1 ends with bare LF + cursor position (must NOT get CRLF rewrite or trailing \r\n!).
    const chunk1 = "RAW_TAIL\n\x1b[2;5H";
    const chunk2 = "CURSOR_OK";
    invokeMock.mockImplementation(async (cmd: string, rawArgs?: unknown) => {
      const args = rawArgs as Record<string, unknown> | undefined;
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "disk-replay-1", total_bytes: 10, degraded: false };
      }
      if (cmd === "create_shell_session") {
        // Emit an early live chunk right after creation before snapshot reads finish.
        setTimeout(() => {
          shellOutputHandler?.({
            payload: {
              session_id: "gui_re_1",
              kind: "stdout",
              data: toB64("LIVE_AFTER"),
              seq: "1",
              raw_bytes: String("LIVE_AFTER".length),
            },
          });
        }, 5);
        return {
          session_id: "gui_re_1",
          reattached: true,
          live_snapshot_id: "snap_1",
        };
      }
      if (cmd === "read_live_attach_snapshot") {
        const offset = (args?.args as { offset?: number } | undefined)?.offset ?? 0;
        if (offset === 0) {
          return { data: toB64(chunk1), next_offset: chunk1.length, done: false };
        }
        return {
          data: toB64(chunk2),
          next_offset: chunk1.length + chunk2.length,
          done: true,
        };
      }
      return undefined;
    });

    const tab = makeTab(
      "pane_reattach",
      { status: "pending", sessionId: "" },
      { initialCommand: "echo SHOULD_NOT_RUN" },
    );
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_reattach" },
    });

    const { unmount } = render(<Harness />);
    try {
      await waitForCondition(() => {
        const merged = xtermRawWrites.map((b) => new TextDecoder().decode(b)).join("");
        return merged.includes("LIVE_AFTER");
      });

      const merged = xtermRawWrites.map((b) => new TextDecoder().decode(b)).join("");
      // Exact raw bytes: bare \n preserved (not rewritten to \r\n) and NO \r\n boundary injected before LIVE_AFTER!
      expect(merged).toBe(`${chunk1}${chunk2}LIVE_AFTER`);

      expect(
        findPaneById(useStore.getState().terminal.tabs, "pane_reattach")?.pane,
      ).toMatchObject({ status: "alive", sessionId: "gui_re_1" });
      expect(isHostedSession("gui_re_1")).toBe(true);

      // Static disk replay chunk reader and initialCommand write_to_shell MUST NOT run.
      expect(invokeMock.mock.calls.some((c) => c[0] === "read_scrollback_chunk")).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "write_to_shell")).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "discard_scrollback_replay")).toBe(true);
      // Snapshot reached done:true cleanly, so no redundant discard_live_attach_snapshot needed.
      expect(invokeMock.mock.calls.some((c) => c[0] === "discard_live_attach_snapshot")).toBe(false);
    } finally {
      unmount();
    }
  });

  it("unmount mid-create while hosted pane stays in store detaches UI and discards unread snapshot (never kills host)", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_cancel_keep"],
      live_pane_agents: {},
    });

    let resolveCreate!: (val: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "create_shell_session") {
        return new Promise((resolve) => {
          resolveCreate = resolve;
        });
      }
      return undefined;
    });

    const tab = makeTab("pane_cancel_keep", { status: "pending", sessionId: "" });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_cancel_keep" },
    });

    const { unmount } = render(
      <TerminalPanelMulti tabs={[tab]} activeTabId="pane_cancel_keep" />,
    );

    await waitForCondition(() => typeof resolveCreate === "function");

    // Unmount component while pane remains in store (e.g. layout remount / window close).
    unmount();

    await act(async () => {
      resolveCreate({
        session_id: "gui_unlanded_1",
        reattached: true,
        live_snapshot_id: "snap_unread_1",
      });
      await new Promise((r) => setTimeout(r, 30));
    });

    expect(invokeMock).toHaveBeenCalledWith("detach_shell_ui", {
      session_id: "gui_unlanded_1",
    });
    expect(invokeMock).toHaveBeenCalledWith("discard_live_attach_snapshot", {
      args: { snapshot_id: "snap_unread_1" },
    });
    expect(invokeMock.mock.calls.some((c) => c[0] === "close_shell_session")).toBe(false);
    expect(isHostedSession("gui_unlanded_1")).toBe(false);
    expect(isSurvivingHostedPane("pane_cancel_keep")).toBe(true);
  });

  it("unmount mid-create after pane is removed from store kills orphan session and discards unread snapshot", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_cancel_drop"],
      live_pane_agents: {},
    });

    let resolveCreate!: (val: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "create_shell_session") {
        return new Promise((resolve) => {
          resolveCreate = resolve;
        });
      }
      return undefined;
    });

    const tab = makeTab("pane_cancel_drop", { status: "pending", sessionId: "" });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_cancel_drop" },
    });

    const { unmount } = render(
      <TerminalPanelMulti tabs={[tab]} activeTabId="pane_cancel_drop" />,
    );

    await waitForCondition(() => typeof resolveCreate === "function");

    // User closed the tab before create_shell_session returned.
    useStore.getState().setTerminalTabs([]);
    unmount();

    await act(async () => {
      resolveCreate({
        session_id: "gui_unlanded_2",
        reattached: true,
        live_snapshot_id: "snap_unread_2",
      });
      await new Promise((r) => setTimeout(r, 30));
    });

    expect(invokeMock).toHaveBeenCalledWith("close_shell_session", {
      session_id: "gui_unlanded_2",
    });
    expect(invokeMock).toHaveBeenCalledWith("discard_live_attach_snapshot", {
      args: { snapshot_id: "snap_unread_2" },
    });
    expect(invokeMock.mock.calls.some((c) => c[0] === "detach_shell_ui")).toBe(false);
    expect(isSurvivingHostedPane("pane_cancel_drop")).toBe(false);
  });

  it("[B1] cold create FallbackInProcess does NOT mark pane as hosted even when JS status was stale hosted", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "create_shell_session") {
        return { session_id: "inproc_1", reattached: false };
      }
      if (cmd === "pty_host_status") {
        // Authoritative Rust status: fell back to in-process, pane_fallback is NOT in live_pane_ids.
        return {
          mode: "degraded",
          host_count: 0,
          live_sessions: 0,
          live_pane_ids: [],
          live_pane_agents: {},
          degraded_reason: "spawn_failed",
        };
      }
      return undefined;
    });

    const tab = makeTab("pane_fallback", { status: "pending", sessionId: "" });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_fallback" },
    });

    const { unmount } = render(<Harness />);
    try {
      await waitForCondition(
        () =>
          findPaneById(useStore.getState().terminal.tabs, "pane_fallback")?.pane
            .sessionId === "inproc_1",
      );
      expect(isHostedSession("inproc_1")).toBe(false);
      expect(isSurvivingHostedPane("pane_fallback")).toBe(false);
    } finally {
      unmount();
    }
  });

  it("[B1] cold create Degraded->Hosted auto-recovery marks pane as hosted via authoritative pty_host_status", async () => {
    setPtyHostStatus({
      mode: "degraded",
      host_count: 0,
      live_sessions: 0,
      live_pane_ids: [],
      live_pane_agents: {},
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "create_shell_session") {
        return { session_id: "hosted_fresh_1", reattached: false };
      }
      if (cmd === "pty_host_status") {
        return {
          mode: "hosted",
          host_count: 1,
          live_sessions: 1,
          live_pane_ids: ["pane_recovered"],
          live_pane_agents: {},
        };
      }
      return undefined;
    });

    const tab = makeTab("pane_recovered", { status: "pending", sessionId: "" });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_recovered" },
    });

    const { unmount } = render(<Harness />);
    try {
      await waitForCondition(
        () =>
          findPaneById(useStore.getState().terminal.tabs, "pane_recovered")?.pane
            .sessionId === "hosted_fresh_1",
      );
      expect(isHostedSession("hosted_fresh_1")).toBe(true);
      expect(isSurvivingHostedPane("pane_recovered")).toBe(true);
    } finally {
      unmount();
    }
  });

  it("[B3] unlanded detach racing with pane removal mid-detach reaps rotated detached-* via closeShellSession(paneId)", async () => {
    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_mid_detach"],
      live_pane_agents: {},
    });

    let resolveCreate!: (val: unknown) => void;
    let resolveDetach!: () => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "create_shell_session") {
        return new Promise((resolve) => { resolveCreate = resolve; });
      }
      if (cmd === "detach_shell_ui") {
        return new Promise<void>((resolve) => { resolveDetach = resolve; });
      }
      return undefined;
    });

    const tab = makeTab("pane_mid_detach", { status: "pending", sessionId: "" });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_mid_detach" },
    });

    const { unmount } = render(<Harness />);
    await waitForCondition(() => typeof resolveCreate === "function");

    // Unmount while pane is STILL in store -> starts detach_shell_ui("gui_mid_1").
    unmount();
    await act(async () => {
      resolveCreate({ session_id: "gui_mid_1", reattached: true });
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(typeof resolveDetach).toBe("function");

    // Pane is removed from store while detach_shell_ui is in flight!
    useStore.getState().setTerminalTabs([]);
    await act(async () => {
      resolveDetach();
      await new Promise((r) => setTimeout(r, 20));
    });

    expect(invokeMock).toHaveBeenCalledWith("detach_shell_ui", {
      session_id: "gui_mid_1",
    });
    expect(invokeMock).toHaveBeenCalledWith("close_shell_session", {
      session_id: "pane_mid_detach",
    });
    expect(isSurvivingHostedPane("pane_mid_detach")).toBe(false);
  });

  it("reattaching a surviving hosted AGY pane refreshes agent_status_snapshot under the landed GUI session_id", async () => {
    const { getRunningAgent, __resetRunningAgentsForTests } = await import("../../lib/runningAgents");
    __resetRunningAgentsForTests();

    setPtyHostStatus({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["pane_agy_reattach"],
      live_pane_agents: { pane_agy_reattach: "antigravity-cli" },
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "disk-replay-agy", total_bytes: 0, degraded: false };
      }
      if (cmd === "create_shell_session") {
        return {
          session_id: "gui_agy_1",
          reattached: true,
          live_snapshot_id: "snap_agy_1",
        };
      }
      if (cmd === "read_live_attach_snapshot") {
        return { data: "", next_offset: 0, done: true };
      }
      if (cmd === "agent_status_snapshot") {
        return [
          {
            tab_id: "pane_agy_reattach",
            agent_id: "antigravity-cli",
            display_name: "Antigravity CLI",
            state: "running",
            excerpt: "",
            options: [],
            agy_status: {
              session_id: "gui_agy_1",
              generation: "501:900",
              revision: "2",
              state: "waiting",
            },
          },
        ];
      }
      return undefined;
    });

    const tab = makeTab("pane_agy_reattach", { status: "pending", sessionId: "" });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp" },
      shellAlive: false,
      terminal: { tabs: [tab], activeTabId: "pane_agy_reattach" },
    });

    const { unmount } = render(<Harness />);
    try {
      await waitForCondition(
        () => getRunningAgent("pane_agy_reattach")?.agyState === "waiting",
      );
      expect(getRunningAgent("pane_agy_reattach")).toMatchObject({
        agentId: "antigravity-cli",
        state: "running",
        agyState: "waiting",
      });
    } finally {
      unmount();
      __resetRunningAgentsForTests();
    }
  });
});
