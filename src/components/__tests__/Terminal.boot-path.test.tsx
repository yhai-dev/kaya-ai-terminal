// Boot-path code review fixes (2026-07-16).
//
// Findings #1, #2, #4, #6 from the high-effort code review of Terminal.tsx
// boot path. Each describe block is a single lock-in test for one fix.
// See `code-review-boot-path.json` for the full review.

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
import { reconnectShell } from "../../lib/reconnect";
import {
  installShellOutputRouter,
  prewarmPendingTabs,
  recordFittedPtySize,
  __resetPrewarmForTests,
} from "../../lib/terminalTabs";
import { invokeMock, listenMock } from "../../test/setup";
import {
  __setD1RetryDelaysForTests,
  __setD1AttemptTimeoutForTests,
  __setD1WaitBoundsForTests,
} from "../Terminal";

const D1_POLL_TIMEOUT_MS = 20_000;
const xtermWriteLog = vi.hoisted(() => [] as string[]);

// — xterm + ResizeObserver mocks (same as Terminal.boot-race.test.tsx) —
vi.mock("@xterm/xterm", () => ({
  Terminal: class MockXTerm {
    cols = 80;
    rows = 24;
    element: any = null;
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
    write = vi.fn((data: Uint8Array) => {
      xtermWriteLog.push(`xterm:${new TextDecoder().decode(data)}`);
    });
    clear = vi.fn();
    reset = vi.fn();
    focus = vi.fn();
    loadAddon = vi.fn();
    options: Record<string, unknown> = {};
    constructor(opts: Record<string, unknown> = {}) {
      this.options = opts;
    }
    open = vi.fn(function (this: any, el: HTMLElement) {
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
    // round-130 prewarm:doCreate 的 hidden-path 会 term.resize(proxy) —
    // mock 同步更新 cols/rows,让后续 createShellSession 读到代理尺寸。
    resize = vi.fn(function (this: any, c: number, r: number) {
      this.cols = c;
      this.rows = r;
    });
  },
}));

// E11 回归测试的 fit 行为控制:throwRemaining > 0 时 fit() 抛错并递减
// (Infinity = 恒抛,用于「重试耗尽 → dead」用例;先用 Infinity 观察到
// 第一次重试、再清 0,用于「瞬态失败 → 自愈」用例 —— 条件驱动,无
// 绝对墙钟阈值)。vi.mock 工厂被提升,控制对象必须经 vi.hoisted 共享。
const fitThrowControl = vi.hoisted(() => ({ throwRemaining: 0 }));
vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class MockFitAddon {
    fit = vi.fn(() => {
      if (fitThrowControl.throwRemaining > 0) {
        fitThrowControl.throwRemaining -= 1;
        throw new Error("[test] fit: renderer not ready");
      }
    });
  },
}));

// E11 回归测试要手动触发 ResizeObserver 回调(验证「容器从 hidden 变
// 可见 → RO 补踢 D1」的自愈路径),需要拿到注册的实例。
const mockROInstances: Array<{ cb: () => void }> = [];
if (typeof window !== "undefined") {
  window.ResizeObserver = class MockRO {
    cb: () => void;
    constructor(cb: () => void) {
      this.cb = cb;
      mockROInstances.push(this);
    }
    observe = vi.fn();
    unobserve = vi.fn();
    disconnect = vi.fn();
  } as unknown as typeof ResizeObserver;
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
  xtermWriteLog.length = 0;
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockImplementation(async (_event, _handler) => () => {});
  __resetShellOutputListenerForTests();
  __resetPrewarmForTests();
  // E11:复位 fit 行为控制 / RO 实例登记 / D1 退避序列与看门狗超时,
  // 测试间不串。
  fitThrowControl.throwRemaining = 0;
  mockROInstances.length = 0;
  __setD1RetryDelaysForTests(null);
  __setD1AttemptTimeoutForTests(null);
  __setD1WaitBoundsForTests(null);
});

afterEach(() => {
  focusSpy?.mockRestore();
  focusSpy = null;
});

// v31 pane 模型(pane.id === tab.id 约定):旧扁平 tab 字面量的字段
// (sessionId/title/cwd/hasForeground/status)落到单 pane 上。
function makeTab(
  id: string,
  over: Partial<TerminalPane> = {},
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
        status: "alive",
        createdAt: 1,
        ...over,
      },
    },
    activePaneId: id,
    createdAt: 1,
  };
}

// ─── Finding #1: D1 trigger concurrent-call guard (PTY leak) ─────────────
//
// Symptom: A pending tab's D1 starts when isThisTabActive flips true.
// If user clicks AWAY (isThisTabActive false→true→false→true within the
// D1 window of ~50-300ms), the trigger effect re-fires and calls
// doCreateRef.current() again. The closure's `tab.status !== "pending"`
// check uses the captured tab from doCreateRef effect setup (deps=[tab.id]),
// which was "pending" — so the check passes. doCreate runs a second time:
// markScrollbackBuffering + createShellSession IPC. Two PTYs created.
//
// Pre-fix: 2 createShellSession calls for one tab (PTY leak).
// Post-fix: 1 call (concurrent doCreate calls return same Promise).

describe("Terminal — D1 trigger concurrent-call guard (Finding #1)", () => {
  it("switching away+back during pending D1 doesn't leak a second PTY", async () => {
    // Slow IPC mock so we can deterministically race the in-flight D1.
    // 500ms latency is much longer than the synchronous microtask +
    // RAF chain (jsdom has no document.fonts → 80ms setTimeout
    // fallback + 2 RAFs ≈ 32ms = 112ms before the IPC starts; the
    // 500ms IPC itself keeps D1 in-flight well past the 250ms mount
    // wait). 500ms (vs the previous 200ms) gives margin against
    // faster CI machines that might otherwise complete D1 inside the
    // mount wait window, in which case the race window would not
    // actually be exercised and the test would silently pass on
    // pre-fix code too.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        await new Promise((r) => setTimeout(r, 500));
        return { session_id: `sid_${Math.random().toString(36).slice(2, 8)}` };
      }
      return undefined;
    });

    // Mount 3 pending tabs, active=tab_3 (round-116 reorder scenario).
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      terminal: {
        tabs: [
          makeTab("tab_1", { sessionId: "", title: "shell", cwd: "/", status: "pending", createdAt: 0 }),
          makeTab("tab_2", { sessionId: "", title: "tab 2", cwd: "/", status: "pending", createdAt: 1 }),
          makeTab("tab_3", { sessionId: "", title: "tab 3", cwd: "/", status: "pending", createdAt: 2 }),
        ],
        activeTabId: "tab_3",
      },
    });

    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_3" />);

    // Mount RAF + D1 trigger + fonts.ready + 2 RAFs → tab_3 D1 starts,
    // awaiting the 500ms slow createShellSession.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 250));
    });

    const callsAfterMount = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    ).length;
    // tab_3 (active) should have triggered D1; tab_1 / tab_2 (inactive) shouldn't.
    expect(callsAfterMount).toBe(1);

    // Race window: tab_3 D1 is still awaiting the 500ms IPC. User clicks
    // away (active=tab_1) → tab_1 D1 starts → another slow IPC. User
    // immediately clicks back (active=tab_3) → tab_3 trigger re-fires.
    //   Pre-fix:  tab_3's in-flight doCreate closure is called a second
    //             time, captured `tab.status === "pending"` check passes,
    //             second createShellSession IPC fires → PTY leak.
    //   Post-fix: in-flight Promise dedupes → 0 new IPCs for tab_3.
    //
    // Round-130 note: 记录代理尺寸再点击。round-130 给 doCreate 加了
    // hidden-path —— 点击回来时 tab_1 的 D1 到达尺寸检查点已是 inactive,
    // 需要代理尺寸才能继续(生产环境 active tab 的 fit 早已记录;jsdom
    // clientWidth=0 永远不会自动记录)。不记录的话 tab_1 D1 defer,总 IPC
    // 变 1,测试就测不到点击回来的 dedupe 行为了。
    recordFittedPtySize("tab_3", 120, 40);
    act(() => {
      useStore.getState().setActiveTabId("tab_1");
    });
    act(() => {
      useStore.getState().setActiveTabId("tab_3");
    });

    // Let all 500ms IPCs settle.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 800));
    });

    const totalCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    ).length;

    // Expected IPC count:
    //   - tab_3 initial mount (active=tab_3): 1 IPC
    //   - tab_1 click (active=tab_1, fresh D1): 1 IPC
    //   - tab_3 click-back (active=tab_3, D1 already in flight): 0 IPCs (dedupe)
    //   Total: 2 IPCs.
    // Pre-fix bug: 3 IPCs (tab_3 mount + tab_1 click + tab_3 leaked click-back).
    expect(totalCalls).toBe(2);
  });
});

// ─── Finding #4: onOverlayFocus re-entry guard (focus ping-pong) ──────────
//
// Symptom: dispatchEvent(new FocusEvent("focus")) on xtermTextarea +
// overlayEl?.focus() can ping-pong in quirk browsers (v1.1.7 commit
// message). The re-entry guard inside onOverlayFocus breaks the loop.
//
// Pre-fix: jsdom infinite recursion (Terminal.boot-race.test.tsx:134
// already added a spy guard for this). Production code path depends on
// browser built-in focus-loop dedupe which is implementation-specific.
//
// Lock-in: dispatch focus event multiple times rapidly. Verify:
//   - Test completes in finite time (no infinite loop)
//   - xterm-focus class still applied (last focus state wins)
//   - xtermTextarea dispatchEvent called exactly N times for N outer
//     focus events (not 2N for ping-pong)

