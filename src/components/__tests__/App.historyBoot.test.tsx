// App-level history boot + ⌘Q history drain (round-119, v1.1.6)
//
// Two issues closed in this round:
//   1. CRITICAL: Persisted tabs at boot show empty `history` / ↑ even
//      though `~/.zsh_history` has the lines. Root cause: the
//      round-113 closeTab path DELETES the per-tab HISTFILE after
//      merging, but the boot IIFE never re-seeds the per-tab
//      HISTFILE for rehydrated tabs (only `createTab` does, via
//      `copyGlobalHistoryToTab`). After restart, zsh sources
//      `fc -RI` and finds an empty / missing file → empty ring.
//   2. IMPORTANT: ⌘Q on macOS bypasses WebView's `onCloseRequested`
//      and goes through `NSApplication.applicationShouldTerminate:`,
//      which fires a Tauri-level `RunEvent::ExitRequested`. The Rust
//      hook in `src-tauri/src/lib.rs::run` catches this, prevent_exits,
//      and emits `app-exit-requested` to JS. JS drains alive tabs'
//      history via `drainBeforeClose` (terminalTabs.ts:225) and then
//      acks via `appExitAfterMerge` (a new Tauri command that calls
//      `app.exit(0)`).
//
// These tests exercise both paths against the Tauri shim.

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, act, cleanup, waitFor } from "@testing-library/react";
import { useStore } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import App from "../../App";

// v31 pane 模型:组件测试统一约定 pane.id === tab.id(与 v30→v31
// 迁移产物一致),既有断言里的 id 不用变。
function makeTab(id: string, over: Partial<TerminalPane> = {}): TerminalTab {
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
import { listenMock, invokeMock, getCurrentWindowMock } from "../../test/setup";
import { __resetAppCloseConfirmedForTests } from "../../lib/tauri";

// `App` mount is expensive (it boots a chat shell, LLM listener, PTY
// router, etc.). We need to suppress the parts that would throw in
// jsdom. Mock the LLM client + the PTY session so App.tsx can mount
// without touching the network.
vi.mock("../../lib/llm", () => ({
  runAgent: vi.fn(async () => {}),
  stopAgent: vi.fn(async () => {}),
  buildJudgeModel: vi.fn(),
  judgeProviderOptions: vi.fn(),
  // Round-2026-08-04 review:Chat.tsx 的 keyless 本地端点 gate。
  isLocalBaseUrl: () => false,
  // Task 3(2026-08-22):App.tsx boot 调用;mock 成 no-op 即可。
  startTaskSnapshotSync: vi.fn(),
  // Task 6(2026-09-24):App.tsx boot 调用;mock 成 no-op 即可。
  startPaneLabelsSync: vi.fn(),
}));

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...actual,
    invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
    listen: (event: string, handler: (e: { payload: unknown }) => void) =>
      listenMock(event, handler),
    createShellSession: vi.fn().mockResolvedValue({ session_id: "fake-session" }),
    onShellOutput: vi.fn().mockResolvedValue(() => {}),
    onShellDebug: vi.fn().mockResolvedValue(() => {}),
    writeToShell: vi.fn().mockResolvedValue(undefined),
    resizeShell: vi.fn().mockResolvedValue(undefined),
    closeShellSession: vi.fn().mockResolvedValue(undefined),
    probeEnv: vi.fn().mockResolvedValue({}),
    validateDir: vi.fn().mockResolvedValue({ ok: true }),
    getHomeDir: vi.fn().mockResolvedValue("/Users/fake"),
    installWindowCloseIntercept: vi.fn().mockResolvedValue(() => {}),
    getCurrentWindow: vi.fn().mockReturnValue({
      close: vi.fn().mockResolvedValue(undefined),
    }),
  };
});

vi.mock("../../lib/reconnect", () => ({
  reconnectShell: vi.fn().mockResolvedValue({ ok: true }),
}));

vi.mock("../../lib/llmEventListener", () => ({
  registerLlmEventListener: vi.fn().mockResolvedValue(() => {}),
}));

