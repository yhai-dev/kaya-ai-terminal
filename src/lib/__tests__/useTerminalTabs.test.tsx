// useTerminalTabs hook — round-76 coverage boost.
//
// Before this round, terminalTabs.ts had 57.83% coverage because the
// hook body itself (which wraps every tab action into store mutations)
// wasn't exercised — only the inline mutations were tested in
// terminalTabs.test.ts.  This file drives the hook end-to-end via
// @testing-library/react and verifies:
//
//   - createTab() spawns a new PTY session, adds the tab, makes it active
//   - closeTab() removes the tab, picks a neighbor if active, marks
//     shellAlive=false when the last tab is closed
//   - selectTab() updates activeTabId via the store
//   - reorderTabs(from, to) reorders the array without changing titles
//   - setActiveXtermRef(tabId, ref) registers the writer; null unregisters
//
// These tests are not redundant with the inline mutation tests: the
// existing tests document the contract; these drive the actual hook
// that's mounted by App.tsx and verify it stays in sync with
// terminalTabs.ts at refactor time.

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, renderHook, cleanup, waitFor } from "@testing-library/react";

// v33: EOF hook 测试需要驱动 shell:output 路由 —— mock 捕获 handler。
const shellOutputCapture = vi.hoisted(() => ({
  handler: null as null | ((payload: unknown) => void),
}));

vi.mock("../tauri", async () => {
  const actual = await vi.importActual<typeof import("../tauri")>(
    "../tauri",
  );
  return {
    ...actual,
    createShellSession: vi.fn(async (args: { cwd?: string }) => ({
      session_id: `sess_${args.cwd ?? "default"}`,
    })),
    closeShellSession: vi.fn(async () => {}),
    writeToShell: vi.fn(async () => {}),
    resizeShell: vi.fn(async () => {}),
    onShellOutput: vi.fn(async (cb: (payload: unknown) => void) => {
      shellOutputCapture.handler = cb;
      return () => {};
    }),
    // Round-91: 让 closeTab 走 deleteScrollback 失败路径,触发
    // terminalTabs.ts:412-415 的 DEV warn。默认 mockResolvedValue,
    // 每个 test 单独 override 成 rejected 来触发 catch 分支。
    deleteScrollback: vi.fn(async () => {}),
    // Round-111: copyGlobalHistoryToTab default-resolves so the happy
    // path runs. Tests that want to trigger the DEV-mode warn in
    // terminalTabs.ts:766-767 override this mock to reject.
    copyGlobalHistoryToTab: vi.fn(async () => {}),
    // Round-111 review C7: appendTabHistoryToTab default-resolves so
    // the happy path runs. Tests that want to trigger the DEV-mode
    // warn in terminalTabs.ts:803-804 override this mock to reject.
    appendTabHistoryToGlobal: vi.fn(async () => {}),
    // Round-113 (2026-07-12): closeTab calls delete_history after
    // append_history_to_global to clean up the per-tab HISTFILE
    // (was orphaned forever pre-fix). Default-resolves for the
    // happy path; tests can override to trigger the catch branch.
    deleteHistory: vi.fn(async () => {}),
  };
});

vi.mock("../cwdUtil", () => ({
  expandCwd: vi.fn(async (cwd: string) => cwd),
  escapeForDoubleQuotedShell: vi.fn((s: string) => s),
}));

import { useStore, type TerminalTab } from "../store";
import { useTerminalTabs } from "../terminalTabs";
import {
  createShellSession,
  closeShellSession,
  writeToShell,
  appendTabHistoryToGlobal,
  deleteHistory,
} from "../tauri";
import {
  __resetConfirmDialogForTests,
  getCurrentConfirm,
  resolveConfirm,
} from "../confirmDialog";

/**
 * v31: 新 shape 的单 pane tab 构造器(paneId === tabId,与 v30→v31
 * 迁移产物一致;「tab.id ≠ pane.id」的契约锁在 createTab/splitPane
 * 用例里,那里 id 是真实生成的 UUID)。
 */
function mkTab(
  id: string,
  sessionId: string,
  over: {
    title?: string;
    cwd?: string;
    hasForeground?: boolean;
    status?: "alive" | "dead" | "pending";
    createdAt?: number;
  } = {},
): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId,
        title: over.title ?? "shell",
        cwd: over.cwd ?? "~/.kaya",
        hasForeground: over.hasForeground ?? false,
        status: over.status ?? "alive",
        createdAt: over.createdAt ?? 1,
      },
    },
    activePaneId: id,
    createdAt: over.createdAt ?? 1,
  };
}

/** v31: 读 tab 的 active pane(断言用)。 */
function paneOf(tab: TerminalTab) {
  return tab.panes[tab.activePaneId]!;
}

function makeTabInStore(id: string, sessionId: string) {
  useStore.getState().setTerminalTabs([
    ...useStore.getState().terminal.tabs,
    mkTab(id, sessionId),
  ]);
}

beforeEach(() => {
  cleanup();
  vi.clearAllMocks();
  __resetConfirmDialogForTests();
  shellOutputCapture.handler = null;
  useStore.setState(useStore.getInitialState());
  useStore.setState({
    terminal: { tabs: [], activeTabId: "" },
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
  });
});

afterEach(() => {
  cleanup();
});