describe("Terminal — onOverlayFocus re-entry guard (Finding #4)", () => {
  it("consecutive focus events don't infinite-loop and class sync holds", async () => {
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      terminal: {
        tabs: [makeTab("tab_1", {
          sessionId: "",
          title: "shell",
          cwd: "/",
          status: "pending",
          createdAt: 0,
        })],
        activeTabId: "tab_1",
      },
    });

    const tab = useStore.getState().terminal.tabs[0]!;
    render(<TerminalPanelMulti tabs={[tab]} activeTabId="tab_1" />);
    // Wait for mount RAF + onOverlayFocus listener registration + first
    // focus dispatch via the boot RAF.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 200));
    });

    const overlay = document.querySelector(
      'textarea.terminal-overlay[data-pane-id="tab_1"]',
    ) as HTMLTextAreaElement;
    expect(overlay).toBeTruthy();

    const xtermRows = document.querySelector(
      '[data-tab-id="tab_1"] .xterm-rows',
    ) as HTMLElement;
    expect(xtermRows).toBeTruthy();
    // xterm-focus class should be set after the mount RAF fired onOverlayFocus.
    expect(xtermRows.classList.contains("xterm-focus")).toBe(true);

    // Round-120 (round-2 review): spy on dispatchEvent to verify the
    // re-entry guard prevents ping-pong. Each OUTER focus event should
    // trigger EXACTLY ONE dispatchEvent call on xtermTextarea. Pre-fix,
    // the recursive focus → focus() → focus-event chain would have
    // dispatched many more events (2N+ for N outer focus events).
    // The mock xterm's `.open` stashes the xtermTextarea reference on
    // `term.element` indirectly via `this.textarea = ta`. We can grab
    // it via the same DOM lookup the implementation uses.
    const xtermTextarea = document.querySelector(
      '[data-tab-id="tab_1"] .xterm-helper-textarea',
    ) as HTMLTextAreaElement;
    expect(xtermTextarea).toBeTruthy();
    const dispatchSpy = vi.spyOn(xtermTextarea, "dispatchEvent");

    // Dispatch 6 fresh focus events in tight succession. Without the
    // guard, each would re-enter synchronously in quirk browsers
    // (v1.1.7 commit message). With the guard, each fires exactly once.
    for (let i = 0; i < 6; i++) {
      overlay.dispatchEvent(new FocusEvent("focus", { bubbles: false }));
    }

    // Exactly 6 dispatchEvent calls on xtermTextarea — one per outer
    // focus event, NOT 12+ from ping-pong recursion. Without the
    // re-entry guard this count would be much higher (each call
    // recurses through overlayEl.focus() → dispatch → onOverlayFocus).
    expect(dispatchSpy).toHaveBeenCalledTimes(6);

    // Class still applied after the rapid sequence (idempotent).
    expect(xtermRows.classList.contains("xterm-focus")).toBe(true);

    // Test completed in finite time → guard prevented infinite loop.
    expect(true).toBe(true);
  });
});

// ─── D1 PTY-leak guard: readScrollbackChunk fails → DEV warn ─────────
//
// D1 落地后按 replay_id 逐块读取静态历史;首块 IPC 抛错时 handoff 标记
// degraded、解锁 live,并且不得关闭或 dead-mark 已落地 PTY。

describe("Terminal — D1 readScrollbackChunk failure fallback", () => {
  it("readScrollbackChunk rejection → degraded live-only fallback (PTY still alive, tab still mounted)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-readfail", truncated: false };
      }
      if (cmd === "create_shell_session") {
        return { session_id: "sid_readfail" };
      }
      if (cmd === "read_scrollback_chunk") {
        throw new Error("simulated scrollback log corruption");
      }
      if (cmd === "validate_dir") return true;
      return undefined;
    });

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      terminal: {
        tabs: [makeTab("tab_readfail", {
          sessionId: "",
          title: "shell",
          cwd: "/",
          status: "pending",
          createdAt: 0,
        })],
        activeTabId: "tab_readfail",
      },
    });

    const tab = useStore.getState().terminal.tabs[0]!;
    const { rerender } = render(
      <TerminalPanelMulti tabs={[tab]} activeTabId="tab_readfail" />,
    );

    // Wait for mount RAF + D1 trigger + readScrollbackChunk rejection path.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 250));
    });

    // DEV warn must have fired (vitest sets import.meta.env.DEV=true)
    const devWarn = warnSpy.mock.calls.find(
      (c) =>
        typeof c[0] === "string" &&
        c[0].includes("[scrollback] chunked replay fetch failed"),
    );
    expect(devWarn).toBeDefined();

    // The PTY should still be created (createShellSession succeeded)
    // and the tab should NOT be marked dead — fall-through with empty
    // replay keeps the tab alive.
    const finalTab = useStore.getState().terminal.tabs[0]!;
    const finalPane = finalTab.panes["tab_readfail"]!;
    expect(finalPane.sessionId).toBe("sid_readfail");
    expect(finalPane.status).toBe("alive");
    rerender(
      <TerminalPanelMulti tabs={[finalTab]} activeTabId="tab_readfail" />,
    );
    expect(invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "close_shell_session",
    )).toHaveLength(0);

    const overlay = document.querySelector(
      'textarea.terminal-overlay[data-pane-id="tab_readfail"]',
    ) as HTMLTextAreaElement;
    const event = new Event("beforeinput", { bubbles: true, cancelable: true });
    Object.defineProperties(event, {
      data: { value: "a" }, inputType: { value: "insertText" },
    });
    overlay.dispatchEvent(event);
    await expect.poll(() => invokeMock.mock.calls.some(
      ([cmd, args]) => cmd === "write_to_shell" &&
        (args as { args: { session_id: string; data: string } }).args.session_id === "sid_readfail" &&
        (args as { args: { data: string } }).args.data === "a",
    )).toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("discard_scrollback_replay", {
      args: { replay_id: "replay-readfail" },
    });

    warnSpy.mockRestore();
  });

  it("swallows discardScrollbackReplay rejection in finally without unhandledRejection", async () => {
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    try {
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "prepare_scrollback_replay") {
          return { replay_id: "replay-discard-fail", truncated: false };
        }
        if (cmd === "create_shell_session") {
          return { session_id: "sid_discard_fail" };
        }
        if (cmd === "read_scrollback_chunk") {
          throw new Error("chunk_fail");
        }
        if (cmd === "discard_scrollback_replay") {
          throw new Error("discard_ipc_failed");
        }
        if (cmd === "validate_dir") return true;
        return undefined;
      });
      const dfTab = makeTab("tab_df", {
        sessionId: "",
        title: "shell",
        cwd: "/",
        status: "pending",
        createdAt: 0,
      });
      useStore.setState({
        shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
        shellAlive: false,
        terminal: {
          tabs: [dfTab],
          activeTabId: "tab_df",
        },
      });
      render(<TerminalPanelMulti tabs={[dfTab]} activeTabId="tab_df" />);
      await expect.poll(() =>
        invokeMock.mock.calls.some(
          ([cmd, args]) =>
            cmd === "discard_scrollback_replay" &&
            (args as { args?: { replay_id?: string } })?.args?.replay_id === "replay-discard-fail",
        ),
      ).toBe(true);
      await new Promise((r) => setTimeout(r, 10));
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });
});