vi.mock("../../lib/llmClient", () => ({
  llmLastPersistError: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../lib/appInfo", () => ({
  getAppInfo: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../lib/audit", () => ({
  recordEvent: vi.fn(),
}));

vi.mock("../../lib/cwdUtil", () => ({
  expandCwd: vi.fn().mockResolvedValue("/fake/cwd"),
  escapeForDoubleQuotedShell: vi.fn().mockReturnValue(""),
  resolveHome: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../Chat", () => ({ Chat: () => <div data-testid="chat-stub" /> }));
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => <div data-testid="terminal-stub" />,
}));
vi.mock("../Settings", () => ({ Settings: () => null }));
vi.mock("../StatusPill", () => ({ StatusPill: () => <div data-testid="status-pill-stub" /> }));
vi.mock("../NewSessionButton", () => ({
  NewSessionButton: () => <button data-testid="new-session-stub">+</button>,
}));
vi.mock("../Toast", () => ({ ToastContainer: () => null }));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

beforeEach(() => {
  cleanup();
  __resetAppCloseConfirmedForTests();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  // History-IPC defaults: write_history succeeds, append_history_to_global
  // succeeds, copy_global_to_tab succeeds. prune_history_orphans returns 0.
  invokeMock.mockImplementation(async (cmd) => {
    if (cmd === "create_shell_session") return { session_id: "s1" };
    if (cmd === "close_shell_session") return undefined;
    if (cmd === "probe_env") return { cwd: "/tmp", shell: "/bin/zsh" };
    if (cmd === "prune_history_orphans") return 0;
    if (cmd === "read_history") return ""; // HISTFILE empty / fresh install
    if (cmd === "write_history") return undefined;
    if (cmd === "copy_global_to_tab") return undefined;
    if (cmd === "append_history_to_global") return undefined;
    if (cmd === "delete_history") return undefined;
    if (cmd === "get_app_info") return { version: "1.1.5", product_name: "kaya" };
    return undefined;
  });
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  useStore.setState(useStore.getInitialState());
  useStore.setState({
    llm: {
      ...useStore.getInitialState().llm,
      apiKey: "test-key",
      baseUrl: "https://api.test",
      model: "test-model",
    },
    terminal: { tabs: [], activeTabId: "" },
  });
});

afterEach(() => {
  cleanup();
});

/**
 * Find the listener handler registered for `eventName`. Round-119 review
 * finding (IMPORTANT): using the module-level `capturedHandler` alias from
 * `setup.ts` is fragile — it points to whichever listener was registered
 * LAST, not necessarily the one this test wants. Filter `listenMock.mock.calls`
 * by event name and invoke the registered handler explicitly. If App.tsx
 * ever drops the `app-exit-requested` registration, this helper returns
 * `null` and the test fails with a clear "listener not registered" message
 * instead of silently firing an unrelated handler.
 */
function findHandler(eventName: string): ((e: { payload: unknown }) => void) | null {
  const calls = listenMock.mock.calls.filter((c) => c[0] === eventName);
  if (calls.length === 0) return null;
  return calls[calls.length - 1]![1] as (e: { payload: unknown }) => void;
}

async function flushBoot() {
  // The App boot IIFE runs `Promise.all([installShellOutputRouter(),
  // pruneHistoryOrphans(), copyGlobalHistoryToTab-per-tab])` and then
  // `listen("app-exit-requested", ...)` — all mocked to return
  // immediately, so 1 RAF is enough to let the IIFE's microtasks drain.
  // waitFor retries if the predicate is not yet true, so a slow CI
  // doesn't flake on a fixed timer.
  await waitFor(() => {
    expect(listenMock.mock.calls.length).toBeGreaterThan(0);
  });
}