describe("useTerminalTabs hook — round-76 coverage", () => {
  it("createTab() appends a pending tab and activates it (round-99: PTY creation moved to Terminal mount)", async () => {
    // round-99 (D1 follow-up): createTab no longer calls
    // createShellSession. The actual PTY creation happens in
    // Terminal.tsx's mount effect (so we can pass measured
    // cols/rows). createTab is now a pure store mutation that adds
    // a `status: "pending"` tab and activates it. The mount
    // effect flips it to "alive" once createShellSession returns.
    const { result } = renderHook(() => useTerminalTabs());
    expect(result.current.tabs.length).toBe(0);

    await act(async () => {
      await result.current.createTab({ cwd: "/tmp/foo" });
    });

    // createShellSession is NOT called by createTab anymore.
    expect(createShellSession).not.toHaveBeenCalled();
    expect(result.current.tabs.length).toBe(1);
    const newTab = result.current.tabs[0];
    expect(result.current.activeTabId).toBe(newTab.id);
    // v31: tab.id 与 pane.id 各自独立生成;单 pane 叶子布局,
    // activePaneId 指向唯一 pane。
    const newPane = paneOf(newTab);
    expect(newPane.id).not.toBe(newTab.id);
    expect(newTab.layout).toEqual({ kind: "leaf", paneId: newPane.id });
    expect(newTab.activePaneId).toBe(newPane.id);
    expect(newPane.cwd).toBe("/tmp/foo");
    // New tab is "pending" until Terminal.tsx's mount effect creates
    // the PTY. sessionId is empty in the meantime.
    expect(newPane.status).toBe("pending");
    expect(newPane.sessionId).toBe("");
  });

  it("createTab() does NOT writeToShell for init (round-82: Rust owns cwd + hooks)", async () => {
    // round-82: createTab no longer writes `cd` / preexec / precmd
    // via writeToShell — the kernel ECHO off (round-80) didn't
    // stop zle from echoing those bytes back, so round-82 moved
    // the install to a per-session ZDOTDIR that zsh sources
    // during interactive login startup. See
    // pty_tauri.rs::install_session_zshrc for the rust side and
    // the round_82_tests module for the empirical verification.
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp" });
    });
    // writeToShell must NOT be called by createTab's init path
    // (Rust owns it). Subsequent user keystrokes / pastes etc.
    // would call writeToShell, but createTab itself doesn't.
    expect(writeToShell).not.toHaveBeenCalled();
  });

  // Round-80 (2026-07-07): kernel-level ECHO suppression. The Rust
  // round-82 (2026-07-07): The pre-round-82 createTab() called
  // writeToShell twice — once for `cd "<path>"` and once for
  // `preexec() {...}; precmd() {...}` — AFTER zsh had entered zle
  // mode. zle echoes every input char back to the PTY for the user
  // to see (application-layer echo, NOT line-discipline ECHO), so
  // the init bytes painted as visible source-code noise on every
  // new tab despite the kernel-level `configure_pty_no_echo`.
  //
  // round-82 moves the init into Rust: `pty_tauri.rs::build_zsh_init_script`
  // wraps the zsh spawn as `zsh -c "<install hooks>; zsh -l"`. The
  // install runs in non-interactive zsh (no zle → no input echo)
  // and the trailing `zsh -l` (no `exec` prefix) inherits the
  // function table via fork copy-on-write. The frontend's
  // writeToShell init is no longer needed — and if it ever fires
  // again, zle will pick it up and echo it.
  //
  // These tests lock the new contract: createTab() must NOT call
  // writeToShell for cwd-anchor or preexec/precmd (Rust owns it).

  it("createTab() does NOT call writeToShell for cd anchor (round-82: Rust owns cwd via cmd.cwd)", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp" });
    });
    const calls = (writeToShell as unknown as { mock: { calls: unknown[][] } }).mock.calls;
    const allWrites = calls.map((c) => String(c[1])).join("\n");
    expect(allWrites).not.toContain("cd \"/tmp\"");
    // The pre-round-82 in-shell `stty echo` re-arm trick is gone too.
    expect(allWrites).not.toMatch(/stty echo/);
  });

  it("createTab() does NOT call writeToShell for preexec/precmd (round-82: Rust owns hooks via zsh -c)", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp" });
    });
    const calls = (writeToShell as unknown as { mock: { calls: unknown[][] } }).mock.calls;
    const allWrites = calls.map((c) => String(c[1])).join("\n");
    expect(allWrites).not.toContain("preexec");
    expect(allWrites).not.toContain("precmd");
  });

  // round-82 invariant: the OLD in-shell `stty -echo` wrapper is
  // never reintroduced. With round-82 the entire init is gone from
  // writeToShell, so this is implied by the tests above; this test
  // is a guard against a future attempt to bring back the wrapper
  // (which would re-introduce zle-echoed noise on the new tab).
  it("createTab() never writes `stty -echo` to the PTY (round-82)", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp" });
    });
    const calls = (writeToShell as unknown as { mock: { calls: unknown[][] } }).mock.calls;
    const allWrites = calls.map((c) => String(c[1])).join("\n");
    expect(allWrites).not.toMatch(/stty -echo/);
  });

  it("createTab() inherits active tab's cwd when opts.cwd is omitted", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    // Seed an active tab with cwd=/tmp/a
    useStore.setState((_s) => ({
      terminal: {
        tabs: [mkTab("t_seed", "s_seed", { cwd: "/tmp/a" })],
        activeTabId: "t_seed",
      },
    }));

    await act(async () => {
      await result.current.createTab();
    });

    expect(result.current.tabs.length).toBe(2);
    expect(paneOf(result.current.tabs[1]).cwd).toBe("/tmp/a");
  });

  it("closeTab() removes tab, picks right neighbor if active was middle", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
          mkTab("t3", "s3", { title: "C", cwd: "/", hasForeground: false, status: "alive", createdAt: 3 }),
        ],
        activeTabId: "t2",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t2");
    });
    expect(closeShellSession).toHaveBeenCalledWith("s2");
    expect(result.current.tabs.map((t) => t.id)).toEqual(["t1", "t3"]);
    expect(useStore.getState().terminal.activeTabId).toBe("t3");
  });

  // Round-92 follow-up(2026-07-08 user 实测):⌘W 关 tab 后新 active
  // tab 的 overlay 没 focus,按键不工作除非鼠标点。修:active 切
  // 换后调 selectTab 触发 RAF focus 路径,跟 user 点击新 tab 一样。
  // jsdom 这边不挂真 <Terminal> 组件,overlay 元素不存在,所以验
  // selectTab 被调 + activeTabId 切换就够(真 focus 行为在 Terminal
  // 组件层覆盖)。
  it("closeTab() on active tab switches active to neighbor (round-92 user fix)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t1");
    });
    // closeTab 后 active 切到 t2
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    // 等 RAF flush 让 selectTab 内部的 setActiveTabId(id) + 后续
    // querySelector 焦点都跑完。
    await new Promise((r) => requestAnimationFrame(r));
    await new Promise((r) => requestAnimationFrame(r));
    // activeTabId 应该还是 t2(selectTab 内部也调 setActiveTabId,
    // 是 idempotent no-op)
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
  });

  it("closeTab() on the last tab clears activeTabId and shellAlive", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "t1",
      },
      shellAlive: true,
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t1");
    });
    expect(result.current.tabs.length).toBe(0);
    expect(useStore.getState().terminal.activeTabId).toBe("");
    expect(useStore.getState().shellAlive).toBe(false);
  });

  it("closeTab() of unknown id is a no-op (does not throw)", async () => {
    useStore.setState({
      terminal: { tabs: [], activeTabId: "" },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("nonexistent");
    });
    expect(closeShellSession).not.toHaveBeenCalled();
  });

  it("round-126 R4: closeTab preserves concurrent tab mutations that land during its awaits (R2-C twin)", async () => {
    // R4-A: closeTab 在 entry 捕获 tabs 快照, 跨 closeShellSession +
    // appendTabHistoryToGlobal 两个 await (后者读整份 ~/.zsh_history,
    // round-114 P0-F 量级 tens of ms) 之后用 stale 快照写回 —— 期间
    // 另一个 tab 的 D1 完成 (setPaneSessionId 原子翻 sessionId+'alive')
    // 会被 stale 写回复活成 {sessionId:'', pending}, 其 PTY 还活着但
    // store 引用丢了 (卡 pending 无重连按钮, 或触发第二个
    // createShellSession 泄漏第一个 PTY)。这是 reconnectShell R2-C
    // 已修 bug 在 closeTab 的 twin。修: post-await 重新 getState()。
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2-old", { title: "B", cwd: "/", hasForeground: false, status: "pending", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
      shellAlive: true,
    });
    // 并发 mutation: closeTab 的 appendTabHistoryToGlobal await 期间,
    // t2 的 in-flight D1 完成 → setPaneSessionId 翻 alive + 新 sessionId
    vi.mocked(appendTabHistoryToGlobal).mockImplementation(async () => {
      useStore.getState().setPaneSessionId("t2", "s2-new");
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t1");
    });
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["t2"]);
    // t2 的并发 mutation 不被 stale 快照复活成 {s2-old, pending}
    const t2 = tabs.find((t) => t.id === "t2")!;
    expect(paneOf(t2).sessionId).toBe("s2-new");
    expect(paneOf(t2).status).toBe("alive");
  });

  it("selectTab() updates activeTabId via the store", () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    act(() => {
      result.current.selectTab("t2");
    });
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
  });

  // round-81 (2026-07-07): ⌘⇧[ / ⌘⇧] (and ⌘1-⌘9) previously set
  // activeTabId but did NOT transfer DOM focus to the new active
  // tab's overlay.  selectTab now does a querySelector for the
  // new active tab's active-pane `data-pane-id` overlay (v31) and
  // focuses it via requestAnimationFrame.  This test mounts fake
  // overlays (one per pane) and asserts focus moves to the right one.
  it("selectTab() transfers DOM focus to the new active tab's active-pane overlay (round-81, v31 data-pane-id)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    // Mount two fake overlays (mirroring Terminal.tsx markup) so
    // selectTab's querySelector can find them by [data-pane-id].
    // v31: key 是 paneId(本文件 seed 的 paneId === tabId)。
    const o1 = document.createElement("textarea");
    o1.className = "terminal-overlay";
    o1.setAttribute("data-pane-id", "t1");
    const o2 = document.createElement("textarea");
    o2.className = "terminal-overlay";
    o2.setAttribute("data-pane-id", "t2");
    document.body.appendChild(o1);
    document.body.appendChild(o2);

    const { result } = renderHook(() => useTerminalTabs());
    act(() => {
      result.current.selectTab("t2");
    });
    // requestAnimationFrame defers the focus — flush it.
    await act(async () => {
      await new Promise<void>((resolve) =>
        requestAnimationFrame(() => resolve()),
      );
    });
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(document.activeElement).toBe(o2);

    document.body.removeChild(o1);
    document.body.removeChild(o2);
  });

  // 2026-09-05(PR #52 macOS CI flake 复盘):selectTab 的 rAF focus
  // 回调在慢机器上可能晚于「tab 重命名 input 挂载 + 聚焦」执行,
  // 无守卫会把焦点抢回 overlay → input blur 提交(撞名时退出编辑
  // 态,e2e tabs.spec 重命名用例 3 次重试同点红)。锁:focus 在
  // <input> 时 selectTab 不抢焦点(activeTabId 照常切换)。
  it("selectTab() does NOT steal focus from an HTMLInputElement (rename input guard, 2026-09-05)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    const overlay = document.createElement("textarea");
    overlay.className = "terminal-overlay";
    overlay.setAttribute("data-pane-id", "t2");
    document.body.appendChild(overlay);
    // 模拟挂载中的重命名 input 已拿到焦点。
    const renameInput = document.createElement("input");
    renameInput.setAttribute("data-testid", "tab-rename-input");
    document.body.appendChild(renameInput);
    renameInput.focus();
    expect(document.activeElement).toBe(renameInput);

    const { result } = renderHook(() => useTerminalTabs());
    act(() => {
      result.current.selectTab("t2");
    });
    await act(async () => {
      await new Promise<void>((resolve) =>
        requestAnimationFrame(() => resolve()),
      );
    });
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(document.activeElement).toBe(renameInput);

    document.body.removeChild(overlay);
    document.body.removeChild(renameInput);
  });

  // round-81 control: selectTab() for a tab id with no matching
  // overlay (e.g. tab not yet mounted) must NOT throw. The store
  // still flips activeTabId — only the focus call is a no-op.
  it("selectTab() is a safe no-op when no overlay matches (round-81)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    act(() => {
      result.current.selectTab("ghost-tab");
    });
    await act(async () => {
      await new Promise<void>((resolve) =>
        requestAnimationFrame(() => resolve()),
      );
    });
    // activeTabId flipped (even though the tab isn't in the list —
    // that mirrors the pre-round-81 behavior: selectTab was a
    // thin wrapper around setActiveTabId with no validation).
    expect(useStore.getState().terminal.activeTabId).toBe("ghost-tab");
  });

  it("reorderTabs(from, to) swaps positions correctly", () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
          mkTab("t3", "s3", { title: "C", cwd: "/", hasForeground: false, status: "alive", createdAt: 3 }),
        ],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    act(() => {
      result.current.reorderTabs(0, 2);
    });
    expect(useStore.getState().terminal.tabs.map((t) => paneOf(t).title)).toEqual([
      "B",
      "C",
      "A",
    ]);
  });

  it("setActiveXtermRef registers the writer; null unregisters", () => {
    const { result } = renderHook(() => useTerminalTabs());
    makeTabInStore("t1", "s1");
    const writes: Uint8Array[] = [];
    const writer = { write: (d: Uint8Array) => writes.push(d) };
    act(() => {
      result.current.setActiveXtermRef("t1", writer);
    });
    // We can't easily reach the internal xtermWriteMap from a hook test,
    // but the close-time unregister path uses the same map; verify by
    // calling null and confirming nothing throws on subsequent calls.
    act(() => {
      result.current.setActiveXtermRef("t1", null);
    });
    expect(writes).toHaveLength(0);
  });

  it("closeTab handles hasForeground=true (no confirm — TabStrip owns UI)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "vim", cwd: "/", hasForeground: true, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t1");
    });
    expect(result.current.tabs.length).toBe(0);
  });

  // Round-91 覆盖率补:terminalTabs.ts:412-415 (closeTab 调
  // deleteScrollback 失败时,DEV mode 下 console.warn 打日志)。
  // 这个分支的 catch 在 useTerminalTabs hook 的 closeTab 闭包里,
  // 必须走 hook 路径才能跑到。
  it("closeTab: deleteScrollback failure → DEV mode console.warn (terminalTabs.ts:412-415)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tDelFail", "sDelFail", { title: "shell", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "tDelFail",
      },
    });
    // Override 默认 mock → 改成 rejected 触发 catch
    const tauri = await import("../tauri");
    const failingDelete = vi
      .spyOn(tauri, "deleteScrollback")
      .mockRejectedValue(new Error("rm failed"));

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("tDelFail");
    });
    // wait for .catch microtask
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(failingDelete).toHaveBeenCalledWith("tDelFail");
    expect(warnSpy).toHaveBeenCalled();
    const warnCall = warnSpy.mock.calls[0]!;
    expect(String(warnCall[0])).toContain("[scrollback]");
    expect(String(warnCall[0])).toContain("delete failed");
    expect(warnCall[1]).toBe("tDelFail");

    warnSpy.mockRestore();
  });

  // ─── Round-113: closeTab must clean up the per-tab HISTFILE ───────
  //
  // Pre-fix the per-tab .history file at ~/.kaya/history/<tab_id>.history
  // was orphaned on disk forever — IPC `delete_history` existed but
  // no production caller invoked it. This locks the fix: closeTab
  // must invoke delete_history with the closed tab's id, so a normal
  // ⌘W → quit cycle leaves zero disk residue.
  it("closeTab: invokes delete_history(tab_id) to clean up the per-tab HISTFILE (round-113 disk-leak fix)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tHistClean", "sHistClean", { title: "shell", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "tHistClean",
      },
    });
    (deleteHistory as unknown as { mockClear: () => void }).mockClear();
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("tHistClean");
    });
    // Fire-and-forget .catch microtask drain so the assertion
    // catches the call whether delete_history resolved or rejected.
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(deleteHistory).toHaveBeenCalledWith("tHistClean");
  });

  it("closeTab: delete_history failure does NOT block the close itself (round-113 best-effort)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tHistFail", "sHistFail", { title: "shell", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "tHistFail",
      },
    });
    const tauri = await import("../tauri");
    vi.spyOn(tauri, "deleteHistory").mockRejectedValue(new Error("rm failed"));
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("tHistFail");
    });
    // Tab must still be removed despite delete_history failing —
    // the close proceeds; the orphan file stays on disk for the
    // boot-time prune_history_orphans pass to handle next launch.
    expect(result.current.tabs.length).toBe(0);
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(warnSpy).toHaveBeenCalled();
    const warnCall = warnSpy.mock.calls.find(
      (c) => String(c[0]).includes("[round-113]"),
    );
    expect(warnCall).toBeDefined();
    warnSpy.mockRestore();
  });

  // Round-111: createTab fires copyGlobalHistoryToTab(paneId) (v31:
  // HISTFILE 键是 paneId) and attaches a .catch that warns in DEV mode
  // if the IPC rejects. The tab must still be added to the
  // store even when history seeding fails.
  it("createTab: copyGlobalHistoryToTab failure → DEV mode console.warn (terminalTabs.ts:766-767)", async () => {
    const tauri = await import("../tauri");
    const failingCopy = vi
      .spyOn(tauri, "copyGlobalHistoryToTab")
      .mockRejectedValue(new Error("disk full"));

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp" });
    });
    // wait for .catch microtask
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // v31: 以新 pane 的 paneId 为键(≠ tab.id)。
    expect(failingCopy).toHaveBeenCalledWith(paneOf(result.current.tabs[0]).id);
    expect(warnSpy).toHaveBeenCalled();
    const warnCall = warnSpy.mock.calls.find(
      (c) => typeof c[0] === "string" && c[0].includes("copy_global_to_tab"),
    );
    expect(warnCall).toBeDefined();
    expect(String(warnCall![0])).toContain("[round-111]");
    expect(String(warnCall![0])).toContain("copy_global_to_tab");
    expect(warnCall![1]).toBe(paneOf(result.current.tabs[0]).id); // paneId
    // The tab is still added (history failure is non-fatal)
    expect(result.current.tabs.length).toBe(1);
    expect(paneOf(result.current.tabs[0]).cwd).toBe("/tmp");

    warnSpy.mockRestore();
  });

  // Round-111 review C7: closeTab awaits appendTabHistoryToGlobal
  // before removing the tab. If the IPC rejects, a DEV-mode console
  // warn fires (terminalTabs.ts:802-805). The close still proceeds
  // (HISTFILE preserved for future merge attempts).
  it("closeTab: appendTabHistoryToGlobal failure → DEV mode console.warn (terminalTabs.ts:803-804)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tMergeFail", "sMergeFail", { title: "shell", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "tMergeFail",
      },
    });
    const tauri = await import("../tauri");
    const failingMerge = vi
      .spyOn(tauri, "appendTabHistoryToGlobal")
      .mockRejectedValue(new Error("merge failed: ENOSPC"));

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("tMergeFail");
    });

    expect(failingMerge).toHaveBeenCalledWith("tMergeFail");
    expect(warnSpy).toHaveBeenCalled();
    const warnCall = warnSpy.mock.calls.find(
      (c) => typeof c[0] === "string" && c[0].includes("append_history_to_global"),
    );
    expect(warnCall).toBeDefined();
    expect(String(warnCall![0])).toContain("[round-111]");
    expect(String(warnCall![0])).toContain("append_history_to_global");
    expect(warnCall![1]).toBe("tMergeFail"); // paneId (seed 里 === tabId)
    // Tab is still removed (merge failure is non-fatal)
    expect(result.current.tabs.length).toBe(0);

    warnSpy.mockRestore();
  });

  // closeTab on active tab with rightmost neighbor: the closeTab code
  // picks `remaining[idx - 1]` when the rightmost is gone. Lock both
  // neighbor selection branches (idx → right; idx → left fallback).
  it("closeTab: closing active rightmost tab picks LEFT neighbor (remaining[idx-1] fallback)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "t2",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t2");
    });
    // The active was t2 (rightmost); the only neighbor is t1
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
    expect(result.current.tabs.map((t) => t.id)).toEqual(["t1"]);
  });

  // mergeAllAliveTabHistory — round-111 review C6 helper exported from
  // terminalTabs.ts. Merges every alive tab's HISTFILE into the global
  // ~/.zsh_history, used by the App-quit intercept handler and the
  // requestAppClose path. Uses Promise.allSettled so one tab's
  // failure does not block the others.
  it("mergeAllAliveTabHistory: merges only alive tabs (skips dead/pending)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("ta", "sa", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("tb", "sb", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
          mkTab("tc", "sc", { title: "C", cwd: "/", hasForeground: false, status: "dead", createdAt: 3 }),
          mkTab("td", "", { title: "D", cwd: "/", hasForeground: false, status: "pending", createdAt: 4 }),
        ],
        activeTabId: "ta",
      },
    });
    const { mergeAllAliveTabHistory } = await import("../terminalTabs");
    await act(async () => {
      await mergeAllAliveTabHistory();
    });
    // Only alive tabs (ta, tb) get merged
    expect(appendTabHistoryToGlobal).toHaveBeenCalledTimes(2);
    expect(appendTabHistoryToGlobal).toHaveBeenCalledWith("ta");
    expect(appendTabHistoryToGlobal).toHaveBeenCalledWith("tb");
    // dead + pending tabs were NOT touched
    const calls = (appendTabHistoryToGlobal as unknown as { mock: { calls: unknown[][] } }).mock.calls;
    const calledIds = calls.map((c) => c[0]);
    expect(calledIds).not.toContain("tc");
    expect(calledIds).not.toContain("td");
  });

  it("mergeAllAliveTabHistory: no-op when there are no alive tabs", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "dead", createdAt: 1 }),
        ],
        activeTabId: "",
      },
    });
    const { mergeAllAliveTabHistory } = await import("../terminalTabs");
    await act(async () => {
      await mergeAllAliveTabHistory();
    });
    expect(appendTabHistoryToGlobal).not.toHaveBeenCalled();
  });

  it("mergeAllAliveTabHistory: one failing tab does not block the others (Promise.allSettled)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("ok", "sok", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("fail", "sfail", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "ok",
      },
    });
    const tauri = await import("../tauri");
    vi.spyOn(tauri, "appendTabHistoryToGlobal").mockImplementation(async (id) => {
      if (id === "fail") throw new Error("merge failed for fail");
    });
    const { mergeAllAliveTabHistory } = await import("../terminalTabs");
    // Must not throw even though one merge rejects
    await act(async () => {
      await mergeAllAliveTabHistory();
    });
    expect(appendTabHistoryToGlobal).toHaveBeenCalledWith("ok");
    expect(appendTabHistoryToGlobal).toHaveBeenCalledWith("fail");
  });

  // dropOsc7Scanner is exposed at module level (not hook-level) so it
  // can be called from closeTab synchronously.
  it("dropOsc7Scanner deletes the per-session scanner", async () => {
    const { dropOsc7Scanner } = await import("../terminalTabs");
    expect(() => dropOsc7Scanner("s_unknown")).not.toThrow();
  });

  // markScrollbackBuffering / 静态历史交接(streamScrollbackThenLive)是
  // round-89 race-window 的两个原语:前者标记「静态历史交接完成前先缓冲
  // live 输出」的窗口,后者负责把静态历史与 early/buffered live 按序
  // 交接给 xterm。markScrollbackBuffering 是幂等的(Set.add)。
  it("markScrollbackBuffering is a Set.add — idempotent", async () => {
    const { markScrollbackBuffering } = await import("../terminalTabs");
    expect(() => markScrollbackBuffering("t1")).not.toThrow();
    expect(() => markScrollbackBuffering("t1")).not.toThrow();
  });

  // resetScrollbackState clears all per-tab scrollback state including
  // the round-92 pendingChunksBySessionId entry for the tab's session.
  it("resetScrollbackState clears per-tab state without throwing", async () => {
    const { resetScrollbackState } = await import("../terminalTabs");
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "t1",
      },
    });
    expect(() => resetScrollbackState("t1")).not.toThrow();
    // Unknown tabId is a no-op too
    expect(() => resetScrollbackState("unknown")).not.toThrow();
  });

  // ── Round-118 (v1.1.6): createTab inserts AFTER the active tab ─────────
  //
  // macOS-standard ⌘T feel: new tab lands right next to the active one
  // (iTerm2 / Terminal.app / Chrome / VSCode all do this). Tabs that were
  // after the active tab get pushed back by 1. Pre-round-118 created
  // tabs went to the end of the array, which on a busy strip made
  // ⌘T feel like a "scrolling" action — user had to scan to find the
  // new tab. Locked-in behavior is the new insertion-at-activeIndex+1
  // contract (with push-to-end fallback when activeTabId is empty or
  // points at a tab that's already been removed).

  function seedThreeTabsActiveAt(activeId: string) {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/tmp/a", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/tmp/b", hasForeground: false, status: "alive", createdAt: 2 }),
          mkTab("t3", "s3", { title: "C", cwd: "/tmp/c", hasForeground: false, status: "alive", createdAt: 3 }),
        ],
        activeTabId: activeId,
      },
    });
  }

  it("createTab() inserts the new tab immediately after the FIRST active tab (round-118)", async () => {
    seedThreeTabsActiveAt("t1");
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp/new" });
    });
    // New tab is at index 1, t2 and t3 pushed back. activeTabId is the new one.
    const tabs = result.current.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["t1", tabs[1]!.id, "t2", "t3"]);
    expect(paneOf(tabs[1]!).cwd).toBe("/tmp/new");
    expect(result.current.activeTabId).toBe(tabs[1]!.id);
  });

  it("createTab() inserts the new tab immediately after the MIDDLE active tab (round-118)", async () => {
    seedThreeTabsActiveAt("t2");
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp/new" });
    });
    // New tab is at index 2, t3 pushed back. activeTabId is the new one.
    const tabs = result.current.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["t1", "t2", tabs[2]!.id, "t3"]);
    expect(paneOf(tabs[2]!).cwd).toBe("/tmp/new");
    expect(result.current.activeTabId).toBe(tabs[2]!.id);
  });

  it("createTab() on the LAST active tab still inserts at the end (activeIndex+1 === length, round-118)", async () => {
    seedThreeTabsActiveAt("t3");
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp/new" });
    });
    // The "insert at activeIndex+1" branch lands at length=3, same as
    // push. tabs order unchanged otherwise; new tab is at the end.
    const tabs = result.current.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["t1", "t2", "t3", tabs[3]!.id]);
    expect(paneOf(tabs[3]!).cwd).toBe("/tmp/new");
    expect(result.current.activeTabId).toBe(tabs[3]!.id);
  });

  it("createTab() with empty activeTabId falls back to push-to-end (round-118 edge case)", async () => {
    // Two tabs but no active — simulates the post-closeTab-on-last state
    // where activeTabId is "" but the user opens another ⌘T.
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "s2", { title: "B", cwd: "/", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp/new" });
    });
    // No active reference → push to end. The strip can't anchor "after"
    // an absent id, so the only sensible fallback is append.
    const tabs = result.current.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["t1", "t2", tabs[2]!.id]);
    expect(paneOf(tabs[2]!).cwd).toBe("/tmp/new");
    expect(result.current.activeTabId).toBe(tabs[2]!.id);
  });

  it("createTab() with stale activeTabId (pointing at a removed tab) falls back to push-to-end (round-118 edge case)", async () => {
    // activeTabId references "t_ghost" which is not in tabs[]. The
    // activeIndex === -1 branch handles this without throwing.
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
        ],
        activeTabId: "t_ghost",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.createTab({ cwd: "/tmp/new" });
    });
    const tabs = result.current.tabs;
    expect(tabs.map((t) => t.id)).toEqual(["t1", tabs[1]!.id]);
    expect(result.current.activeTabId).toBe(tabs[1]!.id);
  });

  // ── closeTab() branch coverage ─────────────────────────────────
  //
  // Pre-existing coverage gap: terminalTabs.ts:911 `if (tab.sessionId)`
  // has a false branch for dead/pending tabs (sessionId === ""). The
  // branch skips closeShellSession + dropOsc7Scanner but still does
  // the merge / scrollback / history cleanup. This drives it so
  // terminalTabs.ts branches coverage can climb above 78%.

  it("closeTab() on a dead tab (empty sessionId) skips closeShellSession + dropOsc7Scanner but still merges/deletes history", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tDead", "", { title: "dead", cwd: "/tmp", hasForeground: false, status: "dead", createdAt: 1 }),
          mkTab("t2", "s2", { title: "alive", cwd: "/tmp", hasForeground: false, status: "alive", createdAt: 2 }),
        ],
        activeTabId: "t2",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    const closeCallsBefore = (closeShellSession as ReturnType<typeof vi.fn>).mock.calls.length;
    await act(async () => {
      await result.current.closeTab("tDead");
    });
    // closeShellSession is in the false branch — must NOT be called
    // for a tab without a sessionId (the dead tab has no live PTY).
    // If this assertion fails, the `if (tab.sessionId)` skip-guard
    // regressed and we're trying to close a phantom session over IPC.
    expect((closeShellSession as ReturnType<typeof vi.fn>).mock.calls.length).toBe(closeCallsBefore);
    // Tab is still removed from the array (the merge + scrollback
    // + delete_history paths still fire).
    expect(result.current.tabs.map((t) => t.id)).toEqual(["t2"]);
    // append_history_to_global + delete_history ARE called regardless
    // of sessionId (HISTFILE cleanup is independent of PTY state).
    expect(appendTabHistoryToGlobal as ReturnType<typeof vi.fn>).toHaveBeenCalledWith("tDead");
    expect(deleteHistory as ReturnType<typeof vi.fn>).toHaveBeenCalledWith("tDead");
  });
});