describe("Terminal — static history preparation and handoff", () => {
  it("prepares before PTY creation, polls empty non-done chunks, and discards after the final chunk", async () => {
    const events: string[] = [];
    let reads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      events.push(cmd);
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-ordered", truncated: false };
      }
      if (cmd === "create_shell_session") return { session_id: "sid_ordered" };
      if (cmd === "read_scrollback_chunk") {
        reads += 1;
        return reads === 1
          ? { data: "", next_offset: 0, done: false, degraded: false }
          : { data: "history\n", next_offset: 1, done: true, degraded: false };
      }
      return undefined;
    });
    useStore.setState({
      scrollbackPersistence: true,
      terminal: {
        tabs: [makeTab("tab_ordered", { status: "pending", sessionId: "" })],
        activeTabId: "tab_ordered",
      },
    });
    render(<TerminalPanelMulti
      tabs={useStore.getState().terminal.tabs}
      activeTabId="tab_ordered"
    />);

    await expect.poll(() => invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "read_scrollback_chunk",
    ).length).toBe(2);
    await expect.poll(() => invokeMock.mock.calls.some(
      ([cmd]) => cmd === "discard_scrollback_replay",
    )).toBe(true);
    expect(events.indexOf("prepare_scrollback_replay")).toBeLessThan(
      events.indexOf("create_shell_session"),
    );
    expect(invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "read_scrollback_chunk",
    )).toHaveLength(2);
    expect(invokeMock).toHaveBeenCalledWith("discard_scrollback_replay", {
      args: { replay_id: "replay-ordered" },
    });
    expect(findPaneById(
      useStore.getState().terminal.tabs,
      "tab_ordered",
    )?.pane.status).toBe("alive");
  });

  it("holds initialCommand until history handoff completes", async () => {
    let releaseRead!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-initial", truncated: false };
      }
      if (cmd === "create_shell_session") return { session_id: "sid_initial" };
      if (cmd === "read_scrollback_chunk") {
        await new Promise<void>((resolve) => { releaseRead = resolve; });
        return { data: "history\n", next_offset: 1, done: true, degraded: false };
      }
      return undefined;
    });
    const tab = {
      ...makeTab("tab_initial", { status: "pending", sessionId: "" }),
      initialCommand: "agent --start",
    };
    useStore.setState({
      scrollbackPersistence: true,
      terminal: { tabs: [tab], activeTabId: "tab_initial" },
    });
    const view = render(<TerminalPanelMulti tabs={[tab]} activeTabId="tab_initial" />);
    await expect.poll(() => invokeMock.mock.calls.some(
      ([cmd]) => cmd === "read_scrollback_chunk",
    )).toBe(true);
    expect(invokeMock.mock.calls.some(([cmd, args]) =>
      cmd === "write_to_shell" &&
      JSON.stringify(args).includes("agent --start")
    )).toBe(false);

    await act(async () => {
      releaseRead();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const landed = useStore.getState().terminal.tabs[0]!;
    view.rerender(<TerminalPanelMulti tabs={[landed]} activeTabId="tab_initial" />);
    await expect.poll(() => invokeMock.mock.calls.some(([cmd, args]) =>
      cmd === "write_to_shell" &&
      JSON.stringify(args).includes("agent --start")
    )).toBe(true);
    const readIndex = invokeMock.mock.calls.findIndex(([cmd]) => cmd === "read_scrollback_chunk");
    const commandIndex = invokeMock.mock.calls.findIndex(([cmd, args]) =>
      cmd === "write_to_shell" && JSON.stringify(args).includes("agent --start")
    );
    expect(commandIndex).toBeGreaterThan(readIndex);
  });

  it("reconnect during a blocked history read schedules one generation-safe replacement", async () => {
    let releaseOldRead!: () => void;
    let releaseNewRead!: () => void;
    const oldReadBlocked = new Promise<void>((resolve) => { releaseOldRead = resolve; });
    const newReadBlocked = new Promise<void>((resolve) => { releaseNewRead = resolve; });
    let createCount = 0;
    let prepareCount = 0;
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "prepare_scrollback_replay") {
        prepareCount += 1;
        return { replay_id: prepareCount === 1 ? "replay-old" : "replay-new", truncated: false };
      }
      if (cmd === "create_shell_session") {
        createCount += 1;
        return { session_id: createCount === 1 ? "sid-old" : "sid-new" };
      }
      if (cmd === "read_scrollback_chunk") {
        const replayId = (payload as { args: { replay_id: string } }).args.replay_id;
        if (replayId === "replay-old") await oldReadBlocked;
        else await newReadBlocked;
        return {
          data: replayId === "replay-old" ? "OLD-HISTORY\n" : "NEW-HISTORY\n",
          next_offset: 1,
          done: true,
          degraded: false,
        };
      }
      return undefined;
    });
    const tab = makeTab("tab_handoff_reconnect", { status: "pending", sessionId: "" });
    useStore.setState({
      scrollbackPersistence: true,
      terminal: { tabs: [tab], activeTabId: tab.id },
    });
    function ReconnectHarness() {
      const tabs = useStore((state) => state.terminal.tabs);
      const activeTabId = useStore((state) => state.terminal.activeTabId);
      return <TerminalPanelMulti tabs={tabs} activeTabId={activeTabId} />;
    }
    render(<ReconnectHarness />);
    await expect.poll(() => invokeMock.mock.calls.some(([cmd, payload]) =>
      cmd === "read_scrollback_chunk" &&
      (payload as { args: { replay_id: string } }).args.replay_id === "replay-old"
    )).toBe(true);

    await act(async () => {
      await reconnectShell(tab.id);
    });
    expect(createCount).toBe(1);
    expect(findPaneById(useStore.getState().terminal.tabs, tab.id)?.pane.status).toBe("pending");

    await act(async () => {
      releaseOldRead();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await expect.poll(() => createCount).toBe(2);
    await expect.poll(() => invokeMock.mock.calls.some(([cmd, payload]) =>
      cmd === "read_scrollback_chunk" &&
      (payload as { args: { replay_id: string } }).args.replay_id === "replay-new"
    )).toBe(true);
    expect(findPaneById(useStore.getState().terminal.tabs, tab.id)?.pane.sessionId).toBe("sid-new");
    expect(xtermWriteLog).not.toContain("xterm:OLD-HISTORY\r\n");

    await installShellOutputRouter();
    const outputListener = listenMock.mock.calls.find(([event]) => event === "shell:output")?.[1] as
      | ((event: { payload: { session_id: string; kind: string; data: string } }) => void)
      | undefined;
    expect(outputListener).toBeDefined();
    act(() => {
      outputListener!({
        payload: { session_id: "sid-new", kind: "stdout", data: btoa("NEW-LIVE") },
      });
    });
    expect(xtermWriteLog).not.toContain("xterm:NEW-LIVE");
    expect(invokeMock.mock.calls.some(([cmd, payload]) =>
      cmd === "close_shell_session" && JSON.stringify(payload).includes("sid-new")
    )).toBe(false);

    await act(async () => {
      releaseNewRead();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await expect.poll(() => xtermWriteLog).toContain("xterm:NEW-LIVE");
    expect(createCount).toBe(2);
    expect(xtermWriteLog.indexOf("xterm:NEW-HISTORY\r\n")).toBeGreaterThanOrEqual(0);
    expect(xtermWriteLog.indexOf("xterm:NEW-HISTORY\r\n")).toBeLessThan(
      xtermWriteLog.indexOf("xterm:NEW-LIVE"),
    );
    expect(invokeMock.mock.calls.some(([cmd, payload]) =>
      cmd === "close_shell_session" && JSON.stringify(payload).includes("sid-new")
    )).toBe(false);
  });

  it("delayed writer: initialCommand waits for the actual history/live drain", async () => {
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-delayed-writer", truncated: false };
      }
      if (cmd === "create_shell_session") return { session_id: "sid_delayed_writer" };
      if (cmd === "read_scrollback_chunk") {
        return { data: "history\n", next_offset: 1, done: true, degraded: false };
      }
      if (cmd === "write_to_shell" && JSON.stringify(args).includes("agent --delayed")) {
        xtermWriteLog.push("command");
      }
      return undefined;
    });
    const tab = {
      ...makeTab("tab_delayed_writer", { status: "pending", sessionId: "" }),
      initialCommand: "agent --delayed",
    };
    useStore.setState({
      scrollbackPersistence: true,
      terminal: { tabs: [tab], activeTabId: "tab_delayed_writer" },
    });
    const view = render(<TerminalPanelMulti tabs={[tab]} activeTabId="tab_delayed_writer" />);
    await expect.poll(() => invokeMock.mock.calls.some(
      ([cmd]) => cmd === "read_scrollback_chunk",
    )).toBe(true);
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 50)); });

    // No writer has registered, so no history has drained and the command must wait.
    expect(xtermWriteLog).not.toContain("xterm:history\r\n");
    expect(xtermWriteLog).not.toContain("command");

    const landed = useStore.getState().terminal.tabs[0]!;
    view.rerender(<TerminalPanelMulti tabs={[landed]} activeTabId="tab_delayed_writer" />);
    await expect.poll(() => xtermWriteLog).toContain("command");
    const historyIndex = xtermWriteLog.indexOf("xterm:history\r\n");
    expect(historyIndex).toBeGreaterThanOrEqual(0);
    expect(historyIndex).toBeLessThan(xtermWriteLog.indexOf("command"));
  });
});

// ─── D1 PTY-leak guard: createShellSession fails → orphan cleanup (line 1134-1140) ─
//
// Terminal.tsx:1124-1140 catches errors during the D1 boot sequence.
// If `createShellSession` succeeds but a downstream step throws AFTER
// session creation, the outer catch runs `closeShellSession(createdSessionId)`
// to free the orphaned PTY. Without this guard, every D1 mid-pipeline failure
// leaks a PTY process + its scrollback log file on disk.

describe("Terminal — D1 orphan cleanup on mid-pipeline failure (line 1134-1140)", () => {
  it("createShellSession succeeds + post-create step throws → orphaned session close-shell-session called (PTY leak guard)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        return { session_id: "sid_orphan" };
      }
      return undefined;
    });

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      scrollbackPersistence: false, // skip readScrollbackChunk — outer catch only
      terminal: {
        tabs: [makeTab("tab_orphan", {
          sessionId: "",
          title: "shell",
          cwd: "/",
          status: "pending",
          createdAt: 0,
        })],
        activeTabId: "tab_orphan",
      },
    });

    const tab = useStore.getState().terminal.tabs[0]!;

    // Override setPaneSessionId to throw AFTER capture. This propagates out
    // of the D1 try block (Terminal.tsx:1058 fires the call), past
    // readScrollbackChunk, to the outer catch at line 1124 — where
    // `createdSessionId` (line 1053) has already been set to "sid_orphan",
    // so the PTY-leak guard at line 1133 closes it.
    const realSetPaneSessionId = useStore.getState().setPaneSessionId;
    useStore.setState((s) => ({
      ...s,
      setPaneSessionId: () => {
        throw new Error("simulated setPaneSessionId failure mid-D1");
      },
    }));

    render(<TerminalPanelMulti tabs={[tab]} activeTabId="tab_orphan" />);

    // Wait for D1 to fire: mount RAF + D1 trigger + createShellSession
    // IPC + setPaneSessionId throws + outer catch → closeShellSession.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 300));
    });

    // closeShellSession should have been called with the orphaned sid
    // (line 1135 — the PTY-leak guard).
    const closeCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    );
    expect(closeCalls.length).toBeGreaterThanOrEqual(1);
    expect(closeCalls.some((c) => JSON.stringify(c[1]).includes("sid_orphan"))).toBe(true);

    // DEV warn should have fired (either line 1126 or 1138 — both round-100 D1)
    const d1Warn = warnSpy.mock.calls.find(
      (c) => typeof c[0] === "string" && c[0].includes("[round-100 D1]"),
    );
    expect(d1Warn).toBeDefined();

    // Restore setPaneSessionId for subsequent tests.
    useStore.setState({ setPaneSessionId: realSetPaneSessionId });
    warnSpy.mockRestore();
  });
});
// ─── round-130 (2026-07-20): boot 预热 pending tabs ─────────────────────
//
// 用户报告:"切换 tab 晃眼"。根因之一:v27/round-100 之后重启 app,所有
// 恢复的 tab 都是 pending,PTY 懒创建 —— 第一次切到某 tab 才跑 D1
// (createShellSession IPC + 最多 ~7.5MB scrollback replay 灌屏),
// 用户看到"空白 → 整屏文本洪水 → prompt"。
//
// 修复:boot 完成后 prewarmPendingTabs() 后台串行为每个 pending tab 跑
// 它自己的 D1(经 registerTabD1 注册的闭包 —— PTY 创建仍只走 D1,
// 不违反 CLAUDE.md 单一入口不变量)。隐藏 tab 容器 0×0 fit 量不到尺寸,
// 用 recordFittedPtySize 记录的全局代理尺寸(所有 tab 共享同一 pane)。
//
// 这些测试锁定:
//   1. 预热为后台 pending tab 创建 PTY,尺寸 = 代理尺寸,不抢 activeTabId
//   2. 无代理尺寸 → 整体放弃,tab 保持 pending(退回懒创建,不 spawn 错尺寸 PTY)
//   3. dead / alive tab 不被预热触碰