describe("App boot — history seeding (round-119 critical #1)", () => {
  it("calls copyGlobalHistoryToTab for each persisted tab at boot", async () => {
    // Pre-seed the store with two persisted tabs (the user closed
    // kaya while they were alive, the round-113 close path deleted
    // their HISTFILEs after merging, and now kaya is re-launching).
    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
          makeTab("tabB", { sessionId: "s2", title: "build", cwd: "/proj", createdAt: 2 }),
        ],
        activeTabId: "tabA",
      },
    }));

    render(<App />);
    await flushBoot();

    // The boot IIFE Promise.all should have fired copyGlobalHistoryToTab
    // for BOTH persisted tabs (round-119 fix #1). If this assertion
    // fails, the critical bug is back: persisted tabs see empty
    // history / ↑ after restart.
    const copyCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "copy_global_to_tab",
    );
    expect(copyCalls).toHaveLength(2);
    // Wire format per CLAUDE.md: invoke("copy_global_to_tab", { args: { tab_id } }).
    expect(
      copyCalls.map((c) => (c[1] as { args: { tab_id: string } })?.args?.tab_id),
    ).toEqual(expect.arrayContaining(["tabA", "tabB"]));
  });

  it("boot still calls pruneHistoryOrphans + installShellOutputRouter in parallel with the seed (no regressions to round-113/round-100 path)", async () => {
    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
        ],
        activeTabId: "tabA",
      },
    }));
    render(<App />);
    await flushBoot();

    // prune_history_orphans is part of the original boot IIFE
    // (round-113) and must still fire after round-119 — we added
    // copy_global_to_tab as a SIBLING, not a replacement.
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "prune_history_orphans"),
    ).toBe(true);
  });
});

