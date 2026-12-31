import { describe, it, expect, beforeEach, vi } from "vitest";
import * as tauri from "../tauri";
import { useStore, type TerminalPane, type TerminalTab } from "../store";

// v31 pane 模型:统一约定 pane.id === tab.id(与 v30→v31 迁移产物一致),
// 旧断言里的 id 不用变。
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

vi.mock("../tauri", () => ({
  closeShellSession: vi.fn(),
  createShellSession: vi.fn(),
  writeToShell: vi.fn(),
  readScrollbackChunk: vi.fn(),
}));

import { reconnectShell } from "../reconnect";

describe("reconnectShell", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    // Reset store: seed one active tab so reconnectShell has a target.
    useStore.setState({
      shell: {
        sessionId: null,
        shell: "/bin/zsh",
        cwd: "",
      },
      shellAlive: true,
      terminal: {
        tabs: [makeTab("tab_test", { sessionId: "old-test", cwd: "", createdAt: 0 })],
        activeTabId: "tab_test",
      },
    } as any);
  });

  it("returns ok=true after flipping tab to status=pending (D1 takes over)", async () => {
    // Round-100 (2026-07-09): reconnectShell no longer calls
    // createShellSession directly. It flips the tab to status="pending"
    // + clears sessionId, and Terminal.tsx::mount effect's D1 path
    // takes over (measure pane → createShellSession({cols,rows}) →
    // setTabSessionId). reconnectShell returns ok=true immediately
    // after the flip — D1 is async, callers observe success/failure
    // via tab.status changes (alive = D1 succeeded, dead = D1
    // catch block fired, reconnect button reappears).
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    const result = await reconnectShell();
    expect(result).toEqual({ ok: true });
    const tabs = useStore.getState().terminal.tabs;
    // After reconnect: tab is pending with empty sessionId. D1 will
    // setTabSessionId once the new PTY is created.
    expect(tabs[0].panes["tab_test"]!.sessionId).toBe("");
    expect(tabs[0].panes["tab_test"]!.status).toBe("pending");
    expect(tauri.closeShellSession).toHaveBeenCalledWith("old-test");
    // Round-100: NO direct createShellSession from reconnectShell.
    // The D1 effect in Terminal.tsx mount calls it with measured cols/rows.
    expect(tauri.createShellSession).not.toHaveBeenCalled();
  });

  it("swallows close error and still flips tab to pending", async () => {
    // Boundary: old session already closed by PTY release — closeShellSession
    // throws but reconnectShell must still flip to pending so D1 can retry.
    vi.mocked(tauri.closeShellSession).mockRejectedValue(new Error("already closed"));

    const result = await reconnectShell();
    expect(result).toEqual({ ok: true });
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs[0].panes["tab_test"]!.status).toBe("pending");
    expect(tabs[0].panes["tab_test"]!.sessionId).toBe("");
  });

  it("round-82: does NOT call writeToShell for cwd anchor (Rust owns cmd.cwd)", async () => {
    // Rust `cmd.cwd(resolved)` already sets process cwd before zsh
    // spawns; reconnectShell must NOT post a `cd "..."` to the PTY
    // (zle would echo those bytes back as visible noise AND they'd
    // be persisted to the round-89 scrollback log). Round-100 just
    // reinforces this invariant — D1 doesn't touch writeToShell either.
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    useStore.setState({
      terminal: {
        tabs: [makeTab("tab_test", { sessionId: "old-3", cwd: "~/test", createdAt: 0 })],
        activeTabId: "tab_test",
      },
    } as any);

    const result = await reconnectShell();
    expect(result).toEqual({ ok: true });
    expect(tauri.writeToShell).not.toHaveBeenCalled();
  });

  it("round-82: does NOT call writeToShell for preexec/precmd hooks (Rust ZDOTDIR owns)", async () => {
    // Rust `install_session_zshrc` writes preexec/precmd into the
    // per-session ZDOTDIR .zshrc that zsh sources during interactive
    // login startup — BEFORE zle activates, so no echo. Reconnect
    // must NOT post the hooks via writeToShell (zle would echo them
    // back as visible noise).
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    const result = await reconnectShell();
    expect(result).toEqual({ ok: true });
    expect(tauri.writeToShell).not.toHaveBeenCalled();
  });

  it("sets shellAlive=false at start (D1 will flip it back via setTabSessionId)", async () => {
    // Boundary: shellAlive must be false BEFORE D1 fires, so the
    // reconnect window gates handleSend (race prevention) and the UI
    // shows the pane as dead. (2026-08-20 C2: xterm clear+reset 已不再
    // 依赖 shellAlive false→true —— wipe 改由本 pane sessionId 替换
    // 触发;此处断言保留的是 shellAlive=false 的 gate/视觉语义。)
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    const result = await reconnectShell();
    expect(result).toEqual({ ok: true });
    // shellAlive is false after reconnectShell returns (D1 hasn't run yet)
    expect(useStore.getState().shellAlive).toBe(false);
  });

  it("reconnectShell does NOT call createShellSession — D1 owns that", async () => {
    // Round-100 lock: even if a future refactor moves createShellSession
    // back into reconnectShell, this test would catch the regression
    // (the bug was: createShellSession called WITHOUT cols/rows → 200x50
    // fallback → Claude Code formatted for wrong cols).
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    await reconnectShell();
    expect(tauri.createShellSession).not.toHaveBeenCalled();
  });

  it("handles rapid double-click on reconnect (both calls complete)", async () => {
    // v22: reconnectShell takes a tabId; the double-click guard is React-side
    // (in TabStrip via useTerminalTabs). reconnectShell itself is stateless
    // wrt in-flight guards, so two concurrent calls both succeed and the
    // second write wins on store. Round-100: both calls flip to pending +
    // call closeShellSession. The second call's closeShellSession targets
    // the (post-first-call) empty sessionId — closeShellSession with an
    // unknown sid returns Err, but reconnectShell swallows it.
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    const p1 = reconnectShell();
    const p2 = reconnectShell();

    const [r1, r2] = await Promise.all([p1, p2]);
    expect(r1.ok).toBe(true);
    expect(r2.ok).toBe(true);
    // Tab is still pending (D1 hasn't run yet in this unit test)
    expect(useStore.getState().terminal.tabs[0].panes["tab_test"]!.status).toBe("pending");
  });

  it("reconnects a specific tab by tabId (does not affect other tabs)", async () => {
    // Round-100: reconnect flips ONLY the targeted tab to pending.
    // Other tabs' status/sessionId stay untouched. closeShellSession
    // called for the targeted tab only.
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    useStore.setState({
      terminal: {
        tabs: [
          makeTab("tab_A", { sessionId: "s-A", title: "A", cwd: "/a", createdAt: 0 }),
          makeTab("tab_B", { sessionId: "s-B", title: "B", cwd: "/b", createdAt: 0 }),
        ],
        activeTabId: "tab_A",
      },
    } as any);

    await reconnectShell("tab_A");

    const tabs = useStore.getState().terminal.tabs;
    const tabA = tabs.find((t) => t.id === "tab_A")!;
    const tabB = tabs.find((t) => t.id === "tab_B")!;
    expect(tabA.panes["tab_A"]!.sessionId).toBe("");
    expect(tabA.panes["tab_A"]!.status).toBe("pending");
    // tab_B untouched
    expect(tabB.panes["tab_B"]!.sessionId).toBe("s-B");
    expect(tabB.panes["tab_B"]!.status).toBe("alive");
    expect(tauri.closeShellSession).toHaveBeenCalledWith("s-A");
    expect(tauri.closeShellSession).not.toHaveBeenCalledWith("s-B");
  });

  it("returns {ok:false, error:'no pane to reconnect'} when activeTabId is empty", async () => {
    // Boundary: no tabs at all + empty activeTabId. The early-return guard
    // prevents flipping anything.
    useStore.setState({
      terminal: { tabs: [], activeTabId: "" },
    } as any);

    const result = await reconnectShell();
    expect(result).toEqual({ ok: false, error: "no pane to reconnect" });
    expect(tauri.createShellSession).not.toHaveBeenCalled();
    expect(tauri.closeShellSession).not.toHaveBeenCalled();
  });

  it("returns {ok:false, error:'pane ... not found'} when paneId points to a missing pane", async () => {
    // Boundary: caller passed a paneId that doesn't exist in the store.
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("tab_A", { sessionId: "s-A", title: "A", cwd: "/a", createdAt: 0 }),
        ],
        activeTabId: "tab_A",
      },
    } as any);

    const result = await reconnectShell("nonexistent_tab");
    expect(result).toEqual({ ok: false, error: "pane nonexistent_tab not found" });
    expect(tauri.createShellSession).not.toHaveBeenCalled();
  });

  it("calls resetScrollbackState so a fresh static-history handoff runs on reconnect", async () => {
    // reconnect 必须作废旧会话的 ready/buffering/deferred-history 与 handoff
    // generation;新 PTY 落地后重新执行静态历史 → live 交接,旧 attempt
    // 不得写入或解锁新会话。building-block 断言见 terminalTabs.test.ts。
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);
    const terminalTabsModule = await import("../terminalTabs");
    const spy = vi.spyOn(terminalTabsModule, "resetScrollbackState");

    const result = await reconnectShell("tab_test");
    expect(result.ok).toBe(true);
    // R3-7: oldId 显式传给 resetScrollbackState (避免回查 store 的软 TOCTOU)
    expect(spy).toHaveBeenCalledWith("tab_test", "old-test");
  });

  it("round-126 review R2-B: drops the old session's OSC 7 scanner (no per-reconnect leak)", async () => {
    // R2-B: closeTab 在 closeShellSession 后 dropOsc7Scanner(注释明确
    // "free the per-session OSC 7 scanner so closed tabs don't pin
    // residual bytes in memory"),reconnect 路径之前漏了 —— 每次
    // reconnect 在 osc7ScannersBySessionId 里孤儿一个旧 sessionId 的
    // scanner(residual 最高 64KiB),unbounded。修: 对称 drop。
    //
    // Round-UX: reconnect routes the drop through `killSessionAndDropScanner`
    // (shared with closeTabCore, terminalTabs.ts). Spy that export — the
    // inner `dropOsc7Scanner` is a module-internal binding that other
    // modules reading as `import { dropOsc7Scanner }` would miss under
    // ES-module live binding semantics, so spying on the helper itself
    // is the stable entry point.
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);
    const terminalTabsModule = await import("../terminalTabs");
    const spy = vi.spyOn(terminalTabsModule, "killSessionAndDropScanner");

    const result = await reconnectShell("tab_test");
    expect(result.ok).toBe(true);
    expect(spy).toHaveBeenCalledWith("old-test");
  });

  it("round-126 review R4-C: reconnect on a pending tab early-returns and must NOT flip global shellAlive", async () => {
    // R4-C: R3-2 回退了 R2-F 的 pending early-return 守卫, 但回退后对
    // stuck-pending tab (D1 的 fit-bail 等 silent-bail 路径留下, 无
    // in-flight D1) 调 reconnectShell 会 setShellAlive(false), 而
    // pending→pending 不 retrigger D1 → 全局 shellAlive 永久卡 false
    // (Composer 发送禁用 / Chat 拒发 / overlay refocus 死 — 影响所有
    // tab, 不只是目标 tab), 直到 reload。修: 恢复 pending early-return,
    // 置于 setShellAlive(false) 之前。对 pending tab 而言 oldId 恒为 ''
    // (setTabSessionId 原子翻 sessionId+'alive', pending 恒配 ''),
    // 守卫本身不阻止任何 PTY 清理 — 它只是避免 shellAlive 泄漏。
    // stuck-pending 无法经 reconnect 恢复是 master 既有 UX (切 tab
    // 可恢复), 不在本 branch 范围。
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);
    useStore.setState({
      terminal: {
        tabs: [makeTab("tab_test", { sessionId: "", cwd: "", status: "pending", createdAt: 0 })],
        activeTabId: "tab_test",
      },
      shellAlive: true,
    } as any);

    const result = await reconnectShell("tab_test");
    expect(result.ok).toBe(true);
    // 关键: 全局 shellAlive 不被翻 false (泄漏锁)
    expect(useStore.getState().shellAlive).toBe(true);
    expect(tauri.closeShellSession).not.toHaveBeenCalled();
    const pane = useStore.getState().terminal.tabs[0].panes["tab_test"]!;
    expect(pane.sessionId).toBe("");
    expect(pane.status).toBe("pending");
  });

  it("round-126 review R2-C: preserves concurrent store mutations that land during closeShellSession", async () => {
    // R2-C: 之前 post-await 用 entry 时的 stale `state` 快照写回
    // setTerminalTabs —— close IPC 期间另一个 tab EOF→dead 的翻转会被
    // 覆盖回 "alive"(tab strip 显示活 tab 其实是死 PTY)。修:
    // post-await 重新 getState()。这里模拟 closeShellSession 期间
    // 另一个 tab 被 EOF handler 翻成 dead。
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("tab_test", { sessionId: "old-test", cwd: "", createdAt: 0 }),
          makeTab("tab_B", { sessionId: "s-B", title: "B", cwd: "", createdAt: 0 }),
        ],
        activeTabId: "tab_test",
      },
    } as any);
    vi.mocked(tauri.closeShellSession).mockImplementation(async () => {
      // close IPC 期间, 另一个 tab 的 PTY EOF → router 翻 dead
      const s = useStore.getState();
      s.setTerminalTabs(
        s.terminal.tabs.map((t) =>
          t.id === "tab_B"
            ? {
                ...t,
                panes: {
                  ...t.panes,
                  tab_B: { ...t.panes["tab_B"]!, status: "dead" as const },
                },
              }
            : t,
        ),
      );
    });

    const result = await reconnectShell("tab_test");
    expect(result.ok).toBe(true);
    const tabs = useStore.getState().terminal.tabs;
    // tab_test 正常翻 pending; tab_B 的 dead 不被 stale 快照复活
    expect(tabs.find((t) => t.id === "tab_test")?.panes["tab_test"]?.status).toBe("pending");
    expect(tabs.find((t) => t.id === "tab_B")?.panes["tab_B"]?.status).toBe("dead");
  });

  it("skips closeShellSession when old sessionId is null", async () => {
    // Boundary: targetTab.sessionId is null/undefined — the if(oldId)
    // guard short-circuits the close call (no point closing a missing
    // session). Still flips to pending so D1 creates the new PTY.
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);

    useStore.setState({
      terminal: {
        tabs: [makeTab("tab_test", {
          sessionId: null as unknown as string, // no old session to close
          cwd: "",
          createdAt: 0,
        })],
        activeTabId: "tab_test",
      },
    } as any);

    const result = await reconnectShell();
    expect(result).toEqual({ ok: true });
    expect(tauri.closeShellSession).not.toHaveBeenCalled();
    expect(useStore.getState().terminal.tabs[0].panes["tab_test"]!.status).toBe("pending");
  });

  it("2026-09-21 review F1:reconnect 是第四条实例死亡路径 —— 授权/注册表/队列条目按 dropPaneAgentMirrors 同套清理", async () => {
    // watcher 对 close_shell_session 走 tab-gone 分支刻意不发 agent_exited
    // (interaction_watch.rs 有测试锁死):reconnect 杀掉旧 PTY 后 agent
    // 进程死亡,但没有任何事件替它擦痕迹 —— 不清理的话:注册表幽灵
    // 卡片残留、stale 授权镜像残留、钉着该 pane 的 todoList 条目永远
    // 等不到时机(或拿到死实例 label 发询问)。
    vi.mocked(tauri.closeShellSession).mockResolvedValue(undefined);
    const { __grantForTests, __resetGrantsForTests, isGranted } = await import("../controlGrants");
    const {
      applyAgentStatusSnapshot, getRunningAgent, __resetRunningAgentsForTests,
    } = await import("../runningAgents");
    __resetGrantsForTests();
    __resetRunningAgentsForTests();
    useStore.setState({ todoList: [] });
    // pane 上:running 队列条目(钉 tab_test)+ 授权镜像 + 注册表条目。
    const id = (await useStore.getState().addAgentTodo({
      title: "在途", brief: "b", target: { agentId: "kimi-code", paneId: "tab_test" },
    }))!;
    await useStore.getState().markAgentTodoRunning(id, "tab_test");
    __grantForTests("tab_test", "kimi-code");
    applyAgentStatusSnapshot([{
      tab_id: "tab_test", agent_id: "kimi-code", display_name: "Kimi Code",
      state: "running", excerpt: "", options: [],
    }]);
    expect(isGranted("tab_test")).toBe(true);
    expect(getRunningAgent("tab_test")).toBeDefined();

    const result = await reconnectShell();
    expect(result.ok).toBe(true);
    expect(isGranted("tab_test")).toBe(false);
    expect(getRunningAgent("tab_test")).toBeUndefined();
    // running 归位(attempts+1)且实例指针清掉(unpin 不变量第四条出口)。
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending");
    expect(item.attempts).toBe(2);
    expect(item.target).toEqual({ agentId: "kimi-code" });
    // 绑定(agentTarget)保留:reconnect 后用户多半在同 pane 重启同一 agent。
    __resetGrantsForTests();
    __resetRunningAgentsForTests();
    useStore.setState({ todoList: [] });
  });
});