describe("Terminal — round-130 boot prewarm", () => {
  function seedAliveActivePlusPending() {
    useStore.setState({
      shell: { sessionId: "sid_1", shell: "/bin/zsh", cwd: "/" },
      shellAlive: true,
      terminal: {
        tabs: [
          makeTab("tab_1", { sessionId: "sid_1", title: "shell", cwd: "/", status: "alive", createdAt: 0 }),
          makeTab("tab_2", { sessionId: "", title: "tab 2", cwd: "/", status: "pending", createdAt: 1 }),
        ],
        activeTabId: "tab_1",
      },
    });
  }

  it("prewarm: background pending tab gets PTY at proxy fitted size without stealing active", async () => {
    seedAliveActivePlusPending();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        return { session_id: "sid_prewarm_2" };
      }
      if (cmd === "read_scrollback_chunk") {
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    // 可见 tab 已量过尺寸(模拟 active tab 的 fit 记录)
    recordFittedPtySize("tab_1", 177, 45);

    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    await act(async () => {
      await prewarmPendingTabs();
    });

    const createCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    );
    expect(createCalls).toHaveLength(1);
    const args = (createCalls[0]?.[1] as { args: Record<string, unknown> })
      .args;
    expect(args.tab_id).toBe("tab_2");
    expect(args.cols).toBe(177);
    expect(args.rows).toBe(45);

    // tab_2 翻 alive + 拿到 sessionId;activeTabId 不被抢
    const tab2 = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === "tab_2");
    expect(tab2?.panes["tab_2"]?.status).toBe("alive");
    expect(tab2?.panes["tab_2"]?.sessionId).toBe("sid_prewarm_2");
    expect(useStore.getState().terminal.activeTabId).toBe("tab_1");
  });

  it("prewarm: no proxy dims recorded → tabs stay pending (lazy-D1 fallback, no wrong-size PTY)", async () => {
    seedAliveActivePlusPending();
    // 故意不 recordFittedPtySize —— 模拟可见 tab 还没量过尺寸
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    await act(async () => {
      await prewarmPendingTabs({ proxyWaitMs: 150 });
    });

    const createCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    );
    expect(createCalls).toHaveLength(0);
    expect(
      useStore.getState().terminal.tabs.find((t) => t.id === "tab_2")
        ?.panes["tab_2"]?.status,
    ).toBe("pending");
  });

  it("prewarm: dead + alive tabs are never touched", async () => {
    useStore.setState({
      shell: { sessionId: "sid_1", shell: "/bin/zsh", cwd: "/" },
      shellAlive: true,
      terminal: {
        tabs: [
          makeTab("tab_1", { sessionId: "sid_1", title: "shell", cwd: "/", status: "alive", createdAt: 0 }),
          makeTab("tab_dead", { sessionId: "", title: "dead", cwd: "/", status: "dead", createdAt: 1 }),
        ],
        activeTabId: "tab_1",
      },
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    await act(async () => {
      await prewarmPendingTabs();
    });

    const createCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    );
    expect(createCalls).toHaveLength(0);
    expect(
      useStore.getState().terminal.tabs.find((t) => t.id === "tab_dead")
        ?.panes["tab_dead"]?.status,
    ).toBe("dead");
  });
});

// ─── round-131 (2026-07-20): review fixes for round-130 prewarm ─────────────
//
// round-130 review (4-finder) 确认的问题,本 describe 逐项锁定:
//
//   F1 HIGH — prewarm D1 in-flight 期间 tab 被关闭 → 孤儿 PTY 泄漏。
//     variant a: unmount 已 commit(cancelled=true)→ doCreate 的
//       `if (cancelled) return` 跳过 catch 里的孤儿清理。
//     variant b: store 已移除但 unmount 未 commit(cancelled=false)→
//       setTabSessionId 静默 no-op(idx===-1),D1 继续跑完,
//       createdSessionId=null 主动解除泄漏守卫。
//     修:post-create 增加 closeOrphanedSession + landed 复查。
//   F2 MED — doCreate 入口 `tab?.status !== "pending"` 用的是 mount 时
//     闭包捕获的 tab(deps [tab?.id] 不随 status 重跑)。persisted dead
//     tab 经 reconnectShell 翻 pending 后,捕获值仍是 "dead" → 入口
//     永久 no-op(master 既有潜伏 bug),prewarm 循环还会反复命中同一
//     tab 空转。修:入口 fresh-read + prewarm attempted-set 守卫。
//   F4 MED — prewarm 触发的 D1 失败不得把用户从未看过的 tab 标 dead,
//     回退 pending 留给激活时懒路径重试。
//   F5 LOW — 单个 D1 hang(RAF throttle / IPC 卡死)不得拖死整条
//     串行预热链,per-tab 超时跳过。