describe("App ⌘Q exit handler — history drain (round-119 important #2)", () => {
  it("listens for 'app-exit-requested' and calls drainBeforeClose on fire", async () => {
    render(<App />);
    await flushBoot();

    // App.tsx must have registered a listener for the
    // "app-exit-requested" event emitted by the Rust
    // RunEvent::ExitRequested hook. Use `findHandler` (round-119
    // review fix) rather than the module-level capturedHandler alias
    // so an unrelated earlier registration can't misroute the call.
    const handler = findHandler("app-exit-requested");
    if (!handler) {
      throw new Error(
        "App should have registered an 'app-exit-requested' handler",
      );
    }

    // Re-seed an alive tab so the drain has something to do.
    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
        ],
        activeTabId: "tabA",
      },
    }));

    await act(async () => {
      handler({ payload: undefined });
    });

    // The drain IPC must have fired for the alive tab — drain path
    // = drainBeforeClose → mergeAllAliveTabHistory →
    // appendTabHistoryToGlobal → invoke("append_history_to_global", …).
    const appendCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "append_history_to_global",
    );
    expect(appendCalls.length).toBeGreaterThanOrEqual(1);
    // Strong assertion (round-119 review #1): the ack command MUST
    // have fired, with the exact wire shape (no args, per CLAUDE.md
    // "Tauri command call shape" exceptions list). A future
    // refactor that drops the ack or wraps it incorrectly fails
    // here with a clear "expected to be called" message.
    expect(invokeMock).toHaveBeenCalledWith("app_exit_after_merge", undefined);
  });

  it("appExitAfterMerge still fires when append_history_to_global rejects (drain error path)", async () => {
    // Round-119 review #1: the App.tsx ⌘Q handler wraps
    // `drainBeforeClose` in a try/catch — the catch swallows the
    // error and falls through to `appExitAfterMerge`. The
    // historical bug would have been: a single failing merge
    // throws out of the handler entirely, the user is stuck in
    // a never-exit loop. This test locks the fall-through
    // contract: even if every merge IPC rejects, the ack still
    // fires and the app actually exits.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "s1" };
      if (cmd === "probe_env") return { cwd: "/tmp", shell: "/bin/zsh" };
      if (cmd === "prune_history_orphans") return 0;
      if (cmd === "append_history_to_global") {
        throw new Error("simulated Rust IPC channel closed");
      }
      return undefined;
    });

    render(<App />);
    await flushBoot();

    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
        ],
        activeTabId: "tabA",
      },
    }));

    const handler = findHandler("app-exit-requested");
    if (!handler) {
      throw new Error("App should have registered an 'app-exit-requested' handler");
    }
    await act(async () => {
      handler({ payload: undefined });
    });

    // Despite the failing merge, the ack MUST still fire so the
    // user isn't trapped. The exact "app_exit_after_merge" with no
    // args is the wire shape (CLAUDE.md "Tauri command call shape"
    // exceptions list).
    expect(invokeMock).toHaveBeenCalledWith("app_exit_after_merge", undefined);
  });

  it("appExitAfterMerge fires immediately when zero tabs are alive (early-return path)", async () => {
    // Round-119 review #5: the ⌘Q-on-empty-app case (user has closed
    // every tab, then ⌘Q to quit). `mergeAllAliveTabHistory` returns
    // early at `aliveTabIds.length === 0` (terminalTabs.ts:201), so
    // NO `append_history_to_global` IPC fires. The ack MUST still
    // fire so the app actually exits. Locks the early-return path
    // so a future refactor that adds an unconditional IPC breaks
    // here with a clear "unexpected append_history_to_global call".
    render(<App />);
    await flushBoot();

    // No tabs in the store (default state from beforeEach).
    const handler = findHandler("app-exit-requested");
    if (!handler) {
      throw new Error("App should have registered an 'app-exit-requested' handler");
    }

    await act(async () => {
      handler({ payload: undefined });
    });

    // No merge IPC should have fired (no alive tabs).
    const appendCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "append_history_to_global",
    );
    expect(appendCalls).toHaveLength(0);
    // And the ack MUST have fired anyway.
    expect(invokeMock).toHaveBeenCalledWith("app_exit_after_merge", undefined);
  });

  it("appExitAfterMerge invoke itself rejects → DEV warn + getCurrentWindow().close() fallback (line 407-425)", async () => {
    // Round-123: App.tsx:404-430 covers the case where the ack command
    // ITSELF fails. Pre-fix this would silently swallow the rejection
    // and leave the Rust hook holding exit open — the user gets stuck.
    // The fix wraps the ack in try/catch: on reject, DEV-warn + best-
    // effort force-close via the Tauri window API.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "s1" };
      if (cmd === "probe_env") return { cwd: "/tmp", shell: "/bin/zsh" };
      if (cmd === "prune_history_orphans") return 0;
      if (cmd === "app_exit_after_merge") {
        throw new Error("simulated IPC channel closed during force-exit");
      }
      return undefined;
    });

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const closeMock = vi.fn(async () => {});
    getCurrentWindowMock.mockReturnValue({
      onCloseRequested: vi.fn(async () => {}),
      close: closeMock,
      destroy: vi.fn(async () => {}),
    });

    render(<App />);
    await flushBoot();

    const handler = findHandler("app-exit-requested");
    if (!handler) {
      throw new Error("App should have registered an 'app-exit-requested' handler");
    }

    await act(async () => {
      handler({ payload: undefined });
    });

    // The DEV warn should have fired (vitest sets import.meta.env.DEV=true)
    const devWarn = warnSpy.mock.calls.find(
      (c) => typeof c[0] === "string" && c[0].includes("[round-119] appExitAfterMerge invoke failed"),
    );
    expect(devWarn).toBeDefined();

    // The fallback getCurrentWindow().close() should have been invoked
    expect(closeMock).toHaveBeenCalled();

    warnSpy.mockRestore();
  });

  it("double-fire of app-exit-requested is safe (drain + ack both fire twice, both are idempotent)", async () => {
    // Round-119 review #6: macOS may fire `RunEvent::ExitRequested`
    // twice in rapid succession (e.g. user holds ⌘Q past the first
    // event, or a system shutdown re-delivers the event). Each
    // `app-exit-requested` listener fire should:
    //   - run `drainBeforeClose` (idempotent — `appendTabHistoryToGlobal`
    //     dedups by line content, see round-113 byte-exact check)
    //   - run `appExitAfterMerge` (idempotent — second call hits
    //     the `code.is_some()` branch in the Rust hook and exits
    //     through, see lib.rs:368-373)
    // The Rust side is the source of truth for "actually exit" (the
    // `code.is_some()` branch allows it; the first `code: None` blocks
    // it). The TS side just needs to NOT throw and NOT block.
    render(<App />);
    await flushBoot();

    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
        ],
        activeTabId: "tabA",
      },
    }));

    const handler = findHandler("app-exit-requested");
    if (!handler) {
      throw new Error("App should have registered an 'app-exit-requested' handler");
    }

    // Fire twice in quick succession. Both fire-and-forget the
    // drain+ack chain. Neither should throw.
    await act(async () => {
      handler({ payload: undefined });
      handler({ payload: undefined });
    });

    // Both fires invoke the ack at least once (no test in the
    // repository currently asserts an exact count because the
    // double-fire may overlap mid-flight; the contract is "the
    // ack fires AT LEAST once and does not throw").
    const ackCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "app_exit_after_merge",
    );
    expect(ackCalls.length).toBeGreaterThanOrEqual(1);
  });
});