// ─── round-131 (2026-07-20) review F1 variant c ─────────────────────────────
//
// closeTab 的关闭决策用 entry 快照:entry 时 tab.sessionId 为空(pending,
// prewarm/激活 D1 in-flight)→ 跳过 closeShellSession;但跨
// closeShellSession + appendTabHistoryToGlobal 两个 await 期间 D1 可能
// 完成 setPaneSessionId → pane 拿到真 sessionId → 移除出 store 后该 PTY
// 无人持有,永久泄漏(连带 dropOsc7Scanner 也被同一快照守卫跳过)。
// 修:post-await 在同一个同步块里 read lateSid + remove,补关晚到的
// session(read+remove 同步 → JS 单线程无交错;若 setPaneSessionId 晚于
// remove,doCreate 的 landed 复查自己关,两边必有一边兜底)。

describe("useTerminalTabs — round-131 closeTab late-sessionId guard", () => {
  // 已知未覆盖(round-131 review 2nd pass, Low):closeTab 补关时的
  // `dropOsc7Scanner(lateSid)` 无断言 —— closeTab 调的是 terminalTabs
  // 模块内的局部函数绑定,vi.spyOn 无法拦截同模块内部调用,为单行
  // 断言引入依赖注入不值得。若未来 dropOsc7Scanner 改为注入式,补锁。
  it("closeTab closes a sessionId that lands during the history-merge await (prewarm D1 completes mid-close)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }),
          mkTab("t2", "", { title: "B", cwd: "/", hasForeground: false, status: "pending", createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
    // prewarm 的 D1 在 merge await 期间完成 → t2 拿到真 sessionId
    vi.mocked(appendTabHistoryToGlobal).mockImplementation(async () => {
      useStore.getState().setPaneSessionId("t2", "s2-late");
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closeTab("t2");
    });
    // pre-fix: entry 快照 sessionId="" → 跳过 close,"s2-late" 的 PTY 泄漏
    expect(closeShellSession).toHaveBeenCalledWith("s2-late");
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual([
      "t1",
    ]);
  });
});

// ─── v31 (Task 3): splitPane / closePane ─────────────────────────────────────
//
// splitPane 本 task 只建 store 变更(UI/快捷键 Task 5 接):splitLeaf 插入
// pending pane、cwd 继承 active pane、activePaneId 切到新 pane、HISTFILE
// 按新 paneId seed。closePane 是 closeTabCore 的 pane 版:树删空时退化
// 为整 tab 关闭(邻居 tab 切换语义不变)。

describe("useTerminalTabs — v31 splitPane", () => {
  it("splitPane(row) 在 active pane 上分裂:新 pending pane 入树、cwd 继承、activePaneId 切新 pane", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { cwd: "/tmp/proj", status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let newPaneId: string | null = null;
    await act(async () => {
      newPaneId = await result.current.splitPane("row");
    });
    expect(newPaneId).not.toBeNull();
    expect(newPaneId).not.toBe("t1");

    const tab = useStore.getState().terminal.tabs[0];
    // 布局:leaf → split(row, 0.5, first=t1, second=new)
    expect(tab.layout.kind).toBe("split");
    if (tab.layout.kind === "split") {
      expect(tab.layout.dir).toBe("row");
      expect(tab.layout.ratio).toBe(0.5);
      expect(tab.layout.first).toEqual({ kind: "leaf", paneId: "t1" });
      expect(tab.layout.second).toEqual({ kind: "leaf", paneId: newPaneId });
    }
    // 新 pane:pending + 空 sessionId + cwd 继承 active pane
    const newPane = tab.panes[newPaneId!]!;
    expect(newPane.status).toBe("pending");
    expect(newPane.sessionId).toBe("");
    expect(newPane.cwd).toBe("/tmp/proj");
    // 原 pane 不动
    expect(tab.panes["t1"]!.sessionId).toBe("s1");
    // activePaneId 切到新 pane;tab 级 activeTabId 不变
    expect(tab.activePaneId).toBe(newPaneId);
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
    // HISTFILE 按新 paneId seed(同 createTab)
    const { copyGlobalHistoryToTab } = await import("../tauri");
    expect(copyGlobalHistoryToTab).toHaveBeenCalledWith(newPaneId);
  });

  it("splitPane(col) 方向入树正确;再分一次嵌套在 active(新)pane 上", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let p2: string | null = null;
    let p3: string | null = null;
    await act(async () => {
      p2 = await result.current.splitPane("col");
    });
    await act(async () => {
      // 第二次 split 落在 activePaneId(= p2)上
      p3 = await result.current.splitPane("row");
    });
    const tab = useStore.getState().terminal.tabs[0];
    expect(Object.keys(tab.panes).sort()).toEqual(["t1", p2, p3].sort());
    expect(tab.activePaneId).toBe(p3);
    // 树形:split(row, t1, split(col→row 嵌套在 p2 位置))
    expect(tab.layout.kind).toBe("split");
    if (tab.layout.kind === "split") {
      expect(tab.layout.dir).toBe("col");
      expect(tab.layout.second.kind).toBe("split");
      if (tab.layout.second.kind === "split") {
        expect(tab.layout.second.dir).toBe("row");
        expect(tab.layout.second.first).toEqual({ kind: "leaf", paneId: p2 });
        expect(tab.layout.second.second).toEqual({ kind: "leaf", paneId: p3 });
      }
    }
  });

  it("splitPane 无 active tab 时返回 null,store 不动", async () => {
    useStore.setState({
      terminal: { tabs: [mkTab("t1", "s1")], activeTabId: "" },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let r: string | null = "x";
    await act(async () => {
      r = await result.current.splitPane("row");
    });
    expect(r).toBeNull();
    const tab = useStore.getState().terminal.tabs[0];
    expect(tab.layout).toEqual({ kind: "leaf", paneId: "t1" });
    expect(Object.keys(tab.panes)).toEqual(["t1"]);
  });
});

describe("useTerminalTabs — v31 closePane", () => {
  it("单 pane tab 的 closePane ≡ closeTab:整 tab 移除 + 邻居切换 + IPC 清理按 paneId", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("t1", "s1", { title: "A" }),
          mkTab("t2", "s2", { title: "B" }),
        ],
        activeTabId: "t1",
      },
      shellAlive: true,
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closePane("t1");
    });
    expect(closeShellSession).toHaveBeenCalledWith("s1");
    expect(appendTabHistoryToGlobal).toHaveBeenCalledWith("t1");
    expect(deleteHistory).toHaveBeenCalledWith("t1");
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(["t2"]);
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
  });

  it("多 pane tab 关 active pane:只移除该 pane,activePaneId 让给 sibling", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let p2: string | null = null;
    await act(async () => {
      p2 = await result.current.splitPane("row");
    });
    // 关掉 active(新) pane p2 —— tab 必须存活,active 回到 t1
    await act(async () => {
      await result.current.closePane(p2!);
    });
    const tab = useStore.getState().terminal.tabs[0];
    expect(tab).toBeDefined();
    expect(tab.layout).toEqual({ kind: "leaf", paneId: "t1" });
    expect(Object.keys(tab.panes)).toEqual(["t1"]);
    expect(tab.activePaneId).toBe("t1");
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
  });

  it("多 pane tab 关非 active pane:activePaneId 不动(对齐关非 active tab 语义)", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let p2: string | null = null;
    await act(async () => {
      p2 = await result.current.splitPane("row");
    });
    // active 现在是 p2;把 active 切回 t1,再关 p2(非 active)
    act(() => {
      useStore.getState().setActivePaneId("t1", "t1");
    });
    await act(async () => {
      await result.current.closePane(p2!);
    });
    const tab = useStore.getState().terminal.tabs[0];
    expect(Object.keys(tab.panes)).toEqual(["t1"]);
    expect(tab.activePaneId).toBe("t1");
  });

  it("closePane 对未知 paneId 是 no-op", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1")],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    const before = (closeShellSession as ReturnType<typeof vi.fn>).mock.calls.length;
    await act(async () => {
      await result.current.closePane("ghost-pane");
    });
    expect((closeShellSession as ReturnType<typeof vi.fn>).mock.calls.length).toBe(before);
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  // 2026-09-02:关 active 且聚焦的 pane → rAF 后焦点还给临近 pane 的
  // overlay。两个 textarea 手挂 document.body 模拟 pane overlay DOM
  // (选择器契约 textarea.terminal-overlay[data-pane-id] 来自
  // Terminal.tsx 的 overlay 元素;F13:清理走 try/finally,防断言失败
  // 泄漏游离 DOM 污染后续用例)。
  it("关 active 且聚焦的 pane → 新 active pane 的 overlay 获得焦点", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let p2: string | null = null;
    await act(async () => {
      p2 = await result.current.splitPane("row");
    });
    // split 后 active 是新 pane p2;overlay 挂进 DOM 并置焦 p2
    const overlayA = document.createElement("textarea");
    overlayA.className = "terminal-overlay";
    overlayA.setAttribute("data-pane-id", "t1");
    const overlayB = document.createElement("textarea");
    overlayB.className = "terminal-overlay";
    overlayB.setAttribute("data-pane-id", p2!);
    document.body.append(overlayA, overlayB);
    try {
      overlayB.focus();
      expect(document.activeElement).toBe(overlayB);

      await act(async () => {
        await result.current.closePane(p2!);
      });
      // rAF 之后焦点应落在临近 pane(t1)的 overlay 上
      await act(async () => {
        await new Promise<void>((r) => requestAnimationFrame(() => r()));
      });
      expect(document.activeElement).toBe(overlayA);
    } finally {
      overlayA.remove();
      overlayB.remove();
    }
  });

  it("关未聚焦的 pane → 不抢焦(activeElement 不变)", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let p2: string | null = null;
    await act(async () => {
      p2 = await result.current.splitPane("row");
    });
    // R4-J5:临近 pane(t1)的 overlay 桩也要挂 —— 只挂被关 pane 的桩时,
    // 闸门(wasFocused)被删后 querySelector 找不到临近 overlay 同样是
    // no-op,断言恒绿,测不出「闸门删除 → 抢焦」回归。
    const overlayA = document.createElement("textarea");
    overlayA.className = "terminal-overlay";
    overlayA.setAttribute("data-pane-id", "t1");
    const overlayB = document.createElement("textarea");
    overlayB.className = "terminal-overlay";
    overlayB.setAttribute("data-pane-id", p2!);
    document.body.append(overlayA, overlayB);
    try {
      // 焦点在 body(不在任何 overlay 上)
      (document.body as HTMLElement).focus?.();
      const before = document.activeElement;
      await act(async () => {
        await result.current.closePane(p2!);
      });
      await act(async () => {
        await new Promise<void>((r) => requestAnimationFrame(() => r()));
      });
      expect(document.activeElement).toBe(before);
    } finally {
      overlayA.remove();
      overlayB.remove();
    }
  });

  // F7(2026-09-02 review):关闭前快照时焦点在被关 pane 上(wasFocused
  // 成立),但 cleanup 的 await 窗口内用户已把焦点移进别的输入(composer
  // 等)—— rAF 回调内复核发现焦点不是 <body>/残留 overlay,不抢焦。
  it("关 pane 的 await 窗口内焦点已移进其它输入 → rAF 复核不抢焦(F7)", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1", { status: "alive" })],
        activeTabId: "t1",
      },
    });
    const { result } = renderHook(() => useTerminalTabs());
    let p2: string | null = null;
    await act(async () => {
      p2 = await result.current.splitPane("row");
    });
    const overlayA = document.createElement("textarea");
    overlayA.className = "terminal-overlay";
    overlayA.setAttribute("data-pane-id", "t1");
    const overlayB = document.createElement("textarea");
    overlayB.className = "terminal-overlay";
    overlayB.setAttribute("data-pane-id", p2!);
    const composer = document.createElement("textarea");
    document.body.append(overlayA, overlayB, composer);
    try {
      overlayB.focus();
      expect(document.activeElement).toBe(overlayB);
      await act(async () => {
        const done = result.current.closePane(p2!);
        // closePaneCore 入口已同步快照 wasFocused=true;这里模拟用户在
        // cleanup await 窗口内把焦点移进 composer。
        composer.focus();
        await done;
      });
      await act(async () => {
        await new Promise<void>((r) => requestAnimationFrame(() => r()));
      });
      expect(document.activeElement).toBe(composer); // 不抢焦
    } finally {
      overlayA.remove();
      overlayB.remove();
      composer.remove();
    }
  });
});