describe("Terminal — round-131 prewarm review fixes", () => {
  function seedActivePlusTwoPending() {
    useStore.setState({
      shell: { sessionId: "sid_1", shell: "/bin/zsh", cwd: "/" },
      shellAlive: true,
      terminal: {
        tabs: [
          makeTab("tab_1", { sessionId: "sid_1", title: "shell", cwd: "/", status: "alive", createdAt: 0 }),
          makeTab("tab_2", { sessionId: "", title: "tab 2", cwd: "/", status: "pending", createdAt: 1 }),
          makeTab("tab_3", { sessionId: "", title: "tab 3", cwd: "/", status: "pending", createdAt: 2 }),
        ],
        activeTabId: "tab_1",
      },
    });
  }

  async function waitForCreateCall(timeoutMs = 2000) {
    const start = Date.now();
    for (;;) {
      const seen = invokeMock.mock.calls.some(
        (c) => c[0] === "create_shell_session",
      );
      if (seen) return;
      if (Date.now() - start > timeoutMs) {
        throw new Error("timed out waiting for create_shell_session IPC");
      }
      await new Promise((r) => setTimeout(r, 20));
    }
  }

  it("F1-a: tab unmounted during in-flight prewarm D1 → orphan PTY closed", async () => {
    seedActivePlusTwoPending();
    let resolveCreate: ((v: { session_id: string }) => void) | null = null;
    let firstCreateSeen = false;
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "create_shell_session") {
        // 只有第一个 create(tab_2)挂起等手动 resolve;prewarm 链后续
        // tab(tab_3)立即成功,避免链尾悬挂污染后续测试。
        if (!firstCreateSeen) {
          firstCreateSeen = true;
          return new Promise((r) => {
            resolveCreate = r;
          });
        }
        const tabId = (payload as { args: { tab_id: string } }).args.tab_id;
        return { session_id: `sid_${tabId}` };
      }
      if (cmd === "read_scrollback_chunk") {
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    const { unmount } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />,
    );

    let prewarmDone = false;
    const prewarmPromise = prewarmPendingTabs().then(() => {
      prewarmDone = true;
    });
    await act(async () => {
      await waitForCreateCall();
    });

    // createShellSession IPC in-flight 时 unmount(tab 被关)→ cancelled=true
    unmount();
    await act(async () => {
      resolveCreate?.({ session_id: "sid_orphan_a" });
      await prewarmPromise;
    });
    expect(prewarmDone).toBe(true);

    // 孤儿 PTY 必须被关闭 —— pre-fix:`if (cancelled) return` 直接 return,
    // 不经过 catch 的孤儿清理,close_shell_session 0 次。
    const closeCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    );
    expect(closeCalls).toHaveLength(1);
    expect(JSON.stringify(closeCalls[0]?.[1])).toContain("sid_orphan_a");
  });

  it("F1-b: tab removed from store during in-flight prewarm D1 (no unmount) → orphan PTY closed", async () => {
    seedActivePlusTwoPending();
    let resolveCreate: ((v: { session_id: string }) => void) | null = null;
    let firstCreateSeen = false;
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "create_shell_session") {
        if (!firstCreateSeen) {
          firstCreateSeen = true;
          return new Promise((r) => {
            resolveCreate = r;
          });
        }
        const tabId = (payload as { args: { tab_id: string } }).args.tab_id;
        return { session_id: `sid_${tabId}` };
      }
      if (cmd === "read_scrollback_chunk") {
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    const prewarmPromise = prewarmPendingTabs();
    await act(async () => {
      await waitForCreateCall();
    });

    // store 先移除 tab_2,React unmount 尚未 commit(cancelled 仍 false)
    // —— setPaneSessionId 将静默 no-op(pane 找不到)。
    act(() => {
      useStore
        .getState()
        .setTerminalTabs(
          useStore.getState().terminal.tabs.filter((t) => t.id !== "tab_2"),
        );
    });
    await act(async () => {
      resolveCreate?.({ session_id: "sid_orphan_b" });
      await prewarmPromise;
    });

    // pre-fix: setTabSessionId no-op 后 D1 继续跑完,createdSessionId=null
    // 主动解除泄漏守卫,PTY 永久泄漏。
    const closeCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    );
    expect(closeCalls).toHaveLength(1);
    expect(JSON.stringify(closeCalls[0]?.[1])).toContain("sid_orphan_b");
  });

  it("F2: dead-mounted tab flipped to pending (reconnect) → D1 entry fresh-reads status and creates PTY", async () => {
    // tab_2 以 dead mount(persisted dead tab 重启恢复)。doCreateRef
    // effect deps [tab?.id],闭包捕获的 tab.status 永远是 "dead"。
    useStore.setState({
      shell: { sessionId: "sid_1", shell: "/bin/zsh", cwd: "/" },
      shellAlive: true,
      terminal: {
        tabs: [
          makeTab("tab_1", { sessionId: "sid_1", title: "shell", cwd: "/", status: "alive", createdAt: 0 }),
          makeTab("tab_2", { sessionId: "", title: "tab 2", cwd: "/", status: "dead", createdAt: 1 }),
        ],
        activeTabId: "tab_1",
      },
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        return { session_id: "sid_recon_2" };
      }
      if (cmd === "read_scrollback_chunk") {
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    // 模拟 reconnectShell:dead → pending(组件不 remount,props 不变,
    // doCreate 闭包捕获的 status 仍是 "dead")。
    act(() => {
      useStore.getState().setTerminalTabs(
        useStore.getState().terminal.tabs.map((t) =>
          t.id === "tab_2"
            ? {
                ...t,
                panes: {
                  ...t.panes,
                  tab_2: { ...t.panes["tab_2"]!, status: "pending" as const },
                },
              }
            : t,
        ),
      );
    });

    await act(async () => {
      await prewarmPendingTabs();
    });

    // pre-fix: doCreate 入口 stale-capture "dead" ≠ "pending" → 永久
    // no-op,0 次 create(master 既有 reconnect-失败潜伏 bug 的锁)。
    const createCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    );
    expect(createCalls).toHaveLength(1);
    const args = (createCalls[0]?.[1] as { args: Record<string, unknown> })
      .args;
    expect(args.tab_id).toBe("tab_2");
    expect(
      useStore.getState().terminal.tabs.find((t) => t.id === "tab_2")
        ?.panes["tab_2"]?.status,
    ).toBe("alive");
  });

  it("F4: createShellSession rejects during prewarm → tab reverted to pending, not dead", async () => {
    seedActivePlusTwoPending();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        throw new Error("spawn EAGAIN (transient boot resource pressure)");
      }
      if (cmd === "read_scrollback_chunk") {
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    await act(async () => {
      await prewarmPendingTabs();
    });

    // pre-fix: D1 catch 把 tab 标 dead —— 用户从未看过这个 tab,dead
    // 是"用户看着它失败"的语义,后台预热失败应回退 pending 留懒路径。
    const tab2 = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === "tab_2");
    expect(tab2?.panes["tab_2"]?.status).toBe("pending");
    const tab3 = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === "tab_3");
    expect(tab3?.panes["tab_3"]?.status).toBe("pending");
  });

  it("F5: hanging D1 → per-tab timeout lets the chain continue to the next tab", async () => {
    seedActivePlusTwoPending();
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "create_shell_session") {
        const tabId = (payload as { args: { tab_id: string } }).args.tab_id;
        if (tabId === "tab_2") {
          // tab_2 的 IPC 永远 hang(模拟 RAF throttle / IPC 卡死)
          return new Promise(() => {});
        }
        return { session_id: `sid_${tabId}` };
      }
      if (cmd === "read_scrollback_chunk") {
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    await act(async () => {
      await prewarmPendingTabs({ proxyWaitMs: 50, perTabTimeoutMs: 150 });
    });

    // pre-fix: prewarm 卡在 tab_2 的 hanging D1 上,tab_3 永远轮不到,
    // 测试在 await prewarmPendingTabs 处超时。
    const createCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "create_shell_session",
    );
    expect(createCalls).toHaveLength(2);
    const tab3 = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === "tab_3");
    expect(tab3?.panes["tab_3"]?.status).toBe("alive");
    expect(tab3?.panes["tab_3"]?.sessionId).toBe("sid_tab_3");
    // tab_2 保持 pending(D1 超时跳过,退回激活时懒创建)
    const tab2 = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === "tab_2");
    expect(tab2?.panes["tab_2"]?.status).toBe("pending");
  });
});

// ─── round-131 review 2nd pass (2026-07-20): F4 revert 的 EOF 风味缺口 ──────
//
// prewarm 的 dead→pending 回退必须只针对 D1-失败风味的 dead(catch 标
// dead 时清空了 sessionId)。router EOF dead-flip 保留 sessionId ——
// prewarm D1 成功(setTabSessionId 落地 S1)后 zsh 在 D1 剩余窗口内
// 退出(壳 wrapper 立即 exit),EOF dead-flip 后若被 revert,会产生
// "pending + 非空 sessionId":违反 reconnect.ts R4-C 依赖的不变量,
// reconnectShell early-return,S1 的 Rust session + /tmp/kaya-<uuid>
// zdotdir 永久泄漏;且 revert 路径没有 resetScrollbackState,retry 的
// static-history handoff 会被 stale readyTabs entry 吞掉。EOF dead 是真实
// 死亡,保留 dead 让用户走 reconnect 按钮。

describe("Terminal — round-131 2nd pass: prewarm revert EOF-flavor guard", () => {
  it("EOF-flavor dead (sessionId preserved) during prewarm D1 → NOT reverted to pending", async () => {
    useStore.setState({
      shell: { sessionId: "sid_1", shell: "/bin/zsh", cwd: "/" },
      shellAlive: true,
      terminal: {
        tabs: [
          makeTab("tab_1", { sessionId: "sid_1", title: "shell", cwd: "/", status: "alive", createdAt: 0 }),
          makeTab("tab_2", { sessionId: "", title: "tab 2", cwd: "/", status: "pending", createdAt: 1 }),
        ],
        activeTabId: "tab_1",
      },
    });
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "prepare_scrollback_replay") {
        const tabId = (payload as { args: { tab_id: string } }).args.tab_id;
        return { replay_id: `replay_${tabId}`, truncated: false };
      }
      if (cmd === "create_shell_session") {
        const tabId = (payload as { args: { tab_id: string } }).args.tab_id;
        return { session_id: `sid_${tabId}` };
      }
      if (cmd === "read_scrollback_chunk") {
        // 模拟 EOF:D1 的剩余窗口内 zsh 退出 —— router EOF dead-flip
        // 保留 sessionId(与 D1-catch dead-mark 清 sessionId 不同)。
        useStore.getState().setTerminalTabs(
          useStore.getState().terminal.tabs.map((t) =>
            t.id === "tab_2"
              ? {
                  ...t,
                  panes: {
                    ...t.panes,
                    tab_2: { ...t.panes["tab_2"]!, status: "dead" as const },
                  },
                }
              : t,
          ),
        );
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    recordFittedPtySize("tab_1", 177, 45);
    const tabs = useStore.getState().terminal.tabs;
    render(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);

    await act(async () => {
      await prewarmPendingTabs();
    });

    const tab2 = useStore
      .getState()
      .terminal.tabs.find((t) => t.id === "tab_2");
    // pre-fix: revert 不区分风味 → tab_2 变 "pending" + sessionId
    // "sid_tab_2"(不变量破坏 + 泄漏)。post-fix: 保持 dead + sessionId。
    expect(tab2?.panes["tab_2"]?.status).toBe("dead");
    expect(tab2?.panes["tab_2"]?.sessionId).toBe("sid_tab_2");
  });
});

// ─── E11 (2026-09-18):D1 静默 bail 的有界重试 / 自愈 / 看门狗 ──────────
//
// 黑盒缺陷:「+」/ ⌘T 新建 tab 标题停在 "shell"、终端永久空白,切走再
// 切回也不恢复。根因:D1 的「条件未就绪」bail(xterm 未就绪 / fit 抛异常 /
// 0 尺寸 / 隐藏且无代理尺寸)裸 return,pane 永久卡 pending;而 D1 一旦
// 楔死(某个 await 永不 settle),inFlightD1 占位永不释放,trigger effect
// 的重试全部被 dedupe 吞掉。
// 修复(Terminal.tsx doCreateRef effect 内的 E11 注释):
//   - 可见 pane 的瞬态 bail → 有界退避重试,耗尽翻 dead + app_log;
//   - 隐藏 pane 的 defer → 不占重试预算,靠激活 trigger / ResizeObserver
//     补踢自愈(容器从 display:none 变可见时 RO 必触发);
//   - 30s 看门狗 → 楔死尝试解除占位 + 翻 dead,迟到的 body 由
//     attemptStale 检查点拦下并走孤儿清理。
// 退避序列 / 看门狗超时经 __setD1*ForTests 缩短,测试不付真实墙钟。