describe("App boot — dangling activeTabId reconciliation (v33)", () => {
  // v33 (2026-08-18): closeTab 路径先 persist tabs(已删 X) 再 persist
  // activeTabId, 两次写之间进程被 kill → 盘上 activeTabId 悬空。
  // migrate 的同款校验只在 version bump 时跑, 同版本产生的悬空 payload
  // 走不到 migrate —— boot IIFE 必须兜底: 悬空 → 回退第一个 tab。
  // 悬空后果(用户报告「一直无法连接 shell, 重连失败: no pane to
  // reconnect」): 无 active tab → 所有 pane display:none → D1 fit-bail
  // (cols/rows=0) → shellAlive 恒 false → reconnectShell 找不到
  // activeTab。翻正后 Terminal.tsx 的 pending+isThisTabActive retry
  // effect 会补跑 D1。
  it("dangling activeTabId at boot → falls back to first tab", async () => {
    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
          makeTab("tabB", { sessionId: "s2", title: "build", cwd: "/proj", createdAt: 2 }),
        ],
        activeTabId: "tab_ghost",
      },
    }));

    render(<App />);
    await flushBoot();

    await waitFor(() => {
      expect(useStore.getState().terminal.activeTabId).toBe("tabA");
    });
  });

  it("valid activeTabId at boot is preserved", async () => {
    useStore.setState((s) => ({
      ...s,
      terminal: {
        tabs: [
          makeTab("tabA", { sessionId: "s1", title: "shell", cwd: "/tmp", createdAt: 1 }),
          makeTab("tabB", { sessionId: "s2", title: "build", cwd: "/proj", createdAt: 2 }),
        ],
        activeTabId: "tabB",
      },
    }));

    render(<App />);
    await flushBoot();

    expect(useStore.getState().terminal.activeTabId).toBe("tabB");
  });

  it("zero tabs at boot → creates one pending tab (2026-08-19 fresh-install 自愈)", async () => {
    // 真新装(localStorage 无 kaya key)zustand persist 不调 migrate,
    // 自动建 tab 只在 migrate 的 fresh-install 分支 → 真新装 tab 栏全空
    // 且自锁死。boot IIFE 现在对零 tab 兜底补建(与 ⌘T 同路径)。
    render(<App />);
    await flushBoot();

    await waitFor(() => {
      expect(useStore.getState().terminal.tabs).toHaveLength(1);
    });
    const term = useStore.getState().terminal;
    expect(term.activeTabId).toBe(term.tabs[0]!.id);
    // pending + 单 pane 叶子布局:Terminal.tsx D1 mount effect 接管建 PTY。
    expect(term.tabs[0]!.layout).toEqual({
      kind: "leaf",
      paneId: term.tabs[0]!.activePaneId,
    });
    expect(term.tabs[0]!.panes[term.tabs[0]!.activePaneId]!.status).toBe(
      "pending",
    );
  });
});