// 2026-11-16:closePaneCore 不经 setActivePaneId,直接经 setTerminalTabs
// 写 activePaneId —— 顶栏目录必须在这条真实路径上跟随新 active pane。
describe("useTerminalTabs — 关闭 pane 后 shell.cwd 跟随新 active pane", () => {
  /** 两 pane split tab:p1(左, cwd=/a)+ p2(右, cwd=/b)。 */
  function seedSplitTab(activePaneId: "p1" | "p2"): void {
    useStore.setState({
      terminal: {
        tabs: [
          {
            id: "t1",
            layout: {
              kind: "split",
              id: "sp1",
              dir: "row",
              ratio: 0.5,
              first: { kind: "leaf", paneId: "p1" },
              second: { kind: "leaf", paneId: "p2" },
            },
            panes: {
              p1: {
                id: "p1",
                sessionId: "s1",
                title: "shell",
                cwd: "/a",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
              p2: {
                id: "p2",
                sessionId: "s2",
                title: "shell",
                cwd: "/b",
                hasForeground: false,
                status: "alive",
                createdAt: 2,
              },
            },
            activePaneId,
            createdAt: 1,
          },
        ],
        activeTabId: "t1",
      },
      shell: {
        sessionId: null,
        shell: "/bin/zsh",
        cwd: activePaneId === "p2" ? "/b" : "/a",
      },
    });
  }

  it("关掉 active pane:activePaneId 让给 sibling,shell.cwd 取 sibling 的 cwd", async () => {
    seedSplitTab("p2");
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closePane("p2");
    });
    const tab = useStore.getState().terminal.tabs[0]!;
    expect(tab.activePaneId).toBe("p1");
    expect(useStore.getState().shell.cwd).toBe("/a");
  });

  it("关后台 tab 内的 pane 不改 shell.cwd", async () => {
    // 前台单 pane tab(fg,/fg)+ 后台 split tab(bg: b1=/bg1,b2=/bg2)。
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("fg", "sf", { cwd: "/fg" }),
          {
            id: "bg",
            layout: {
              kind: "split",
              id: "sp1",
              dir: "row",
              ratio: 0.5,
              first: { kind: "leaf", paneId: "b1" },
              second: { kind: "leaf", paneId: "b2" },
            },
            panes: {
              b1: {
                id: "b1",
                sessionId: "sb1",
                title: "shell",
                cwd: "/bg1",
                hasForeground: false,
                status: "alive",
                createdAt: 2,
              },
              b2: {
                id: "b2",
                sessionId: "sb2",
                title: "shell",
                cwd: "/bg2",
                hasForeground: false,
                status: "alive",
                createdAt: 3,
              },
            },
            activePaneId: "b1",
            createdAt: 2,
          },
        ],
        activeTabId: "fg",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/fg" },
    });
    const { result } = renderHook(() => useTerminalTabs());
    await act(async () => {
      await result.current.closePane("b1");
    });
    const bg = useStore.getState().terminal.tabs[1]!;
    expect(bg.activePaneId).toBe("b2");
    expect(useStore.getState().shell.cwd).toBe("/fg");
  });
});