describe("Terminal — E11: D1 bail 有界重试与自愈", () => {
  // 与生产 TerminalPanelWrapper(App.tsx)同构:订阅 store,让 status
  // 变化驱动重渲染 —— 裸 TerminalPanelMulti 的 tabs 是 mount 时捕获的
  // 固定 prop,trigger effect 的 pane?.status 依赖不会随 store 更新,
  // 无法覆盖「dead → pending → trigger 重跑」这类重连路径。
  function Harness() {
    const tabs = useStore((s) => s.terminal.tabs);
    const activeTabId = useStore((s) => s.terminal.activeTabId);
    return <TerminalPanelMulti tabs={tabs} activeTabId={activeTabId} />;
  }

  function seedSinglePendingTab() {
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      terminal: {
        tabs: [
          makeTab("tab_1", {
            sessionId: "",
            title: "shell",
            cwd: "/",
            status: "pending",
            createdAt: 0,
          }),
        ],
        activeTabId: "tab_1",
      },
    });
  }

  const paneStatus = () =>
    useStore.getState().terminal.tabs[0]?.panes["tab_1"]?.status;
  const paneSessionId = () =>
    useStore.getState().terminal.tabs[0]?.panes["tab_1"]?.sessionId;
  const createCalls = () =>
    invokeMock.mock.calls.filter((c) => c[0] === "create_shell_session");
  const appLogArgs = () =>
    invokeMock.mock.calls
      .filter((c) => c[0] === "app_log_append")
      .map(
        (c) =>
          (c[1] as {
            args?: {
              tag?: string;
              payload?: {
                reason?: string;
                attempts?: number;
                outcome?: string;
                timeoutStreak?: number;
                reasons?: string;
              };
            };
          })?.args,
      );
  const appLogTags = () => appLogArgs().map((a) => a?.tag);

  // D1-6D round 1 (review I2):历史准备与 PTY 创建**解耦** —— prepare
  // 先发起(不挡路),PTY 创建不等它;lease 只有在「快照早于新会话输出」
  // 时才可用,否则放弃(迟到 lease 丢弃,不得污染新实例)。
  //
  // 本用例锁的是新契约:prepare 一直 pending 时,PTY **照常**创建(不被
  // 历史准备挡住),静态回放降级(history-degraded 提示),迟到的 lease
  // 被丢弃。
  it("历史准备一直 pending → PTY 照常创建(不被历史准备挡住),迟到 lease 被丢弃", async () => {
    let resolvePrepare!: (value: { replay_id: string; truncated: boolean }) => void;
    const preparing = new Promise<{ replay_id: string; truncated: boolean }>((resolve) => {
      resolvePrepare = resolve;
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") return preparing;
      if (cmd === "create_shell_session") return { session_id: "sid_after_prepare" };
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedSinglePendingTab();
    render(<Harness />);
    await expect.poll(() => invokeMock.mock.calls.some(
      ([cmd]) => cmd === "prepare_scrollback_replay",
    )).toBe(true);

    // prepare 仍在 pending:PTY 必须**已经**建出来(历史准备不挡路)。
    await expect.poll(() => createCalls().length, { timeout: D1_POLL_TIMEOUT_MS }).toBe(1);
    await expect.poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS }).toBe("alive");
    expect(paneSessionId()).toBe("sid_after_prepare");
    // 静态回放降级(明确提示),但没有看门狗超时 / give-up。
    await expect
      .poll(
        () =>
          appLogArgs().some(
            (a) =>
              a?.tag === "d1-degraded" &&
              (a?.payload?.reasons ?? "").includes("history-degraded"),
          ),
        { timeout: D1_POLL_TIMEOUT_MS },
      )
      .toBe(true);
    expect(appLogTags()).not.toContain("d1-timeout");
    expect(appLogTags()).not.toContain("d1-give-up");

    // 迟到的 lease 必须被丢弃(不得写进已落地的实例)。
    await act(async () => {
      resolvePrepare({ replay_id: "replay-late", truncated: false });
      await new Promise((resolve) => setTimeout(resolve, 50));
    });
    await expect.poll(() => invokeMock.mock.calls.filter(
      (c) => c[0] === "discard_scrollback_replay",
    ).length).toBeGreaterThan(0);
    expect(paneSessionId()).toBe("sid_after_prepare");
    expect(createCalls()).toHaveLength(1);
  });

  it("可见 pane + fit 持续抛异常 → 有界退避重试 → 耗尽翻 dead + d1-give-up app_log", async () => {
    __setD1RetryDelaysForTests([10, 20, 40]);
    fitThrowControl.throwRemaining = Infinity; // fit 恒抛(渲染器持续未就绪)
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_e11_dead" };
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    // 条件驱动:重试预算(1 初始 + 3 退避)耗尽后 pane 必须翻 dead。
    // pre-fix: pane 永远停 "pending"(首次 bail 裸 return,无重试)。
    await expect
      .poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe("dead");
    // bail 发生在 createShellSession 之前,IPC 从未发起。
    expect(createCalls()).toHaveLength(0);
    // 诊断面:至少一条 d1-retry + 最终 d1-give-up。
    expect(appLogTags()).toContain("d1-retry");
    expect(appLogTags()).toContain("d1-give-up");
  });

  it("可见 pane + fit 瞬态抛异常 → 退避重试自愈 → pane alive,不翻 dead", async () => {
    __setD1RetryDelaysForTests([10, 20, 40]);
    fitThrowControl.throwRemaining = Infinity; // 先恒抛,观察到重试后放行
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_e11_ok" };
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    // 先等到第一次 bail+retry 发生(条件驱动,不靠墙钟阈值)…
    await expect
      .poll(() => appLogTags().includes("d1-retry"), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe(true);
    // …再让条件就绪:下一次重试应当成功建会话。
    fitThrowControl.throwRemaining = 0;
    await expect
      .poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe("alive");
    expect(paneSessionId()).toBe("sid_e11_ok");
    expect(createCalls()).toHaveLength(1);
    expect(appLogTags()).not.toContain("d1-give-up");
  });

  it("隐藏容器 + 无代理尺寸 → 静默 defer(不占重试预算/不翻 dead);容器变可见 + RO 触发 → 补踢 D1 自愈", async () => {
    __setD1RetryDelaysForTests([10, 20, 40]);
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_e11_hidden" };
      return undefined;
    });
    seedSinglePendingTab();
    // 模拟 chat-focused:整个终端 pane 包在 hidden 祖先里
    // (TerminalPanelMulti 自身的 hidden 只按 activeTabId 翻,这里需要
    // 一个额外的 hidden 祖先模拟 App.tsx 的 .pane-terminal[hidden])。
    const { rerender } = render(
      <div hidden>
        <Harness />
      </div>,
    );

    // D1 首跑(jsdom 无 document.fonts → 80ms fallback + 2×RAF ≈ 112ms)
    // 之后再多等一段:隐藏 + 无代理尺寸 → defer,不发 IPC、不翻 dead、
    // 不烧重试预算(无 d1-retry 日志)。
    // v2.3.3 review R1:defer 路径【没有任何可观测信号】(defer 的定义
    // 就是无动作、无日志),负向断言只能先等「D1 首跑窗口」过去。
    // 400ms 与实现的 80ms fonts fallback 常量显式耦合(≈3.5×,含 2×RAF
    // 与慢 runner 余量);若极端负载下 D1 首跑晚于该窗口,负向断言会因
    // 「D1 根本没跑过」vacuously 通过 —— 已知脆弱性,正向路径(下方
    // RO 补踢 → alive)是条件驱动的,不受影响。
    await act(async () => {
      await new Promise((r) => setTimeout(r, 400));
    });
    expect(createCalls()).toHaveLength(0);
    expect(paneStatus()).toBe("pending");
    expect(appLogTags()).not.toContain("d1-retry");
    expect(appLogTags()).not.toContain("d1-give-up");

    // 容器变可见(viewMode chat-focused → split 的 DOM 等价)。注意:
    // isThisTabActive / pane.status 都没变,trigger effect 不重跑 ——
    // E11 前这里没有任何恢复路径(pane 永久卡 pending);修复后由
    // ResizeObserver 回调里的 doCreate 补踢接管。
    rerender(
      <div>
        <Harness />
      </div>,
    );
    act(() => {
      for (const ro of mockROInstances) ro.cb();
    });

    await expect
      .poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe("alive");
    expect(createCalls()).toHaveLength(1);
    expect(appLogTags()).not.toContain("d1-give-up");
  });

  it("D1 看门狗:可见 pane 单次超时(睡眠冻结场景)→ 自动补踢第二轮成功,全程不翻 dead(2026-10-02 实例回归)", async () => {
    // 2026-10-02 实例(app-2026-10-02.jsonl 01:08:28):整页 reload 后所有
    // pane 并发 D1,机器睡眠把在途尝试整体冻结,唤醒瞬间看门狗集体超时 ——
    // 旧逻辑把唯一可见 pane 一击翻 dead,「dead stays dead」持久化,重启后
    // 用户看到「已断开」。修复后:首次超时 released-visible + 自动补踢,
    // 第二轮在已唤醒的环境里正常完成,全程无 dead / 无 give-up。
    __setD1AttemptTimeoutForTests(150);
    let resolveHung: ((v: { session_id: string }) => void) | null = null;
    let createCount = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        createCount += 1;
        if (createCount === 1) {
          // 第一次:永不 resolve(模拟睡眠冻结的 IPC),握住 resolver 模拟迟到恢复
          return new Promise((r) => {
            resolveHung = r;
          });
        }
        return { session_id: `sid_wake_${createCount}` };
      }
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    // 看门狗超时 → released-visible + 0ms 自动补踢 → 第二轮成功。
    // pre-fix:第一次超时即将可见 pane 翻 dead。
    await expect.poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS }).toBe("alive");
    expect(paneSessionId()).toBe("sid_wake_2");
    expect(createCount).toBe(2);
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-timeout" &&
          a?.payload?.outcome === "released-visible" &&
          a?.payload?.timeoutStreak === 1,
      ),
    ).toBe(true);
    expect(appLogTags()).not.toContain("d1-give-up");

    // 冻结的第一次 IPC 迟到恢复:body 在 attemptStale 检查点打住,已建出
    // 的旧会话被孤儿清理,store 里的新 sessionId 不被覆盖。
    const closeCallsBefore = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    ).length;
    resolveHung!({ session_id: "sid_frozen_late" });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 200));
    });
    expect(paneStatus()).toBe("alive");
    expect(paneSessionId()).toBe("sid_wake_2");
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "close_shell_session")
        .length,
    ).toBe(closeCallsBefore + 1);
  });

  it("D1 看门狗:成功落 alive 复位连续超时计数(2026-10-02 review B3)—— 重连后新生命周期首次超时从 1 计起,不残留旧 streak", async () => {
    // 回归链:streak 残留 1-2 → 会话 EOF → 重连 → 新生命周期首次超时
    // 即累计到上限,一击翻 dead(pre-fix:成功路径只在
    // liveStatus !== "pending" 入口复位,而 trigger effect 有 pending
    // 守卫,alive 翻转到不了那里)。
    __setD1AttemptTimeoutForTests(150);
    let createCount = 0;
    let hangNextCreate = true;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        createCount += 1;
        if (hangNextCreate) {
          hangNextCreate = false;
          return new Promise(() => {});
        }
        return { session_id: `sid_s_${createCount}` };
      }
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    // 生命周期 1 至少经历一次看门狗超时后成功。慢 runner 可能需要多次
    // 补踢,测试不能把成功时的 IPC 次数写死。
    await expect.poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS }).toBe("alive");
    const firstLifecycleCreates = createCount;
    expect(firstLifecycleCreates).toBeGreaterThanOrEqual(2);
    expect(paneSessionId()).toBe(`sid_s_${firstLifecycleCreates}`);
    const releasedVisibleCount = () =>
      appLogArgs().filter(
        (a) =>
          a?.tag === "d1-timeout" && a?.payload?.outcome === "released-visible",
      ).length;
    const firstLifecycleTimeouts = releasedVisibleCount();
    expect(firstLifecycleTimeouts).toBeGreaterThanOrEqual(1);

    // 模拟会话 EOF + 用户重连(与既有用例同款直写 store):alive →
    // pending,trigger effect 起新一轮生命周期,其首次 IPC 同样挂起。
    hangNextCreate = true;
    act(() => {
      const st = useStore.getState();
      st.setTerminalTabs(
        st.terminal.tabs.map((t) => ({
          ...t,
          panes: {
            ...t.panes,
            tab_1: {
              ...t.panes["tab_1"]!,
              status: "pending" as const,
              sessionId: "",
            },
          },
        })),
      );
    });

    await expect
      .poll(() => createCount, { timeout: D1_POLL_TIMEOUT_MS })
      .toBeGreaterThanOrEqual(firstLifecycleCreates + 1);
    await expect
      .poll(releasedVisibleCount, { timeout: D1_POLL_TIMEOUT_MS })
      .toBeGreaterThanOrEqual(firstLifecycleTimeouts + 1);
    // 关键断言:新生命周期的首次 released-visible 必须从 1 计起,不能
    // 残留上一生命周期的 streak;pre-fix 这里会大于 1。
    const releasedVisible = appLogArgs().filter(
      (a) =>
        a?.tag === "d1-timeout" && a?.payload?.outcome === "released-visible",
    );
    expect(releasedVisible[firstLifecycleTimeouts]?.payload?.timeoutStreak).toBe(1);
  }, 3 * D1_POLL_TIMEOUT_MS);

  it("D1 看门狗:可见 pane 连续 3 次 IPC 楔死(真挂死)→ 中途自动补踢不翻 dead,第 3 次才翻 dead;重连新一轮成功;迟到的旧会话被孤儿清理", async () => {
    __setD1AttemptTimeoutForTests(150);
    const hungResolvers: Array<(v: { session_id: string }) => void> = [];
    let createCount = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        createCount += 1;
        if (createCount <= 3) {
          // 前三次:永不 resolve(模拟 IPC 真挂死),握住 resolver 模拟迟到恢复
          return new Promise((r) => {
            hungResolvers.push(r);
          });
        }
        return { session_id: `sid_new_${createCount}` };
      }
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    // 第 1、2 次超时:released-visible + 自动补踢(无需用户动作),pane
    // 保持 pending —— 三次尝试均由补踢链自动发起(createCount 自己涨到 3)。
    await expect.poll(() => createCount, { timeout: D1_POLL_TIMEOUT_MS }).toBe(3);
    // 第 3 次连续超时:真挂死判定,翻 dead。
    await expect.poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS }).toBe("dead");
    const releasedVisible = appLogArgs().filter(
      (a) =>
        a?.tag === "d1-timeout" && a?.payload?.outcome === "released-visible",
    );
    expect(releasedVisible).toHaveLength(2);
    expect(releasedVisible.map((a) => a?.payload?.timeoutStreak)).toEqual([1, 2]);
    const giveUps = appLogArgs().filter(
      (a) => a?.tag === "d1-give-up" && a?.payload?.reason === "d1-timeout",
    );
    expect(giveUps).toHaveLength(1);
    expect(giveUps[0]?.payload?.timeoutStreak).toBe(3);

    // 模拟用户重连(dead → pending):trigger effect 必须起**全新**一轮
    // 尝试(占位已解除),而不是并入悬挂的旧 Promise。
    act(() => {
      const st = useStore.getState();
      st.setTerminalTabs(
        st.terminal.tabs.map((t) => ({
          ...t,
          panes: {
            ...t.panes,
            tab_1: { ...t.panes["tab_1"]!, status: "pending" as const },
          },
        })),
      );
    });
    await expect.poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS }).toBe("alive");
    expect(paneSessionId()).toBe("sid_new_4");
    expect(createCount).toBe(4);

    // 旧 IPC 迟到恢复:body 在 attemptStale 检查点打住,已建出的旧会话
    // 被孤儿清理(close_shell_session),store 里的新 sessionId 不被覆盖。
    const closeCallsBefore = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    ).length;
    hungResolvers[0]!({ session_id: "sid_hung_late" });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 200));
    });
    expect(paneStatus()).toBe("alive");
    expect(paneSessionId()).toBe("sid_new_4");
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "close_shell_session")
        .length,
    ).toBe(closeCallsBefore + 1);
  });

  it("慢但健康的逐块读取超过 D1 看门狗时，已落地 PTY 仍可写", async () => {
    __setD1AttemptTimeoutForTests(200);
    useStore.setState({
      scrollbackPersistence: true,
      terminal: {
        tabs: [makeTab("tab_slow_history", { status: "pending", sessionId: "" })],
        activeTabId: "tab_slow_history",
      },
    });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-slow-history", truncated: false };
      }
      if (cmd === "create_shell_session") return { session_id: "sid_slow_history" };
      if (cmd === "read_scrollback_chunk") {
        const offset = (args as { args: { offset: number } }).args.offset;
        await new Promise((resolve) => setTimeout(resolve, 90));
        return offset < 3
          ? { data: `history-${offset}\n`, next_offset: offset + 1, done: false }
          : { data: "history-tail\n", next_offset: 4, done: true };
      }
      return undefined;
    });
    render(<Harness />);
    await expect.poll(() => findPaneById(
      useStore.getState().terminal.tabs, "tab_slow_history",
    )?.pane.status).toBe("alive");
    await expect.poll(() => invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "read_scrollback_chunk",
    ).length).toBe(4);
    expect(invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "close_shell_session",
    )).toHaveLength(0);

    const overlay = document.querySelector(
      'textarea.terminal-overlay[data-pane-id="tab_slow_history"]',
    ) as HTMLTextAreaElement;
    const event = new Event("beforeinput", { bubbles: true, cancelable: true });
    Object.defineProperties(event, {
      data: { value: "a" }, inputType: { value: "insertText" },
    });
    overlay.dispatchEvent(event);
    await expect.poll(() => invokeMock.mock.calls.some(
      ([cmd, args]) => cmd === "write_to_shell" &&
        (args as { args: { session_id: string; data: string } }).args.session_id === "sid_slow_history" &&
        (args as { args: { data: string } }).args.data === "a",
    )).toBe(true);
  });

  it(
    "D1 看门狗:落地后历史读取楔死也不关闭 PTY",
    { timeout: 3 * D1_POLL_TIMEOUT_MS }, // 全文件并发跑时 5s 默认上限不够(孤立单跑 ~0.8s)
    async () => {
    // setPaneSessionId 读回确认后 D1 已结束;历史拉块不再拥有关闭或
    // 标记已落地 PTY 的权力。
    __setD1AttemptTimeoutForTests(150);
    // 独立 pane id:terminalTabs 的 readyTabs 是模块级 Set、测试间不复位。
    const PANE = "tab_replay_stale";
    let releaseChunk: (() => void) | null = null;
    let createCount = 0;
    const chunkCalls = () =>
      invokeMock.mock.calls.filter((c) => c[0] === "read_scrollback_chunk")
        .length;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-stale", truncated: false };
      }
      if (cmd === "create_shell_session") {
        createCount += 1;
        return { session_id: `sid_replay_${createCount}` };
      }
      if (cmd === "read_scrollback_chunk") {
        if (chunkCalls() === 1) {
          // 首次拉块楔死:挂住直到测试显式放行(此时看门狗已超时)。
          await new Promise<void>((r) => {
            releaseChunk = r;
          });
        }
        return { data: "", next_offset: 0, done: true };
      }
      return undefined;
    });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      terminal: {
        tabs: [
          makeTab(PANE, {
            sessionId: "",
            title: "shell",
            cwd: "/",
            status: "pending",
            createdAt: 0,
          }),
        ],
        activeTabId: PANE,
      },
    });
    render(<Harness />);
    const stalePaneStatus = () =>
      useStore.getState().terminal.tabs[0]?.panes[PANE]?.status;
    const stalePaneSessionId = () =>
      useStore.getState().terminal.tabs[0]?.panes[PANE]?.sessionId;

    // 等到首次拉块在飞并确认 pane 已落地,再越过旧看门狗窗口。
    await expect.poll(() => chunkCalls(), { timeout: D1_POLL_TIMEOUT_MS }).toBe(1);
    await expect
      .poll(() => stalePaneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe("alive");
    await act(async () => {
      await new Promise((r) => setTimeout(r, 400));
    });
    await act(async () => {
      releaseChunk!();
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(stalePaneStatus()).toBe("alive");
    expect(stalePaneSessionId()).toBe("sid_replay_1");
    expect(createCount).toBe(1);
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "close_shell_session"),
    ).toHaveLength(0);
  });

  it(
    "看门狗超时复位重试预算:重连新一轮拿满额退避(v2.3.3 review R1)",
    { timeout: 3 * D1_POLL_TIMEOUT_MS },
    async () => {
      // 场景:烧掉部分预算后某次尝试楔死在 createShellSession 之前
      // (RAF 不回调)→ 看门狗连续 3 次超时翻 dead(2026-10-02 起可见
      // pane 不再一击翻 dead,每次超时 released-visible + 自动补踢,
      // 预算在首次 released-visible 即复位)→ 用户立即重连。修复前
      // 看门狗路径不复位预算,新一轮只剩残余次数:本例残余 3 次 <
      // 新一轮需要的 5 次 → 永远建不出 PTY;修复后新一轮拿满额 5 次
      // → 第 6 次成功。
      // 确定性:RafStepper 接管 requestAnimationFrame,按帧泵入回调
      // (fit mock 同时被 mount-fit effect 与 D1 消费,计数式控制不可靠;
      // 泵入式 RAF + 恒抛 fit 让预算消耗次数完全由 d1-retry 日志决定)。
      __setD1RetryDelaysForTests([20, 20, 20, 20, 20]);
      // 看门狗放宽到 600ms:每次 poll 回调内串行泵多帧,但 D1 每轮尝试
      // 自身要走 fonts fallback 80ms + 退避 20ms,150ms 看门狗会赢掉
      // 与泵的赛跑(测试要观察的正是「尝试楔死 → 看门狗翻 dead」,不是
      // 与真实时序竞速)。
      __setD1AttemptTimeoutForTests(600);
      const rafQueue: FrameRequestCallback[] = [];
      const origRaf = window.requestAnimationFrame;
      window.requestAnimationFrame = ((cb: FrameRequestCallback) => {
        rafQueue.push(cb);
        return rafQueue.length;
      }) as typeof window.requestAnimationFrame;
      const pumpOnce = () => {
        const cbs = rafQueue.splice(0);
        cbs.forEach((cb) => {
          // 单个回调抛错(fit 恒抛的 mount-fit 路径)不得阻断其余
          // 回调 —— 与真实浏览器每帧独立调度 RAF 回调一致。
          try {
            cb(0);
          } catch {
            /* 预期路径:fit-threw 由 D1 的 bail 机制消费 */
          }
        });
      };
      try {
        fitThrowControl.throwRemaining = Infinity; // fit 恒抛 = 每次 D1 尝试必 bail
        // create_shell_session 成功路径(阶段2 第 6 次尝试到达)。
        let createCount = 0;
        invokeMock.mockImplementation(async (cmd) => {
          if (cmd === "create_shell_session") {
            createCount += 1;
            return { session_id: `sid_wd_${createCount}` };
          }
          return undefined;
        });
        seedSinglePendingTab();
        render(<Harness />);

        // 阶段1:泵 RAF + 等退避定时器,直到烧掉 2 次预算(d1-retry ×2)。
        // 泵入以日志计数 < 2 为闸 —— 达到 2 后停止泵入,第 3 次尝试的
        // RAF 回调留在队列里无人执行 —— 楔死在 createShellSession 之前。
        // 单个回调内串行泵多帧(D1 的两个 RAF 是顺序 await,一帧只放行
        // 一级;每级间还要等退避 / fonts 定时器)。
        await expect
          .poll(
            async () => {
              const count = () =>
                appLogArgs().filter((a) => a?.tag === "d1-retry").length;
              for (let i = 0; i < 40 && count() < 2; i++) {
                pumpOnce();
                await new Promise((r) => setTimeout(r, 15));
              }
              return count();
            },
            { timeout: D1_POLL_TIMEOUT_MS },
          )
          .toBe(2);
        // 2026-10-02 起:可见 pane 的看门狗超时不再一击翻 dead —— 每次
        // 超时 released-visible + 自动补踢(补踢的新一轮同样楔死在 RAF
        // 上,我们不泵),连续 3 次才翻 dead;give-up 日志带
        // timeoutStreak(预算已在每次 released-visible 复位,attempts
        // 不再记录阶段1 烧掉的 2 次)。
        await expect
          .poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
          .toBe("dead");
        expect(
          appLogArgs().some(
            (a) =>
              a?.tag === "d1-give-up" &&
              a?.payload?.reason === "d1-timeout" &&
              a?.payload?.timeoutStreak === 3,
          ),
        ).toBe(true);

        // 阶段2:重连;fit 恰抛 5 次(本阶段 fit 调用全部来自 D1 尝试 —
        // mount-fit 的 RAF 已在阶段1泵过,无 RO/resize 不会重排)。
        // 满额预算 = 5 次退避 + 第 6 次成功;残余预算(3)会在第 5 次
        // 尝试耗尽翻 dead —— 修复前后的判别点。
        fitThrowControl.throwRemaining = 5;
        act(() => {
          const st = useStore.getState();
          st.setTerminalTabs(
            st.terminal.tabs.map((t) => ({
              ...t,
              panes: {
                ...t.panes,
                tab_1: { ...t.panes["tab_1"]!, status: "pending" as const },
              },
            })),
          );
        });
        // 条件驱动的泵循环:每轮泵净尽 RAF 并等定时器,直到状态落定。
        await expect
          .poll(
            async () => {
              for (let i = 0; i < 80; i++) {
                if (paneStatus() !== "pending") break;
                pumpOnce();
                await new Promise((r) => setTimeout(r, 15));
              }
              return paneStatus();
            },
            { timeout: 15_000 },
          )
          .toBe("alive");
        // 总退避 = 阶段1 的 2 + 阶段2 的 5 = 7:新一轮确实拿满了 5 次。
        expect(
          appLogArgs().filter((a) => a?.tag === "d1-retry").length,
        ).toBe(7);
      } finally {
        window.requestAnimationFrame = origRaf;
        rafQueue.length = 0;
        fitThrowControl.throwRemaining = 0;
      }
    },
  );

  it("createShellSession 因 gateway_not_ready 瞬态拒绝 → 有界退避重试自愈为 alive（零 d1-give-up）", async () => {
    __setD1RetryDelaysForTests([10, 20, 40]);
    let attempt = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        attempt += 1;
        if (attempt <= 2) {
          throw new Error("sandbox_unavailable: gateway_not_ready");
        }
        return { session_id: `sid_gw_ok_${attempt}` };
      }
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    await expect
      .poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe("alive");
    expect(paneSessionId()).toBe("sid_gw_ok_3");
    expect(createCalls()).toHaveLength(3);
    expect(
      appLogArgs().filter(
        (a) => a?.tag === "d1-retry" && a?.payload?.reason === "gateway-not-ready",
      ),
    ).toHaveLength(2);
    expect(appLogTags()).not.toContain("d1-give-up");
  });

  it("createShellSession 持续返回 gateway_not_ready 耗尽重试预算 → 翻 dead 并记录 d1-give-up", async () => {
    __setD1RetryDelaysForTests([10, 20]);
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        throw new Error("sandbox_unavailable: gateway_not_ready");
      }
      return undefined;
    });
    seedSinglePendingTab();
    render(<Harness />);

    await expect
      .poll(() => paneStatus(), { timeout: D1_POLL_TIMEOUT_MS })
      .toBe("dead");
    expect(createCalls()).toHaveLength(3); // 1 初始 + 2 次重试
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-give-up" &&
          a?.payload?.reason === "create-failed" &&
          String((a?.payload as Record<string, unknown> | undefined)?.err || "").includes("gateway_not_ready"),
      ),
    ).toBe(true);
  });
});