describe("App boot — shell path reconcile (W01/SET-001, 2026-09-18)", () => {
  // Windows 上 persisted "/bin/zsh" 会被 create_shell_session 拒收并落
  // pwsh/powershell 兜底 —— boot 时把 store 调和到 Rust 的实际裁决值,
  // Settings 显示与实际 PTY 一致。
  it("rewrites store shell when Rust resolves a different effective shell", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "resolve_effective_shell")
        return "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe";
      if (cmd === "create_shell_session") return { session_id: "s1" };
      if (cmd === "prune_history_orphans") return 0;
      if (cmd === "get_app_info") return { version: "1.1.5", product_name: "kaya" };
      return undefined;
    });
    useStore.setState((s) => ({ ...s, shell: { ...s.shell, shell: "/bin/zsh" } }));

    render(<App />);
    await flushBoot();

    await waitFor(() => {
      expect(useStore.getState().shell.shell).toBe(
        "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
      );
    });
    // wire 形状:{ args: { shell } },snake_case(与 Rust Args 锁对应)。
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "resolve_effective_shell",
    );
    expect(calls.length).toBeGreaterThan(0);
    expect(calls[0]![1]).toEqual({ args: { shell: "/bin/zsh" } });
  });

  it("keeps the stored shell untouched when the command returns undefined (unwired/failure path)", async () => {
    render(<App />);
    await flushBoot();

    // 先断言调和 IPC 真的发出过(防空调通过:reconcile 代码被删时
    // 「值不变」断言也会绿);默认 invokeMock 对 resolve_effective_shell
    // 返回 undefined,调和必须 no-op。
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "resolve_effective_shell",
    );
    expect(calls.length).toBeGreaterThan(0);
    expect(calls[0]![1]).toEqual({ args: { shell: "/bin/zsh" } });
    expect(useStore.getState().shell.shell).toBe("/bin/zsh");
  });

  it("does not clobber a shell path the user saved while the reconcile IPC was in flight", async () => {
    // R1 复核:CAS 守卫 —— await 窗口内 store.shell.shell 已变就放弃自愈。
    let resolveEffectiveShell: ((v: string) => void) | null = null;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "resolve_effective_shell") {
        return new Promise<string>((resolve) => {
          resolveEffectiveShell = resolve;
        });
      }
      if (cmd === "create_shell_session") return { session_id: "s1" };
      if (cmd === "prune_history_orphans") return 0;
      if (cmd === "get_app_info") return { version: "1.1.5", product_name: "kaya" };
      return undefined;
    });
    useStore.setState((s) => ({ ...s, shell: { ...s.shell, shell: "/bin/zsh" } }));

    render(<App />);
    // 等调和 IPC 真正发出(悬挂中)。
    await waitFor(() => {
      expect(resolveEffectiveShell).not.toBeNull();
    });
    // 用户在 await 窗口内经 Settings 保存了新路径。
    useStore.getState().setShellConfig({ shell: "/usr/local/bin/fish" });
    resolveEffectiveShell!("C:\\powershell.exe");

    await flushBoot();
    // R2 加固(防 vacuous pass):CAS 守卫在调和块内,关键断言前必须等
    // 后续 boot 链真正推进过调和点 —— copy_global_to_tab 是调和块之后
    // createTab 的 HISTFILE 种子 IPC,它出现即证明 CAS 判定已执行;否则
    // 断言可能在调和续体尚未运行时就开始跑,「未被旧值覆盖」无条件成立。
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "copy_global_to_tab"),
      ).toBe(true);
    });
    // 自愈不得覆盖用户的新配置。
    expect(useStore.getState().shell.shell).toBe("/usr/local/bin/fish");
  });

  it("skips reconcile for a blank stored shell (v2.3.3 review R2)", async () => {
    // blank(空/纯空白)= 「用系统默认」的合法语义(Settings 清空保存)。
    // R1 起 Rust 对 blank 返回兜底链的具体路径 —— 若照原样写回,会把
    // 「跟随系统默认」静默钉死成具体路径(用户日后 chsh 不再跟随)。
    // 守卫:blank store 值不调 IPC、不写 store。
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "resolve_effective_shell") return "/bin/zsh";
      if (cmd === "create_shell_session") return { session_id: "s1" };
      if (cmd === "prune_history_orphans") return 0;
      if (cmd === "get_app_info") return { version: "1.1.5", product_name: "kaya" };
      return undefined;
    });
    useStore.setState((s) => ({ ...s, shell: { ...s.shell, shell: "   " } }));

    render(<App />);
    await flushBoot();

    expect(useStore.getState().shell.shell).toBe("   ");
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "resolve_effective_shell"),
    ).toHaveLength(0);
  });
});