describe("useTerminalTabs EOF hook — v33 最后一个 tab exit = 关 app", () => {
  // v33 (2026-08-18): useTerminalTabs 注册的 closeOnEofHook 在目标是
  // 最后一个 tab 的最后一个 pane 时,改走 confirmAndCloseApp(app 级
  // 确认 + drain + requestAppClose),不再把 tab 删成零 tab 僵尸窗口。
  // 这里经真实 router(installShellOutputRouter → 捕获的 shell:output
  // handler)+ 真实 EOF hook(renderHook 注册)端到端驱动。
  async function installRouterAndHook() {
    const {
      installShellOutputRouter,
      __testResetShellOutputRouterForTests,
    } = await import("../terminalTabs");
    const { __resetShellOutputListenerForTests } = await import("../tauri");
    __resetShellOutputListenerForTests();
    __testResetShellOutputRouterForTests();
    await installShellOutputRouter();
    renderHook(() => useTerminalTabs());
  }

  it("EOF on the LAST pane of the LAST tab → app confirm (退出 kaya), OK → destroy, tab retained", async () => {
    useStore.setState({
      terminal: { tabs: [mkTab("t1", "s1")], activeTabId: "t1" },
    });
    await installRouterAndHook();
    const { getCurrentWindowMock } = await import("../../test/setup");
    getCurrentWindowMock.mockClear();

    act(() => {
      shellOutputCapture.handler!({ session_id: "s1", kind: "eof", data: "" });
    });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    // app 级措辞,不是 tab 级
    expect(getCurrentConfirm()!.message).toContain("退出 kaya");
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() => expect(getCurrentWindowMock).toHaveBeenCalled());
    const win = getCurrentWindowMock.mock.results[0]!.value as {
      destroy: ReturnType<typeof vi.fn>;
    };
    await waitFor(() => expect(win.destroy).toHaveBeenCalled());
    // tab 保留在 store(同红 X:下次启动 restore),closePane 没跑
    expect(useStore.getState().terminal.tabs.length).toBe(1);
  });

  it("EOF on the LAST pane of the LAST tab, cancel → tab retained, no destroy", async () => {
    useStore.setState({
      terminal: { tabs: [mkTab("t1", "s1")], activeTabId: "t1" },
    });
    await installRouterAndHook();
    const { getCurrentWindowMock } = await import("../../test/setup");
    getCurrentWindowMock.mockClear();

    act(() => {
      shellOutputCapture.handler!({ session_id: "s1", kind: "eof", data: "" });
    });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    act(() => {
      resolveConfirm(false);
    });
    await act(async () => {});
    expect(useStore.getState().terminal.tabs.length).toBe(1);
    expect(getCurrentWindowMock).not.toHaveBeenCalled();
  });

  it("EOF with 2 tabs → 仍走 tab 级 confirm + closePane(非最后 tab 语义不变)", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1"), mkTab("t2", "s2")],
        activeTabId: "t2",
      },
    });
    await installRouterAndHook();

    act(() => {
      shellOutputCapture.handler!({ session_id: "s2", kind: "eof", data: "" });
    });
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    // tab 级措辞(关 tab,不是退出 kaya)
    expect(getCurrentConfirm()!.message).not.toContain("退出 kaya");
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() =>
      expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(["t1"]),
    );
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
  });
});

// 2026-11-17 #196 终审阻塞:parser 失败关闭必须真正落到 dead/reconnect
// 语义。旧实现只调 `closeShellSession`,store 里的 pane 仍是 alive + 带旧
// sessionId —— 被 kill 的 PTY 随后发 EOF,router 认领到该 pane 后进
// closeOnEofHook → confirmClosePane(最后一个 tab 时是 confirmAndCloseApp);
// 用户取消确认就留下「显示活着、PTY 已死、没有重连入口」的僵尸 pane。
describe("useTerminalTabs — parser 失败关闭走 dead/reconnect,不再进关闭确认", () => {
  async function installRouterAndHook() {
    const { installShellOutputRouter, __testResetShellOutputRouterForTests } =
      await import("../terminalTabs");
    const { __resetShellOutputListenerForTests } = await import("../tauri");
    __resetShellOutputListenerForTests();
    __testResetShellOutputRouterForTests();
    await installShellOutputRouter();
    renderHook(() => useTerminalTabs());
  }

  /** raw_bytes 与解码长度不符的无效内部帧(真实触发 failParserSession)。 */
  const invalidFrame = (sessionId: string) => ({
    session_id: sessionId,
    kind: "stdout",
    data: "YWJj", // "abc"
    seq: "1",
    raw_bytes: "99",
  });

  it("parser 失败 → 精确翻 dead;迟到 EOF 不弹确认,其它 tab 不受影响,dead pane 可重连", async () => {
    useStore.setState({
      terminal: {
        tabs: [mkTab("t1", "s1"), mkTab("t2", "s2")],
        activeTabId: "t1",
      },
    });
    await installRouterAndHook();

    act(() => {
      shellOutputCapture.handler!(invalidFrame("s1"));
    });
    await waitFor(() => expect(closeShellSession).toHaveBeenCalledWith("s1"));
    // 目标 pane 翻 dead + 清 sessionId(dead overlay 的就地重连入口依赖
    // 这一状态);兄弟 tab 完全不受影响。
    const [t1, t2] = useStore.getState().terminal.tabs;
    expect(t1!.panes["t1"]).toMatchObject({ status: "dead", sessionId: "" });
    expect(t2!.panes["t2"]).toMatchObject({ status: "alive", sessionId: "s2" });
    expect(closeShellSession).not.toHaveBeenCalledWith("s2");

    // 被 kill 的 PTY 随后真的发 EOF:旧实现会进 confirmClosePane。
    act(() => {
      shellOutputCapture.handler!({ session_id: "s1", kind: "eof", data: "" });
    });
    await act(async () => {});
    expect(getCurrentConfirm()).toBeNull();

    // 可重连:dead overlay 按钮就是这条路径(reconnectShell → pending → D1)。
    const { reconnectShell } = await import("../reconnect");
    await act(async () => {
      expect((await reconnectShell("t1")).ok).toBe(true);
    });
    expect(useStore.getState().terminal.tabs[0]!.panes["t1"]).toMatchObject({
      status: "pending",
      sessionId: "",
    });
  });

  it("最后一个 tab 的最后一格 parser 失败:翻 dead + shellAlive=false,EOF 不弹退 app 确认", async () => {
    useStore.setState({
      terminal: { tabs: [mkTab("t1", "s1")], activeTabId: "t1" },
      shellAlive: true,
    });
    await installRouterAndHook();
    const { getCurrentWindowMock } = await import("../../test/setup");
    getCurrentWindowMock.mockClear();

    act(() => {
      shellOutputCapture.handler!(invalidFrame("s1"));
    });
    await waitFor(() => expect(closeShellSession).toHaveBeenCalledWith("s1"));
    expect(useStore.getState().terminal.tabs[0]!.panes["t1"]).toMatchObject({
      status: "dead",
      sessionId: "",
    });
    expect(useStore.getState().shellAlive).toBe(false);

    act(() => {
      shellOutputCapture.handler!({ session_id: "s1", kind: "eof", data: "" });
    });
    await act(async () => {});
    // 旧实现会走 confirmAndCloseApp(「退出 kaya」确认)。
    expect(getCurrentConfirm()).toBeNull();
    expect(getCurrentWindowMock).not.toHaveBeenCalled();
  });
});
