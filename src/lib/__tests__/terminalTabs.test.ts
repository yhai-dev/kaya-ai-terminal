// Pure logic tests for tab state mutations — no React hooks needed.
// Tests the store mutations that useTerminalTabs drives.
import { describe, it, expect, vi, beforeEach, afterEach, type Mock } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { useStore, findPaneById } from "../store";
import { leafIds } from "../paneLayout";
import * as tauriModule from "../tauri";
import * as analyticsModule from "../analytics";
import * as usageUploadModule from "../usageUpload";
import { toast } from "../toast";
import { __resetShellOutputListenerForTests } from "../tauri";
import {
  getCurrentConfirm,
  resolveConfirm,
  __resetConfirmDialogForTests,
} from "../confirmDialog";
import {
  prewarmPendingTabs,
  registerTabD1,
  unregisterTabD1,
  recordFittedPtySize,
  getLastFittedPtySize,
  __resetPrewarmForTests,
  __resetPendingOutputForTests,
  __flushPendingOutputForTests,
  PARSER_ACK_FRAME_LIMIT,
  PARSER_ACK_STRUCTURAL_CODES,
} from "../terminalTabs";
import {
  __resetGrantsForTests,
  handleControlGrantRequest,
  isGranted,
  respondGrantRequest,
} from "../controlGrants";
import {
  __resetInteractionsForTests,
  handleInteractionEvent,
  isInteractionWaiting,
} from "../interactionNotices";


// ─── Test helpers ─────────────────────────────────────────────────────────────

// Round-105: payloads in production carry raw PTY bytes. The existing
// tests are written against the pre-r105 string-shaped payload, so
// convert string test data to bytes here and use a Uint8Array-typed
// writes array. This keeps the existing assertions readable while
// matching the new wire shape.
//
// M-perf-1(v2.1.10): wire 形态从 JSON 数字数组改为 base64 字符串,
// utf8 helper 同步产出 base64(测试数据很小,逐字节拼 binary string
// 即可,生产热路径的分块考量见 terminalTabs.ts::toUint8Array)。
const utf8 = (s: string): string => {
  const bytes = new TextEncoder().encode(s);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
};
// Static history chunks use bytes directly, separate from base64 live wire payloads.
const utf8Bytes = (s: string): Uint8Array => new TextEncoder().encode(s);
// Round-105: payload.data 经路由层 toUint8Array 解码后 writer 收到的
// 是 Uint8Array。M-perf-1(v2.1.10):wire 形态是 base64 字符串,断言里
// 的 `["..."].map(utf8).map(dec)` 依赖 utf8→dec 往返恒等,所以 dec 也
// 接受 base64 字符串(路由前的 wire 形态)。
const dec = (b: string | number[] | Uint8Array): string =>
  new TextDecoder("utf-8").decode(
    typeof b === "string"
      ? Uint8Array.from(atob(b), (c) => c.charCodeAt(0))
      : b instanceof Uint8Array
        ? b
        : new Uint8Array(b),
  );

/**
 * Seed the store with a given tab list and active tab id.
 *
 * v31: 入参保留旧的扁平 shape(id/sessionId/title/cwd/...),helper 内部
 * 转成 TerminalTab 新 shape —— **paneId === tabId**(与 v30→v31 迁移
 * 产物一致)。这样既有用例的 writer 注册 key / IPC 断言 id 全部不变;
 * 「tab.id ≠ pane.id」的 pane 路由契约由末尾专门的用例 +
 * terminalTabs.xterm.test.tsx(tabId 加前缀)锁定。
 */
function seedTabs(
  tabs: Array<{
    id: string;
    sessionId: string;
    title: string;
    cwd: string;
    hasForeground: boolean;
    status: "alive" | "dead" | "pending";
    createdAt: number;
  }>,
  activeTabId: string,
) {
  useStore.setState({
    terminal: {
      tabs: tabs.map((t) => ({
        id: t.id,
        layout: { kind: "leaf" as const, paneId: t.id },
        panes: {
          [t.id]: {
            id: t.id,
            sessionId: t.sessionId,
            title: t.title,
            cwd: t.cwd,
            hasForeground: t.hasForeground,
            status: t.status,
            createdAt: t.createdAt,
          },
        },
        activePaneId: t.id,
        createdAt: t.createdAt,
      })),
      activeTabId,
    },
    setTerminalTabs: (t) =>
      useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: t } })),
    setActiveTabId: (id) =>
      useStore.setState((s) => ({ terminal: { ...s.terminal, activeTabId: id } })),
    setShellAlive: () => {}, // stub
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
  });
}

/** v31: 读 tab 的 active pane 字段的便捷访问器(断言用)。 */
function activePaneOf(tab: {
  panes: Record<string, { id: string; sessionId: string; title: string; cwd: string; hasForeground: boolean; status: "alive" | "dead" | "pending"; createdAt: number }>;
  activePaneId: string;
}) {
  return tab.panes[tab.activePaneId]!;
}

/**
 * Round-UX helper: tests that drive the EOF → `closeTabCore`
 * fallback path (or the hook-driven path that itself mirrors
 * closeTabCore's IPCs) all need the same four side-effects
 * stubbed. Centralize so a future change to closeTabCore's IPC
 * surface updates one place.
 */
function mockCloseTabCoreIPC(): {
  appendHistory: Mock;
  deleteHistory: Mock;
  deleteScrollback: Mock;
  closeShellSession: Mock;
} {
  return {
    appendHistory: vi
      .spyOn(tauriModule, "appendTabHistoryToGlobal")
      .mockResolvedValue(),
    deleteHistory: vi.spyOn(tauriModule, "deleteHistory").mockResolvedValue(),
    deleteScrollback: vi
      .spyOn(tauriModule, "deleteScrollback")
      .mockResolvedValue(),
    closeShellSession: vi
      .spyOn(tauriModule, "closeShellSession")
      .mockResolvedValue(),
  };
}

/**
 * Round-UX helper: `seedTabs` installs a no-op `setShellAlive`
 * stub; closeTabCore's last-remaining-tab branch (and the
 * registered-hook path's fake close) rely on the real setter.
 * This installs the real action in one line.
 */
function installRealShellAliveSetter(): void {
  useStore.setState({
    shellAlive: true,
    setShellAlive: (v: boolean) => useStore.setState({ shellAlive: v }),
  } as any);
}

describe("terminalTabs pure logic", () => {
  beforeEach(() => {
    seedTabs([], "");
    // round-139: clear the output-coalescing window state between tests —
    // pending trailing-edge timers / the lastFlushAt clock are module
    // state and would otherwise leak into the next test (queued chunks
    // flushing into a fresh writer, or a test's first chunk being
    // coalesced instead of written immediately).
    __resetPendingOutputForTests();
  });

  // ── reorderTabs ─────────────────────────────────────────────────────────────

  describe("reorderTabs", () => {
    it("reorderTabs(0, 2) swaps positions", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
          { id: "t3", sessionId: "s3", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
        ],
        "t1",
      );
      const reorderTabs = (from: number, to: number) => {
        const { tabs } = useStore.getState().terminal;
        const next = Array.from(tabs);
        const [moved] = next.splice(from, 1);
        next.splice(to, 0, moved);
        useStore.getState().setTerminalTabs(next);
      };
      reorderTabs(0, 2);
      const titles = useStore.getState().terminal.tabs.map((t) => activePaneOf(t).title);
      expect(titles).toEqual(["B", "C", "A"]);
    });

    it("reorderTabs(1, 0) moves tab forward", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "t2",
      );
      const reorderTabs = (from: number, to: number) => {
        const { tabs } = useStore.getState().terminal;
        const next = Array.from(tabs);
        const [moved] = next.splice(from, 1);
        next.splice(to, 0, moved);
        useStore.getState().setTerminalTabs(next);
      };
      reorderTabs(1, 0);
      const titles = useStore.getState().terminal.tabs.map((t) => activePaneOf(t).title);
      expect(titles).toEqual(["B", "A"]);
    });
  });

  // ── closeTab neighbor selection ───────────────────────────────────────────────

  describe("closeTab neighbor selection", () => {
    it("closing active middle tab switches to right neighbor", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
          { id: "t3", sessionId: "s3", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
        ],
        "t2",
      );
      const closeTab = (id: string) => {
        const { tabs, activeTabId } = useStore.getState().terminal;
        const remaining = tabs.filter((t) => t.id !== id);
        if (activeTabId === id) {
          const idx = tabs.findIndex((t) => t.id === id);
          const neighbor = remaining[idx] ?? remaining[idx - 1] ?? null;
          useStore.getState().setActiveTabId(neighbor?.id ?? "");
        }
        useStore.getState().setTerminalTabs(remaining);
      };
      closeTab("t2");
      expect(useStore.getState().terminal.activeTabId).toBe("t3"); // right neighbor
    });

    it("closing active rightmost tab switches to left neighbor", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "t2",
      );
      const closeTab = (id: string) => {
        const { tabs, activeTabId } = useStore.getState().terminal;
        const remaining = tabs.filter((t) => t.id !== id);
        if (activeTabId === id) {
          const idx = tabs.findIndex((t) => t.id === id);
          const neighbor = remaining[idx] ?? remaining[idx - 1] ?? null;
          useStore.getState().setActiveTabId(neighbor?.id ?? "");
        }
        useStore.getState().setTerminalTabs(remaining);
      };
      closeTab("t2");
      expect(useStore.getState().terminal.activeTabId).toBe("t1"); // left neighbor
    });

    it("closing only tab clears activeTabId", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        ],
        "t1",
      );
      const closeTab = (id: string) => {
        const { tabs, activeTabId } = useStore.getState().terminal;
        const remaining = tabs.filter((t) => t.id !== id);
        if (activeTabId === id) {
          const idx = tabs.findIndex((t) => t.id === id);
          const neighbor = remaining[idx] ?? remaining[idx - 1] ?? null;
          useStore.getState().setActiveTabId(neighbor?.id ?? "");
        }
        useStore.getState().setTerminalTabs(remaining);
      };
      closeTab("t1");
      expect(useStore.getState().terminal.activeTabId).toBe("");
    });

    it("closing non-active tab does not change activeTabId", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "t1",
      );
      const closeTab = (id: string) => {
        const { tabs, activeTabId } = useStore.getState().terminal;
        const remaining = tabs.filter((t) => t.id !== id);
        if (activeTabId === id) {
          const idx = tabs.findIndex((t) => t.id === id);
          const neighbor = remaining[idx] ?? remaining[idx - 1] ?? null;
          useStore.getState().setActiveTabId(neighbor?.id ?? "");
        }
        useStore.getState().setTerminalTabs(remaining);
      };
      closeTab("t2");
      expect(useStore.getState().terminal.activeTabId).toBe("t1"); // unchanged
    });

    // 2026-08-18 review 缺陷 #4:绑定 pane 关闭后 agentTarget 不清,chat
    // 头部残留「已绑定」,直到下次转发被 Rust fail-closed 拒绝才清。
    // 契约:被绑定的 tab 从 store 移除时(closeTabCore / closePaneCore
    // 的树删空分支共用 removeTabAndRefocusNeighbor),agentTarget 清空。
    it("closing the bound tab clears agentTarget", async () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: true, status: "alive", createdAt: 1 },
        ],
        "t1",
      );
      useStore.setState({
        agentTarget: { tabId: "t1", agentId: "agent-kimi", displayName: "kimi", label: "A" },
        pendingAgentTargetNote: "残留",
      });
      const { closeTabCore } = await import("../terminalTabs");
      mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      await closeTabCore("t1");

      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    });

    it("closing an unbound tab keeps agentTarget (反例)", async () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: true, status: "alive", createdAt: 2 },
        ],
        "t1",
      );
      useStore.setState({
        agentTarget: { tabId: "t2", agentId: "agent-kimi", displayName: "kimi", label: "B" },
      });
      const { closeTabCore } = await import("../terminalTabs");
      mockCloseTabCoreIPC();

      await closeTabCore("t1");

      expect(useStore.getState().agentTarget).toEqual({
        tabId: "t2",
        agentId: "agent-kimi",
        displayName: "kimi",
        label: "B",
      });
    });
  });

  // ── pane-scoped agent state cleanup(2026-08-20 tab/pane 失配修复)────────────
  //
  // v31 起 paneId ≠ tabId,而授权/交互等待/agent 绑定的 key 都是 paneId
  // (Rust wire 的 tab_id 实为 paneId)。closePaneCore / closeTabCore 的
  // 清理必须按 paneId 逐一清,否则关 pane 后授权镜像、未决授权卡、
  // waiting 角标、agentTarget 全部残留成僵尸态。
  describe("pane-scoped agent state cleanup (paneId ≠ tabId)", () => {
    /** v31 split shape:tab t1 含 p1/p2 两个 pane,paneId ≠ tabId。 */
    function seedSplitTab(): void {
      useStore.setState({
        terminal: {
          tabs: [
            {
              id: "t1",
              layout: {
                kind: "split" as const,
                id: "sp1",
                dir: "row" as const,
                ratio: 0.5,
                first: { kind: "leaf" as const, paneId: "p1" },
                second: { kind: "leaf" as const, paneId: "p2" },
              },
              panes: {
                p1: {
                  id: "p1",
                  sessionId: "s1",
                  title: "shell",
                  cwd: "~",
                  hasForeground: false,
                  status: "alive" as const,
                  createdAt: 1,
                },
                p2: {
                  id: "p2",
                  sessionId: "s2",
                  title: "build",
                  cwd: "~",
                  hasForeground: false,
                  status: "alive" as const,
                  createdAt: 2,
                },
              },
              activePaneId: "p1",
              createdAt: 1,
            },
          ],
          activeTabId: "t1",
        },
        setTerminalTabs: (t) =>
          useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: t } })),
        setActiveTabId: (id) =>
          useStore.setState((s) => ({
            terminal: { ...s.terminal, activeTabId: id },
          })),
        setShellAlive: () => {},
        // 拦 respondGrantRequest 的自动 host 回合(动态 import ../llm)。
        shellAlive: false,
        messages: [],
        agentTarget: null,
        pendingAgentTargetNote: null,
        shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      });
    }

    /** 在指定 pane 上落定一条授权(请求卡片 + 允许)。按 paneId 找卡片
     *  —— 前一张授权卡仍留在消息流里(find 首卡会串 pane)。 */
    async function grantPane(paneId: string): Promise<void> {
      await handleControlGrantRequest({
        tab_id: paneId,
        agent_id: "claude-code",
        pid: 1,
      });
      const card = useStore
        .getState()
        .messages.find((m) => m.grantRequest?.tab_id === paneId);
      await respondGrantRequest(card!.id, true);
    }

    beforeEach(() => {
      __resetGrantsForTests();
      __resetInteractionsForTests();
      vi.spyOn(tauriModule, "controlGrantRespond").mockResolvedValue(undefined);
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    it("closePaneCore 清掉被关 pane 的授权镜像", async () => {
      seedSplitTab();
      await grantPane("p1");
      await grantPane("p2");
      expect(isGranted("p1")).toBe(true);
      expect(isGranted("p2")).toBe(true);

      mockCloseTabCoreIPC();
      const { closePaneCore } = await import("../terminalTabs");
      await closePaneCore("p2");

      expect(isGranted("p2")).toBe(false);
      // 粒度:树非空分支只清被关 pane,存活 pane 的授权不得误伤
      // (review:防止「清理全部」式回归)。
      expect(isGranted("p1")).toBe(true);
    });

    it("closePaneCore 清掉被关 pane 的未决授权请求(messages 重置不复活僵尸卡)", async () => {
      seedSplitTab();
      await handleControlGrantRequest({
        tab_id: "p2",
        agent_id: "kimi-code",
        pid: 9200,
      });

      mockCloseTabCoreIPC();
      const { closePaneCore } = await import("../terminalTabs");
      await closePaneCore("p2");

      // 未决请求若未随 pane 清掉,孤儿对账会在 messages 重置时补一张
      // 指向死 pane 的卡(controlGrants.test.ts 的同型契约)。
      useStore.getState().startNewChatSession();
      expect(
        useStore.getState().messages.filter((m) => m.grantRequest),
      ).toHaveLength(0);
    });

    it("closePaneCore 清掉被关 pane 的 waiting 角标镜像", async () => {
      seedSplitTab();
      handleInteractionEvent({
        kind: "waiting",
        tab_id: "p2",
        agent_id: "claude-code",
        excerpt: "Allow editing file src/main.ts?",
      });
      expect(isInteractionWaiting("p2")).toBe(true);

      mockCloseTabCoreIPC();
      const { closePaneCore } = await import("../terminalTabs");
      await closePaneCore("p2");

      expect(isInteractionWaiting("p2")).toBe(false);
    });

    it("closePaneCore 关掉被绑定的 pane 清 agentTarget(树非空分支)", async () => {
      seedSplitTab();
      useStore.setState({
        agentTarget: {
          tabId: "p2",
          agentId: "agent-kimi",
          displayName: "kimi",
          label: "build",
        },
        pendingAgentTargetNote: "残留",
      });

      mockCloseTabCoreIPC();
      const { closePaneCore } = await import("../terminalTabs");
      await closePaneCore("p2");

      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    });

    it("closePaneCore 关掉被钉的 pane:running 队列条目归位 + 清实例指针(2026-09-21 死 pane 修复)", async () => {
      seedSplitTab();
      useStore.setState({ todoList: [] });
      // p2 上钉一条 running 条目(经 markAgentTodoRunning 落定,attempts 1);
      // p1 上钉一条 pending 条目(存活 pane,不得误伤)。
      const running = (await useStore.getState().addAgentTodo({
        title: "在途", brief: "b", target: { agentId: "kimi-code", paneId: "p2" },
      }))!;
      await useStore.getState().markAgentTodoRunning(running, "p2");
      const survivor = (await useStore.getState().addAgentTodo({
        title: "别 pane", brief: "b", target: { agentId: "kimi-code", paneId: "p1" },
      }))!;

      mockCloseTabCoreIPC();
      const { closePaneCore } = await import("../terminalTabs");
      await closePaneCore("p2");

      const q = useStore.getState().todoList;
      // watcher 对 tab-gone 不发 agent_exited —— 关 pane 必须走同一出口:
      // running → pending(attempts+1)且实例指针清掉,否则条目永远等不到
      // 时机、派发会写死 pane。
      expect(q.find((t) => t.id === running)!).toMatchObject({ state: "pending", attempts: 2 });
      expect(q.find((t) => t.id === running)!.target).toEqual({ agentId: "kimi-code" });
      expect(q.find((t) => t.id === survivor)!.target).toEqual({ agentId: "kimi-code", paneId: "p1" });
      useStore.setState({ todoList: [] });
    });

    it("closeTabCore 清掉 split tab 所有 pane 的授权与绑定(paneId ≠ tabId)", async () => {
      seedSplitTab();
      await grantPane("p2");
      useStore.setState({
        agentTarget: {
          tabId: "p2",
          agentId: "agent-kimi",
          displayName: "kimi",
          label: "build",
        },
      });

      mockCloseTabCoreIPC();
      installRealShellAliveSetter();
      const { closeTabCore } = await import("../terminalTabs");
      await closeTabCore("t1");

      // 修复前清理按 tab.id("t1")执行,grants/绑定按 paneId("p2")
      // 存储 → 全部落空残留。
      expect(isGranted("p2")).toBe(false);
      expect(useStore.getState().agentTarget).toBeNull();
    });
  });

  // ── hasForeground from OSC title ─────────────────────────────────────────────
  describe("hasForeground from OSC title", () => {
    const updateHasForeground = (tabId: string, title: string) => {
      useStore.getState().setTerminalTabs(
        useStore.getState().terminal.tabs.map((t) =>
          t.id === tabId
            ? {
                ...t,
                panes: {
                  ...t.panes,
                  [t.activePaneId]: {
                    ...t.panes[t.activePaneId]!,
                    hasForeground: title !== "zsh" && title !== "",
                  },
                },
              }
            : t,
        ),
      );
    };

    it('title "npm run dev" sets hasForeground=true', () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "shell", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      updateHasForeground("t1", "npm run dev");
      expect(activePaneOf(useStore.getState().terminal.tabs[0]).hasForeground).toBe(true);
    });

    it('title "zsh" resets hasForeground=false', () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "npm run dev", cwd: "~", hasForeground: true, status: "alive", createdAt: 1 }],
        "t1",
      );
      updateHasForeground("t1", "zsh");
      expect(activePaneOf(useStore.getState().terminal.tabs[0]).hasForeground).toBe(false);
    });

    it('title "" (empty) resets hasForeground=false', () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "npm run dev", cwd: "~", hasForeground: true, status: "alive", createdAt: 1 }],
        "t1",
      );
      updateHasForeground("t1", "");
      expect(activePaneOf(useStore.getState().terminal.tabs[0]).hasForeground).toBe(false);
    });
  });

  // ── Hotkey dispatch ───────────────────────────────────────────────────────────

  describe("hotkey dispatch", () => {
    const dispatchTabHotkey = (key: string) => {
      const { tabs } = useStore.getState().terminal;
      const num = parseInt(key, 10);
      if (num >= 1 && num <= 9) {
        const idx = num - 1;
        if (idx < tabs.length) {
          useStore.getState().setActiveTabId(tabs[idx].id);
        }
        // else: no-op (e.g. ⌘9 with 3 tabs)
      }
    };

    const cyclePrev = () => {
      const { tabs, activeTabId } = useStore.getState().terminal;
      const idx = tabs.findIndex((t) => t.id === activeTabId);
      const prev = (idx - 1 + tabs.length) % tabs.length;
      useStore.getState().setActiveTabId(tabs[prev].id);
    };

    const cycleNext = () => {
      const { tabs, activeTabId } = useStore.getState().terminal;
      const idx = tabs.findIndex((t) => t.id === activeTabId);
      const next = (idx + 1) % tabs.length;
      useStore.getState().setActiveTabId(tabs[next].id);
    };

    it("⌘9 with 3 tabs is no-op", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
          { id: "t3", sessionId: "s3", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
        ],
        "t1",
      );
      dispatchTabHotkey("9");
      expect(useStore.getState().terminal.activeTabId).toBe("t1"); // unchanged
    });

    it("⌘1 selects tab at index 0", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "t2",
      );
      dispatchTabHotkey("1");
      expect(useStore.getState().terminal.activeTabId).toBe("t1");
    });

    it("⌘⇧[ cycles left with wrap (t1 → t3)", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
          { id: "t3", sessionId: "s3", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
        ],
        "t1",
      );
      cyclePrev(); // t1 → t3 (wrap)
      expect(useStore.getState().terminal.activeTabId).toBe("t3");
    });

    it("⌘⇧[ cycles left from t2 → t1", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "t2",
      );
      cyclePrev(); // t2 → t1
      expect(useStore.getState().terminal.activeTabId).toBe("t1");
    });

    it("⌘⇧] cycles right with wrap (t3 → t1)", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
          { id: "t3", sessionId: "s3", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
        ],
        "t3",
      );
      cycleNext(); // t3 → t1 (wrap)
      expect(useStore.getState().terminal.activeTabId).toBe("t1");
    });

    it("⌘⇧] cycles right from t1 → t2", () => {
      seedTabs(
        [
          { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "t1",
      );
      cycleNext(); // t1 → t2
      expect(useStore.getState().terminal.activeTabId).toBe("t2");
    });
  });

  // ── setActiveXtermRef ───────────────────────────────────────────────────────

  describe("setActiveXtermRef", () => {
    it("registers and unregisters xterm write functions", async () => {
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });
      setActiveXtermRef("t1", null); // unregister
      expect(writes).toHaveLength(0);
    });
  });

  // ── shell:output routing (round-75 follow-up: scrollback preservation) ─────
  //
  // Before this fix, installShellOutputRouter dropped chunks for the
  // *inactive* tab (only active tab's xterm received writes).  Result: when
  // user switched tabs, the inactive tab's xterm contained a stale buffer —
  // and because the v22 architecture mounted a fresh <Terminal> for the
  // just-activated tab, that fresh xterm had nothing in it at all.
  //
  // The fix: every shell:output chunk is delivered to the xterm that owns
  // the matching session_id, regardless of whether that tab is currently
  // active.  Combined with the "mount N terminals at boot, hide inactive via
  // display:none" App.tsx change (round-76), each xterm keeps its scrollback
  // live at all times so a tab switch shows the up-to-date buffer instead of
  // a freshly mounted empty pane.

  describe("shell:output routing — writes to inactive tabs", () => {
    let capturedHandler:
      | ((p: tauriModule.ShellOutputPayload) => void)
      | null = null;

    async function installCaptureMock() {
      // Reset BOTH the tauri.ts onShellOutput listener cache AND the
      // terminalTabs router singleton guard, so installShellOutputRouter
      // re-runs and re-binds through our spy.
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    }

    beforeEach(async () => {
      capturedHandler = null;
      await installCaptureMock();
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    it("routes an AGY feature reply only to the original live PTY", () => {
      const pane = { id: "agy-pane", title: "AGY", cwd: "/", hasForeground: true, status: "alive" as const, createdAt: 1 };
      const write = vi.spyOn(tauriModule, "writeTerminalReply").mockResolvedValue();
      const payload = {
        session_id: "original-pty",
        kind: "agy_query",
        data: "",
        agy_query: { generation: "42:1", query_id: "1" },
      };
      seedTabs([{ ...pane, sessionId: "original-pty" }], pane.id);
      capturedHandler!(payload);
      seedTabs([{ ...pane, sessionId: "replacement-pty" }], pane.id);
      capturedHandler!(payload);
      capturedHandler!({ ...payload, session_id: "replacement-pty", seq: "1" });
      expect(write).toHaveBeenCalledExactlyOnceWith("original-pty", "\x1b]7501;?\x1b\\", payload.agy_query);
    });

    it("writes chunks to inactive tab's xterm (scrollback stays live)", async () => {
      // 2 tabs: t1 active, t2 inactive.  Each has a registered writer.
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
          {
            id: "t2",
            sessionId: "s2",
            title: "B",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 2,
          },
        ],
        "t1", // active is t1
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writesT1: Uint8Array[] = [];
      const writesT2: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writesT1.push(d) });
      setActiveXtermRef("t2", { write: (d) => writesT2.push(d) });
      expect(capturedHandler).not.toBeNull();

      // Drive a chunk for the inactive tab t2.  Active tab t1's xterm must
      // NOT receive it; t2's xterm MUST receive it so its scrollback stays
      // live while the user is looking at t1.
      capturedHandler!({
        session_id: "s2",
        kind: "stdout",
        data: utf8("hello from t2\r\n"),
      });
      __flushPendingOutputForTests(); // round-139: trailing 合帧,断言前同步 flush
      expect(writesT1.map(dec)).toEqual([].map(utf8).map(dec));
      expect(writesT2.map(dec)).toEqual(["hello from t2\r\n"].map(utf8).map(dec));
    });

    it("review round-1/2: unregister flushes queued chunks to the old writer before delete", async () => {
      // 合帧队列(rAF 未触发)里有 chunk 时注销 writer:必须同步 flush
      // 给旧 writer —— pre-fix 会退回 scrollbackBuffer,排在更晚到达的
      // no-writer-fallback chunk 后面,输出乱序。
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("queued\r\n"),
      });
      // 不调 __flushPendingOutputForTests —— chunk 还在 rAF 队列里。
      setActiveXtermRef("t1", null);
      expect(writes.map(dec)).toEqual(["queued\r\n"]);
    });

    it("review round-2: disposed xterm — unregister flush falls back, never writes dead xterm", async () => {
      // tab 关闭的 unmount 路径:creation effect cleanup 先 dispose
      // xterm 并 markXtermDisposed,registration cleanup 后跑
      // setActiveXtermRef(null) —— flush 必须走 scrollbackBuffer
      // fallback,不能写死 xterm(WriteBuffer 的 setTimeout 会在死
      // core 上跑)。
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef, markXtermDisposed } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("queued\r\n"),
      });
      markXtermDisposed("t1"); // Terminal.tsx dispose 前打标记
      setActiveXtermRef("t1", null);
      expect(writes).toHaveLength(0); // 死 xterm 零写入
    });

    it("writes chunks to active tab's xterm (existing behavior preserved)", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
          {
            id: "t2",
            sessionId: "s2",
            title: "B",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 2,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writesT1: Uint8Array[] = [];
      const writesT2: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writesT1.push(d) });
      setActiveXtermRef("t2", { write: (d) => writesT2.push(d) });

      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("active output\r\n"),
      });
      __flushPendingOutputForTests(); // round-139: trailing 合帧,断言前同步 flush
      expect(writesT1.map(dec)).toEqual(["active output\r\n"].map(utf8).map(dec));
      expect(writesT2.map(dec)).toEqual([].map(utf8).map(dec));
    });

    it("writes do not bleed across tabs (chunks go to their owning session)", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
          {
            id: "t2",
            sessionId: "s2",
            title: "B",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 2,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writesT1: Uint8Array[] = [];
      const writesT2: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writesT1.push(d) });
      setActiveXtermRef("t2", { write: (d) => writesT2.push(d) });

      // Interleave chunks for both tabs in a single session — each goes
      // only to its owning tab.  This is the cross-talk guard for the new
      // "write to all tabs" routing: every xterm still sees only its own
      // session's bytes.
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("for t1\r\n"),
      });
      capturedHandler!({
        session_id: "s2",
        kind: "stdout",
        data: utf8("for t2\r\n"),
      });
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("more for t1\r\n"),
      });
      // round-139: chunks to t1 land in the 8ms coalescing window —
      // flush synchronously before asserting. 纯 trailing 合帧下两个
      // chunk 合并成一次 write(字节序不变,write 次数变化是合帧的本意)。
      __flushPendingOutputForTests();
      expect(writesT1.map(dec)).toEqual(["for t1\r\nmore for t1\r\n"].map(utf8).map(dec));
      expect(writesT2.map(dec)).toEqual(["for t2\r\n"].map(utf8).map(dec));
    });

    it("drops chunks for unknown session_ids without throwing", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writesT1: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writesT1.push(d) });

      // A chunk for a session that no longer exists (e.g. a closing tab's
      // leftover bytes) must NOT throw and must NOT bleed into the surviving
      // tab.
      expect(() =>
        capturedHandler!({
          session_id: "orphaned_session",
          kind: "stdout",
          data: utf8("leaked bytes\r\n"),
        }),
      ).not.toThrow();
      expect(writesT1.map(dec)).toEqual([].map(utf8).map(dec));
    });

    it("EOF on the active tab with NO closeOnEofHook falls back to closeTabCore (race-window safe)", async () => {
      // Round-UX race-window contract: when `useTerminalTabs` hasn't
      // mounted yet (very early boot / hot-reload tear-down / unmount
      // race), the router can't ask the user to confirm (no UI
      // affordance yet) so it drives `closeTabCore` directly. The
      // tab is removed, history is merged, scrollback deleted — same
      // side-effects as ⌘W minus the modal. This avoids the pre-UX
      // dead-flip that left the composer gated on a dead tab.
      //
      // v33 review fix: 用两个 tab —— 单 tab(最后一个 pane)的 fallback
      // 现在翻 dead 保留 tab(见下一个用例),这里锁定的是「非最后 tab
      // 的 fallback 仍走 closePaneCore 完整清理」(单 pane 树删空,语义
      // 等价于旧 closeTabCore 路径)。
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: true,
            status: "alive" as const,
            createdAt: 1,
          },
          {
            id: "t2",
            sessionId: "s2",
            title: "B",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 2,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writesT1: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writesT1.push(d) });
      setActiveXtermRef("t2", { write: () => {} });

      // Mock all the side-effects closeTabCore triggers so we can
      // assert the close path ran without a real PTY / history /
      // scrollback round-trip.
      const { closeShellSession: closeShellMock, appendHistory: appendHistoryMock, deleteScrollback: deleteScrollbackMock, deleteHistory: deleteHistoryMock } = mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      // No setCloseOnEofHook() call — slot stays null.
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      // closeTabCore has multiple awaits — flush microtasks.
      await new Promise((r) => setTimeout(r, 0));

      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.find((t) => t.id === "t1")).toBeUndefined();
      expect(tabs.map((t) => t.id)).toEqual(["t2"]);
      expect(useStore.getState().shellAlive).toBe(true); // t2 还活着
      expect(closeShellMock).toHaveBeenCalledWith("s1");
      expect(appendHistoryMock).toHaveBeenCalledWith("t1");
      expect(deleteScrollbackMock).toHaveBeenCalledWith("t1");
      expect(deleteHistoryMock).toHaveBeenCalledWith("t1");
      // EOF must NOT deliver anything to the xterm writer
      expect(writesT1.map(dec)).toEqual([].map(utf8).map(dec));
    });

    it("EOF fallback (NO hook) on the LAST pane of the LAST tab → 翻 dead 保留 tab,不删成零 tab(v33 review)", async () => {
      // v33 review fix (Important): boot-race fallback(hook 未注册)也不
      // 允许产生零 tab 僵尸窗口(黑屏 + shellAlive=false + Settings 重连
      // 必然 "no pane to reconnect")。最后一个 pane EOF → 翻 dead 保留
      // tab(TabStrip 显示 dead、Settings 重连可用),不走 closePaneCore
      // (不 merge/delete 历史 —— 之后用户正常关 tab 时 cleanup 补 merge)。
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });

      const { closeShellSession: closeShellMock, appendHistory: appendHistoryMock } = mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      // No setCloseOnEofHook() call — slot stays null (boot-race fallback).
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));

      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.length).toBe(1); // tab 保留
      expect(activePaneOf(tabs[0]!).status).toBe("dead");
      expect(activePaneOf(tabs[0]!).sessionId).toBe("");
      expect(useStore.getState().shellAlive).toBe(false);
      // 没走 closePaneCore:无 merge/delete 副作用;但 Task 3(mem-leak 修复)
      // 起 fallback 会按进入时按值捕获的旧 sessionId 异步补关一次 —— 旧实现
      // 翻 dead 时同步清 sessionId,旧 session 永远没人 close,Rust 注册表
      // 条目失去前端身份。历史 merge 语义不变(仍跳过)。
      expect(closeShellMock).toHaveBeenCalledTimes(1);
      expect(closeShellMock).toHaveBeenCalledWith("s1");
      expect(appendHistoryMock).not.toHaveBeenCalled();
    });

    it("EOF on an inactive tab with NO closeOnEofHook falls back to closeTabCore (other tabs untouched)", async () => {
      // t2 (inactive) dying in the race window → closeTabCore runs;
      // t1 (active, alive) is untouched. The store's shellAlive
      // stays true because t1's PTY is healthy.
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
          {
            id: "t2",
            sessionId: "s2",
            title: "B",
            cwd: "~",
            hasForeground: true,
            status: "alive" as const,
            createdAt: 2,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });
      setActiveXtermRef("t2", { write: () => {} });

      mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      capturedHandler!({ session_id: "s2", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));

      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.find((t) => t.id === "t2")).toBeUndefined();
      expect(activePaneOf(tabs.find((t) => t.id === "t1")!).status).toBe("alive");
      expect(useStore.getState().shellAlive).toBe(true);
    });

    it("EOF with registered closeOnEofHook defers to the hook (no fallback)", async () => {
      // Round-UX contract: when useTerminalTabs is mounted (the
      // module-level closeOnEofHook slot is populated), EOF defers
      // to the hook instead of running the race-window
      // closeTabCore fallback. The hook is what drives
      // `confirmCloseTab + closeTab` — same as ⌘W / ×. The router
      // itself does NOT call closeShellSession /
      // setShellAlive / setTerminalTabs on this branch anymore —
      // the hook (or the real `useTerminalTabs().closeTab`) owns
      // those side effects.
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "build",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef, setCloseOnEofHook } = await import(
        "../terminalTabs"
      );
      setActiveXtermRef("t1", { write: () => {} });

      const { closeShellSession: closeShellMock } = mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      // Simulate useTerminalTabs mounting: register a hook that
      // mirrors the minimum side-effects we want the real
      // `confirmCloseTab + closeTab` chain to drive. Verifying here
      // that the router defers — the real confirm/close contract is
      // already locked by TabStrip + useTerminalTabs tests.
      const fakeHook = vi.fn((paneId: string) => {
        const found = findPaneById(useStore.getState().terminal.tabs, paneId);
        if (!found) return;
        closeShellMock(found.pane.sessionId);
        useStore.getState().setTerminalTabs(
          useStore.getState().terminal.tabs.filter((t) => t.id !== found.tab.id),
        );
        useStore.getState().setShellAlive(false);
      });
      setCloseOnEofHook(fakeHook);

      try {
        capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });

        expect(fakeHook).toHaveBeenCalledWith("t1");
        const tabs = useStore.getState().terminal.tabs;
        expect(tabs.find((t) => t.id === "t1")).toBeUndefined();
        expect(useStore.getState().shellAlive).toBe(false);
        expect(closeShellMock).toHaveBeenCalledWith("s1");
      } finally {
        setCloseOnEofHook(null);
      }
    });

    it("EOF with registered closeOnEofHook but hook returns / no-ops still leaves tab in store", async () => {
      // Regression guard against accidentally short-circuiting the
      // close path: if the hook is registered (useTerminalTabs
      // mounted) but the hook chose NOT to call closeTab (e.g. test
      // scenario, future switch), the router does NOT fall back to
      // the race-window fallback (closeTabCore) — it stays out of
      // the tab's lifecycle. Ownership is the hook's once the slot
      // is populated.
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef, setCloseOnEofHook } = await import(
        "../terminalTabs"
      );
      setActiveXtermRef("t1", { write: () => {} });

      const noopHook = vi.fn(() => {
        /* intentionally do nothing — e.g. user-dismissed confirm */
      });
      setCloseOnEofHook(noopHook);

      try {
        capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });

        expect(noopHook).toHaveBeenCalledWith("t1");
        // Router does NOT mutate state when a hook is registered —
        // ownership is the hook's. The tab keeps its pre-EOF shape
        // (alive — the real session is gone on the Rust side, but
        // the in-store tab stays put until the user chooses).
        const tab = useStore
          .getState()
          .terminal.tabs.find((t) => t.id === "t1")!;
        expect(activePaneOf(tab).status).toBe("alive");
      } finally {
        setCloseOnEofHook(null);
      }
    });

    // ── Task 3 (mem-leak): EOF fallback 旧 session 异步回收 ────────────────
    //
    // 根因:v33 dead-flip fallback 保留最后一个 dead tab,但同步把
    // pane.sessionId 清成 "" 且从不 closeShellSession(旧 ID)—— Rust
    // 注册表条目与其持有的句柄/init-dir 失去前端身份。修复:fallback
    // 入口处按值捕获旧 sessionId,转交非阻塞 owner 回收;owner 按
    // **session ID** 去重(绝不用 paneId —— 同一 pane 可以先后完成
    // EOF/reconnect/EOF 多代,每个不同的旧 ID 都需要自己独立的
    // exactly-once 回收链);最多 3 次尝试(初次 + 2 次重试),backoff
    // 1s → 3s;成功或最终失败后摘除 owner 并 drop OSC 7 scanner
    // (保持 close-then-drop 顺序);最终失败只留零内容诊断。

    function deferred<T>() {
      let resolve!: (v: T | PromiseLike<T>) => void;
      let reject!: (e?: unknown) => void;
      const promise = new Promise<T>((res, rej) => {
        resolve = res;
        reject = rej;
      });
      return { promise, resolve, reject };
    }

    /** 把 pane 翻成新一代 session(模拟 reconnectShell 落库 + D1 完成)。 */
    function reassignPaneSession(paneId: string, sessionId: string) {
      const st = useStore.getState();
      st.setTerminalTabs(
        st.terminal.tabs.map((t) =>
          t.panes[paneId]
            ? {
                ...t,
                panes: {
                  ...t.panes,
                  [paneId]: {
                    ...t.panes[paneId]!,
                    sessionId,
                    status: "alive" as const,
                  },
                },
              }
            : t,
        ),
      );
    }

    it("Task 3: fallback 按捕获的旧 sessionId 补关一次;重发同一 EOF 不产生第二个 owner", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });
      const { closeShellSession: closeShellMock, appendHistory: appendHistoryMock } =
        mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      // 重发同一旧 session 的 EOF:dead-flip 后 router 按 sessionId 找不到
      // pane(兜底早退),即使到达 fallback 去重也不得新建第二个 close owner。
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));

      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.length).toBe(1); // 最后的 dead tab 保留
      expect(activePaneOf(tabs[0]!).status).toBe("dead");
      expect(activePaneOf(tabs[0]!).sessionId).toBe("");
      expect(closeShellMock).toHaveBeenCalledTimes(1);
      expect(closeShellMock).toHaveBeenCalledWith("s1");
      expect(appendHistoryMock).not.toHaveBeenCalled(); // 历史语义不变
    });

    it("Task 3: close pending 期间 reconnect — owner 只关捕获的旧 ID,backoff 重试也不碰新 session", async () => {
      vi.useFakeTimers();
      try {
        seedTabs(
          [
            {
              id: "t1",
              sessionId: "s1",
              title: "A",
              cwd: "~",
              hasForeground: false,
              status: "alive" as const,
              createdAt: 1,
            },
          ],
          "t1",
        );
        const { setActiveXtermRef } = await import("../terminalTabs");
        setActiveXtermRef("t1", { write: () => {} });
        const first = deferred<void>();
        let firstCall = true;
        const calls: string[] = [];
        const closeShellMock = vi
          .spyOn(tauriModule, "closeShellSession")
          .mockImplementation((sid: string) => {
            calls.push(sid);
            return firstCall ? ((firstCall = false), first.promise) : Promise.resolve();
          });
        installRealShellAliveSetter();

        capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
        expect(calls).toEqual(["s1"]);

        // reconnect 完成、新 session 落地(pane 此刻属于 s2)。
        reassignPaneSession("t1", "s2");

        // 第一次尝试失败 → 1s backoff 后重试;重试目标仍必须是捕获的 s1,
        // 绝不能 reread pane.sessionId(那已经是 s2)。
        first.reject(new Error("ipc busy"));
        await vi.advanceTimersByTimeAsync(1000);
        expect(calls).toEqual(["s1", "s1"]);
        // 第二次尝试成功,owner 收尾;全程没有 close 过 s2。
        expect(closeShellMock.mock.calls.every(([sid]) => sid === "s1")).toBe(true);
        expect(calls).not.toContain("s2");
      } finally {
        vi.useRealTimers();
      }
    });

    it("Task 3: 同一 pane 连续两代 EOF — session-ID 去重不抑制新代清理", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });
      const gen1 = deferred<void>();
      let gen = 1;
      const calls: string[] = [];
      const closeShellMock = vi
        .spyOn(tauriModule, "closeShellSession")
        .mockImplementation((sid: string) => {
          calls.push(sid);
          return gen === 1 ? gen1.promise : Promise.resolve();
        });
      installRealShellAliveSetter();

      // 第一代 EOF:owner A 挂起(close 未决)。
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      expect(calls).toEqual(["s1"]);

      // reconnect → 新一代 s2;第二代 EOF:owner B 独立回收 s2,
      // 不得被「同 pane 已有 owner」按 paneId 误抑制。
      reassignPaneSession("t1", "s2");
      gen = 2;
      capturedHandler!({ session_id: "s2", kind: "eof", data: utf8("") });
      expect(calls).toEqual(["s1", "s2"]);

      // 迟到的第一代 close 结果完成 owner A;两代各关各的,各 exactly once。
      gen1.resolve();
      await new Promise((r) => setTimeout(r, 0));
      expect(calls.filter((c) => c === "s1")).toHaveLength(1);
      expect(calls.filter((c) => c === "s2")).toHaveLength(1);

      // 重发 s2 的 EOF(dead-flip 后无 pane 匹配)不得产生第三次 close。
      capturedHandler!({ session_id: "s2", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));
      expect(closeShellMock).toHaveBeenCalledTimes(2);
    });

    it("Task 3: 空 sessionId 的 fallback 不建 close owner、不 close", async () => {
      // dead pane 的 sessionId 已是 "";对空 ID 的 EOF(dead 标记的 pane
      // 恰好匹配 findPaneBySessionId(tabs, ""))走 fallback 时不得尝试
      // close 空 ID。
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "dead" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });
      const { closeShellSession: closeShellMock } = mockCloseTabCoreIPC();
      installRealShellAliveSetter();

      capturedHandler!({ session_id: "", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));

      expect(closeShellMock).not.toHaveBeenCalled();
      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.length).toBe(1);
      expect(activePaneOf(tabs[0]!).status).toBe("dead");
    });

    it("Task 3: close 持续失败 → 3 次尝试封顶(1s/3s backoff),最终零内容诊断并摘除 owner", async () => {
      vi.useFakeTimers();
      try {
        seedTabs(
          [
            {
              id: "t1",
              sessionId: "s1",
              title: "A",
              cwd: "~",
              hasForeground: false,
              status: "alive" as const,
              createdAt: 1,
            },
          ],
          "t1",
        );
        const { setActiveXtermRef } = await import("../terminalTabs");
        setActiveXtermRef("t1", { write: () => {} });
        const closeShellMock = vi
          .spyOn(tauriModule, "closeShellSession")
          .mockRejectedValue(new Error("nope"));
        const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
        const logSpy = vi.spyOn(tauriModule, "appendAppLog").mockResolvedValue("");
        installRealShellAliveSetter();

        capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
        await vi.advanceTimersByTimeAsync(0);
        expect(closeShellMock).toHaveBeenCalledTimes(1); // 初次尝试(立即)

        await vi.advanceTimersByTimeAsync(1000); // backoff 1s
        expect(closeShellMock).toHaveBeenCalledTimes(2);
        await vi.advanceTimersByTimeAsync(3000); // backoff 3s
        expect(closeShellMock).toHaveBeenCalledTimes(3);

        // 封顶:再推进任意长时间也不得有第 4 次尝试(不得无限重试),
        // 异常不得抛穿同步事件路由(本测试能跑完即证明)。
        await vi.advanceTimersByTimeAsync(60000);
        expect(closeShellMock).toHaveBeenCalledTimes(3);
        // owner 状态按 session ID 摘除,不残留。
        const terminalTabs = await import("../terminalTabs");
        expect(terminalTabs.__eofFallbackCloseOwnersForTests()).toEqual([]);
        // 最终失败有一次有界、零内容诊断(无 payload/正文)。
        expect(warnSpy).toHaveBeenCalledTimes(1);
        // 生产可见的计数型诊断:app log 也留一条零内容记录(不带 session /
        // 路径 / 正文,只记尝试与累计失败次数)。
        expect(logSpy).toHaveBeenCalledWith("eof-fallback-close-failed", "warn", {
          attempts: 3,
          failures: 1,
        });
      } finally {
        vi.useRealTimers();
      }
    });

    it("Task 3: fallback 后普通 closeTab — 不叠加第二个 close owner(在途有意关闭的迟到 EOF 直接放行)", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });
      const mocks = mockCloseTabCoreIPC();
      const d1 = deferred<void>();
      let firstCall = true;
      mocks.closeShellSession.mockImplementation(() =>
        firstCall ? ((firstCall = false), d1.promise) : Promise.resolve(),
      );
      installRealShellAliveSetter();

      // 第一代:EOF fallback,close owner 挂起。
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      expect(mocks.closeShellSession).toHaveBeenCalledTimes(1);

      // 用户随后正常 ⌘W 关 tab。closeTabCore 登记「有意关闭」后,pane
      // 的 sessionId 已是 "" —— cleanup 不会(也不应)再 close 一次;
      // 在途期间迟到的同一 session 的 EOF 走 intentionalClosePanes 早退。
      const terminalTabs = await import("../terminalTabs");
      const closeP = terminalTabs.closeTabCore("t1");
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      await closeP;

      // pending 的 fallback owner 完成唯一一次 close(针对捕获的 s1)。
      d1.resolve();
      await new Promise((r) => setTimeout(r, 0));

      expect(mocks.closeShellSession).toHaveBeenCalledTimes(1);
      expect(mocks.closeShellSession).toHaveBeenCalledWith("s1");
      // closeTabCore 的正常 merge/删除语义不受影响。
      expect(mocks.appendHistory).toHaveBeenCalledWith("t1");
      expect(useStore.getState().terminal.tabs.length).toBe(0);
    });

    it("EOF for unknown session_id is a no-op (does not flip shellAlive)", async () => {
      // Same as the stdout "unknown session" guard, but for EOF — a stray
      // EOF chunk from a leftover session must not crash the UI by clearing
      // shellAlive on the active tab.
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "A",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        ],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      setActiveXtermRef("t1", { write: () => {} });
      useStore.setState({
        shellAlive: true,
        setShellAlive: (v: boolean) => useStore.setState({ shellAlive: v }),
      } as any);

      capturedHandler!({ session_id: "leftover_session", kind: "eof", data: utf8("") });

      expect(activePaneOf(useStore.getState().terminal.tabs[0]).status).toBe("alive");
      expect(useStore.getState().shellAlive).toBe(true);
    });
  });

  // ── setActiveXtermRef register & bind ─────────────────────────────────────
  //
  // Round-87 followup: the register path (`setActiveXtermRef(id, { write })`)
  // binds the writer so the router delivers chunks via `writer(payload.data)`.
  // The unregister path is already covered above; this pair locks the
  // register path AND the "bind once per set" semantic (so a ref change
  // doesn't leak the previous writer into the new tab's owner slot).

  describe("setActiveXtermRef — register and live delivery", () => {
    let capturedHandler:
      | ((p: { session_id: string; kind: string; data: string }) => void)
      | null = null;

    async function installCaptureMock() {
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    }

    beforeEach(async () => {
      capturedHandler = null;
      await installCaptureMock();
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    it("registers a writer and delivers chunks to that writer", async () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });

      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("abc") });
      __flushPendingOutputForTests(); // round-139: trailing 合帧,断言前同步 flush
      expect(writes.map(dec)).toEqual(["abc"].map(utf8).map(dec));
    });

    it("round-139: dense chunks coalesce — queued then merged on flush", async () => {
      // 纯 trailing 合帧:所有 chunk 进队,8ms 窗口后整队合并成一次
      // write(burst 首 chunk 的帧首瞬态不再被立即 paint —— cursor
      // flicker 探针定案)。flush 后合并为单次 write,顺序 = 到达顺序。
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });

      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("a") });
      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("b") });
      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("c") });
      // 纯 trailing:三个 chunk 全在队列里,writer 尚未被调用
      expect(writes).toEqual([]);
      __flushPendingOutputForTests();
      expect(writes.map(dec)).toEqual(["abc"]);
    });

    it("round-141: sync 微帧链 marker → 60ms 静默窗合帧(链尾一次 write)", async () => {
      // Reasonix 微帧链:每个 ?2026h…l 微帧独立到达,间隔几 ms~几十
      // ms(实测 paint 对间隔 12~88ms)。含 ?2026h/l marker 的 chunk
      // 进入链模式:不用 rAF,改用 60ms 静默窗 trailing flush —— 整
      // 条链合并成一次原子 write,xterm 只 paint 链尾恢复好的光标
      // (不修则在微帧边界 paint 出瞬态光标 = "光标左右乱跳")。
      vi.useFakeTimers();
      try {
        seedTabs(
          [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
          "t1",
        );
        const { setActiveXtermRef } = await import("../terminalTabs");
        const writes: Uint8Array[] = [];
        setActiveXtermRef("t1", { write: (d) => writes.push(d) });

        // 微帧 1(spinner 更新,不恢复光标)+ 15ms 后微帧 2(状态行
        // 更新,恢复光标)— 模拟链的两半跨事件到达。
        capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("\x1b[?2026l\x1b[?2026h\x1b[2A⣻ \x1b[m") });
        vi.advanceTimersByTime(15);
        capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("\x1b[?2026l\x1b[?2026h\x1b[46;6H… \x1b[48;4H\x1b[?2026l") });
        // 静默窗 60ms 未到:两次 chunk 都还在队列里,writer 未被调用
        vi.advanceTimersByTime(59);
        expect(writes).toEqual([]);
        // 静默窗到期:整条链合并成一次 write
        vi.advanceTimersByTime(2);
        expect(writes.map(dec)).toEqual([
          "\x1b[?2026l\x1b[?2026h\x1b[2A⣻ \x1b[m\x1b[?2026l\x1b[?2026h\x1b[46;6H… \x1b[48;4H\x1b[?2026l",
        ]);
      } finally {
        vi.useRealTimers();
      }
    });

    it("round-141: 真实 xterm 端到端 — 微帧链静默窗内不 paint 瞬态光标", async () => {
      // 与上一测试同场景,但 writer 是**真实 XTerm 实例**:断言的不是
      // 字节而是终端状态。修复前(rAF 合帧):微帧 1 在 ~16ms 后写入,
      // xterm 光标停在 (5,45) 瞬态直到微帧 2 到达 —— paint 就会抓到
      // 它(线上 cursor-paint 探针实测的 x=0↔x=3 交替)。修复后:
      // 链模式静默窗内 xterm 状态不变,整链一次写入,光标始终 (3,47)。
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const { Terminal: XTerm } = await import("@xterm/xterm");
      const term = new XTerm({ cols: 121, rows: 50, allowProposedApi: true });
      setActiveXtermRef("t1", { write: (d) => term.write(d) });
      const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
      const cursor = () => {
        const b = term.buffer.active;
        return [b.cursorX, b.cursorY];
      };

      // 基线:一帧完整微帧,光标停在输入位 (3,47)
      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("\x1b[?2026h\x1b[48;4H\x1b[?2026l") });
      await sleep(120); // 静默窗 flush + xterm 消化
      expect(cursor()).toEqual([3, 47]);

      // 微帧 1(spinner 更新,结束不恢复光标 —— 瞬态 (5,45))
      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("\x1b[?2026l\x1b[?2026h\x1b[2A⣻ \x1b[m") });
      await sleep(20);
      // 链模式静默窗持有:xterm 从未看到瞬态,光标仍 (3,47)
      expect(cursor()).toEqual([3, 47]);

      // 微帧 2(状态行更新 + 恢复光标)40ms 后到达,落在同一静默窗
      await sleep(20);
      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("\x1b[?2026l\x1b[?2026h\x1b[46;6H… \x1b[48;4H\x1b[?2026l") });
      await sleep(130); // 静默窗 60ms flush + 消化
      // 整链一次写入:spinner 字符上屏,光标稳定 (3,47)
      expect(cursor()).toEqual([3, 47]);
      expect(term.buffer.active.getLine(45)?.translateToString(true)).toContain("⣻");
    });

    it("round-141: 无 marker 的普通输出仍走 rAF 快路径(不进 60ms 静默窗)", async () => {
      // echo 快路径回归:zsh 回显(无 ?2026 marker)保持 rAF 合帧。
      // jsdom 的 rAF 由 setTimeout(16ms) 实现,fake timers 一并接管
      // —— 判别点:20ms 时 rAF(16ms)已触发 flush,而链模式的
      // 30ms 静默窗此刻还未到期。
      vi.useFakeTimers();
      try {
        seedTabs(
          [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
          "t1",
        );
        const { setActiveXtermRef } = await import("../terminalTabs");
        const writes: Uint8Array[] = [];
        setActiveXtermRef("t1", { write: (d) => writes.push(d) });

        capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("plain echo") });
        vi.advanceTimersByTime(20); // rAF(16ms) 已过,链模式 60ms 静默窗未到
        expect(writes.map(dec)).toEqual(["plain echo"]);
      } finally {
        vi.useRealTimers();
      }
    });

    it("toUint8Array: base64 payload → decoded Uint8Array (M-perf-1 / v2.1.10 wire format)", async () => {
      // M-perf-1: Tauri 事件的 data 是 base64 字符串;toUint8Array 负责
      // atob 解码成 Uint8Array。这里直接发 base64 锁定新 wire 形态。
      // "ABC" 的 base64 是 "QUJD"。
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });

      capturedHandler!({ session_id: "s1", kind: "stdout", data: "QUJD" });
      __flushPendingOutputForTests(); // round-139: trailing 合帧,断言前同步 flush
      expect(writes.map(dec)).toEqual(["ABC"]);
    });

    it("toUint8Array: invalid base64 drops the chunk and does not break routing (v2.1.10 R2)", async () => {
      // v2.1.10 review R2(L-5):atob 遇非法字符抛 InvalidCharacterError,
      // pre-fix 会穿透 listen 回调打断整链路。修复后丢该 chunk +
      // 一次性 console.warn,后续 chunk 照常路由。
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes.push(d) });
      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
      try {
        expect(() =>
          capturedHandler!({ session_id: "s1", kind: "stdout", data: "!!!not-base64!!!" }),
        ).not.toThrow();
        // 后续正常 chunk 不受影响(路由没被第一次异常打断)。
        capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("after") });
        __flushPendingOutputForTests();
        expect(writes.map(dec).join("")).toContain("after");
        // warn 节流:再喂一个坏 chunk,不重复告警。
        capturedHandler!({ session_id: "s1", kind: "stdout", data: "%%%bad%%%" });
        expect(warnSpy).toHaveBeenCalledTimes(1);
      } finally {
        warnSpy.mockRestore();
      }
    });

    it("re-registering a writer replaces the previous binding", async () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      const writes1: Uint8Array[] = [];
      const writes2: Uint8Array[] = [];
      setActiveXtermRef("t1", { write: (d) => writes1.push(d) });
      // Re-register — the new writer takes over the slot, the old one
      // no longer receives chunks (this is the round-87 leak guard:
      // a remount of <Terminal> with a fresh xterm must not leak the
      // previous xterm's writer).
      setActiveXtermRef("t1", { write: (d) => writes2.push(d) });

      capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("only-to-new") });
      __flushPendingOutputForTests(); // round-139: trailing 合帧,断言前同步 flush
      expect(writes1).toEqual([]);
      expect(writes2.map(dec)).toEqual(["only-to-new"].map(utf8).map(dec));
    });

    it("chunk for an unmapped session_id does not crash and writes nothing", async () => {
      // Seed one tab but do NOT register any writer — the router hits the
      // "writer for this session_id" branch but xtermWriteMap has no entry,
      // so it's a silent no-op (not a thrown error).
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      const { setActiveXtermRef } = await import("../terminalTabs");
      // Intentionally do NOT call setActiveXtermRef
      void setActiveXtermRef; // silence unused

      expect(() =>
        capturedHandler!({ session_id: "s1", kind: "stdout", data: utf8("no-writer") }),
      ).not.toThrow();
    });
  });

  // ── OSC 0/2 title capture (v22, spec §OSC 0/2 title capture) ────────────────
  //
  // xterm.js's term.onTitleChange callback is wired in Terminal.tsx. This test
  // exercises the store mutation that callback performs: given a non-"zsh"
  // title, the tab's title and hasForeground flag must update; given "zsh",
  // hasForeground flips to false.

  describe("OSC 0/2 title capture store mutations", () => {
    // v31: Terminal.tsx 的 onTitleChange 改调 setPaneTitle +
    // setPaneHasForeground(Task 4);这里直接用这两个真实 action 驱动。
    it("onTitleChange to 'vim' updates pane.title + hasForeground=true", () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "shell", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      // Simulate the onTitleChange callback body that Terminal.tsx fires
      const title: string = "vim";
      const finalTitle: string = title.length > 0 ? title : "shell";
      const hasFg = finalTitle !== "zsh";
      useStore.getState().setPaneTitle("t1", finalTitle);
      useStore.getState().setPaneHasForeground("t1", hasFg);
      const pane = activePaneOf(useStore.getState().terminal.tabs[0]);
      expect(pane.title).toBe("vim");
      expect(pane.hasForeground).toBe(true);
    });

    it("onTitleChange to 'zsh' resets hasForeground=false (precmd fired)", () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "npm", cwd: "~", hasForeground: true, status: "alive", createdAt: 1 }],
        "t1",
      );
      const finalTitle = "zsh";
      const hasFg = finalTitle !== "zsh";
      useStore.getState().setPaneTitle("t1", finalTitle);
      useStore.getState().setPaneHasForeground("t1", hasFg);
      const pane = activePaneOf(useStore.getState().terminal.tabs[0]);
      expect(pane.title).toBe("zsh");
      expect(pane.hasForeground).toBe(false);
    });

    it("onTitleChange to '' falls back to 'shell'", () => {
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "npm", cwd: "~", hasForeground: true, status: "alive", createdAt: 1 }],
        "t1",
      );
      const title: string = "";
      const finalTitle: string = title.length > 0 ? title : "shell";
      const hasFg = finalTitle !== "zsh";
      useStore.getState().setPaneTitle("t1", finalTitle);
      useStore.getState().setPaneHasForeground("t1", hasFg);
      const pane = activePaneOf(useStore.getState().terminal.tabs[0]);
      expect(pane.title).toBe("shell");
      expect(pane.hasForeground).toBe(true); // "shell" !== "zsh"
    });

    it("onTitleChange on tab B does NOT affect tab A", () => {
      seedTabs(
        [
          { id: "tA", sessionId: "sA", title: "shell", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
          { id: "tB", sessionId: "sB", title: "shell", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        ],
        "tA",
      );
      useStore.getState().setPaneTitle("tB", "vim");
      useStore.getState().setPaneHasForeground("tB", true);
      const tabs = useStore.getState().terminal.tabs;
      expect(activePaneOf(tabs[0]).title).toBe("shell");
      expect(activePaneOf(tabs[0]).hasForeground).toBe(false);
      expect(activePaneOf(tabs[1]).title).toBe("vim");
      expect(activePaneOf(tabs[1]).hasForeground).toBe(true);
    });
  });

  describe("static history handoff before live output", () => {
    let capturedHandler:
      | ((p: { session_id: string; kind: string; data: string }) => void)
      | null = null;

    beforeEach(async () => {
      capturedHandler = null;
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    function seedPane(paneId: string, sessionId: string) {
      seedTabs([{
        id: paneId,
        sessionId,
        title: "shell",
        cwd: "~",
        hasForeground: false,
        status: "alive",
        createdAt: 1,
      }], paneId);
    }

    function chunkSource(chunks: string[]) {
      let index = 0;
      return async () => index < chunks.length
        ? { bytes: utf8Bytes(chunks[index++]!), degraded: false }
        : null;
    }

    it("fast writer: history, early session live, pane live, then later live", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedTabs([], "");
      capturedHandler!({ session_id: "session-1", kind: "stdout", data: utf8("EARLY-LIVE") });
      seedPane("pane-1", "session-1");
      const decodedWrites: string[] = [];
      terminalTabs.setActiveXtermRef("pane-1", {
        write: (data) => decodedWrites.push(dec(data)),
      });
      terminalTabs.markScrollbackBuffering("pane-1");
      capturedHandler!({ session_id: "session-1", kind: "stdout", data: utf8("BUFFERED-LIVE") });
      expect(decodedWrites).toEqual([]);

      let calls = 0;
      const result = await terminalTabs.streamScrollbackThenLive(
        "pane-1",
        "session-1",
        async () => {
          calls += 1;
          return calls === 1
            ? { bytes: utf8Bytes("OLD-HISTORY\n"), degraded: false }
            : null;
        },
      );
      capturedHandler!({ session_id: "session-1", kind: "stdout", data: utf8("AFTER-HANDOFF") });
      __flushPendingOutputForTests("pane-1");

      expect(result).toEqual({ degraded: false });
      expect(decodedWrites).toEqual([
        "OLD-HISTORY\r\n",
        "EARLY-LIVE",
        "BUFFERED-LIVE",
        "AFTER-HANDOFF",
      ]);
      expect(decodedWrites.join("")).not.toContain("\x1b[?25h");
    });

    it("fast writer: multiple static chunks stay ahead of live arriving mid-stream", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-multi", "session-multi");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-multi", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-multi");
      let calls = 0;
      const result = await terminalTabs.streamScrollbackThenLive("pane-multi", "session-multi", async () => {
        calls += 1;
        if (calls === 1) return { bytes: utf8Bytes("OLD-1\n"), degraded: false };
        if (calls === 2) {
          capturedHandler!({ session_id: "session-multi", kind: "stdout", data: utf8("LIVE-MID") });
          return { bytes: utf8Bytes("OLD-2\n"), degraded: true };
        }
        return null;
      });
      expect(result).toEqual({ degraded: true });
      expect(writes).toEqual(["OLD-1\r\n", "OLD-2\r\n", "LIVE-MID"]);
      expect(writes.join("")).not.toContain("\x1b[?25h");
    });

    it("slow writer: bounded static projection drains before both live sources", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedTabs([], "");
      capturedHandler!({ session_id: "session-slow", kind: "stdout", data: utf8("EARLY-LIVE") });
      seedPane("pane-slow", "session-slow");
      terminalTabs.markScrollbackBuffering("pane-slow");
      capturedHandler!({ session_id: "session-slow", kind: "stdout", data: utf8("BUFFERED-LIVE") });

      const handoff = terminalTabs.streamScrollbackThenLive(
        "pane-slow",
        "session-slow",
        chunkSource(["OLD-1\n", "OLD-2\n"]),
      );
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-slow", { write: (data) => writes.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      await expect(handoff).resolves.toEqual({ degraded: false });
      expect(writes).toEqual(["OLD-1\r\nOLD-2\r\n", "EARLY-LIVE", "BUFFERED-LIVE"]);
    });

    // 2026-11-11:CRLF 可能被切在分块读取的块边界上(前块末字节 CR、
    // 后块首字节 LF)。转换器必须跨块携带「上一块是否以 CR 结尾」,
    // 否则后块的首个 LF 被当成裸 LF 再补一个 CR → 写出 "OLD\r\r\nNEW"。
    it("fast writer: a CRLF split across chunk boundaries keeps exactly one CR", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-split", "session-split");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-split", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-split");
      await terminalTabs.streamScrollbackThenLive(
        "pane-split",
        "session-split",
        chunkSource(["OLD\r", "\nNEW"]),
      );
      expect(writes.join("")).toBe("OLD\r\nNEW\r\n");
    });

    it("slow writer: a CRLF split across chunk boundaries keeps exactly one CR", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-split-slow", "session-split-slow");
      terminalTabs.markScrollbackBuffering("pane-split-slow");
      const handoff = terminalTabs.streamScrollbackThenLive(
        "pane-split-slow",
        "session-split-slow",
        chunkSource(["OLD\r", "\nNEW"]),
      );
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-split-slow", { write: (data) => writes.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      await expect(handoff).resolves.toEqual({ degraded: false });
      expect(writes.join("")).toBe("OLD\r\nNEW\r\n");
    });

    it("fast writer: an empty chunk does not break a pending CR/LF pair", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-split-empty", "session-split-empty");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-split-empty", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-split-empty");
      let calls = 0;
      await terminalTabs.streamScrollbackThenLive(
        "pane-split-empty",
        "session-split-empty",
        async () => {
          calls += 1;
          if (calls === 1) return { bytes: utf8Bytes("OLD\r"), degraded: false };
          if (calls === 2) return { bytes: new Uint8Array(0), degraded: false };
          if (calls === 3) return { bytes: utf8Bytes("\nNEW"), degraded: false };
          return null;
        },
      );
      expect(writes.join("")).toBe("OLD\r\nNEW\r\n");
    });

    // 2026-11-11:静态历史末块以 CR 收尾时,交接边界只补 LF 配成 CRLF,
    // 不再补一整段 CRLF(否则写出 "ABC\r\r\n")。
    it("fast writer: a trailing CR is completed with LF only", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-tail-cr", "session-tail-cr");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-tail-cr", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-tail-cr");
      await terminalTabs.streamScrollbackThenLive(
        "pane-tail-cr",
        "session-tail-cr",
        chunkSource(["ABC\r"]),
      );
      expect(writes.join("")).toBe("ABC\r\n");
    });

    it("slow writer: a trailing CR is completed with LF only", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-tail-cr-slow", "session-tail-cr-slow");
      terminalTabs.markScrollbackBuffering("pane-tail-cr-slow");
      const handoff = terminalTabs.streamScrollbackThenLive(
        "pane-tail-cr-slow",
        "session-tail-cr-slow",
        chunkSource(["ABC\r"]),
      );
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-tail-cr-slow", { write: (data) => writes.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      await expect(handoff).resolves.toEqual({ degraded: false });
      expect(writes.join("")).toBe("ABC\r\n");
    });

    // 既有字节语义不得漂移:裸 LF 补 CR、已有 CRLF 原样保留、孤立 CR 不动。
    it.each([
      { source: "A\nB", expected: "A\r\nB\r\n" },
      { source: "A\r\nB", expected: "A\r\nB\r\n" },
      { source: "A\n", expected: "A\r\n" },
      { source: "A\rB", expected: "A\rB\r\n" },
      { source: "A\n\rB", expected: "A\r\n\rB\r\n" },
    ])("fast writer: keeps byte semantics for $source", async ({ source, expected }) => {
      const terminalTabs = await import("../terminalTabs");
      const paneId = `pane-sem-${source.length}-${source.charCodeAt(0)}`;
      seedPane(paneId, `session-${paneId}`);
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef(paneId, { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering(paneId);
      await terminalTabs.streamScrollbackThenLive(paneId, `session-${paneId}`, chunkSource([source]));
      expect(writes.join("")).toBe(expected);
    });

    it("slow writer: deferred history is capped at 512 KiB and marked degraded", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-cap", "session-cap");
      terminalTabs.markScrollbackBuffering("pane-cap");
      let calls = 0;
      const handoff = terminalTabs.streamScrollbackThenLive("pane-cap", "session-cap", async () => {
        calls += 1;
        if (calls === 1) return { bytes: new Uint8Array(400 * 1024).fill(0x41), degraded: false };
        if (calls === 2) return { bytes: new Uint8Array(400 * 1024).fill(0x42), degraded: false };
        return null;
      });
      const writes: Uint8Array[] = [];
      terminalTabs.setActiveXtermRef("pane-cap", { write: (data) => writes.push(data) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      await expect(handoff).resolves.toEqual({ degraded: true });
      expect(writes).toHaveLength(1);
      expect(writes[0]).toHaveLength(512 * 1024 + 2);
      expect(writes[0]![0]).toBe(0x41);
      expect(writes[0]![512 * 1024 - 1]).toBe(0x42);
      expect(dec(writes[0]!.subarray(-2))).toBe("\r\n");
    });

    it("slow writer: registration during a pending read cannot drain live early", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-slow-race", "session-slow-race");
      terminalTabs.markScrollbackBuffering("pane-slow-race");
      capturedHandler!({ session_id: "session-slow-race", kind: "stdout", data: utf8("LIVE") });
      let resolveFirst!: (chunk: { bytes: Uint8Array; degraded: boolean }) => void;
      const first = new Promise<{ bytes: Uint8Array; degraded: boolean }>((resolve) => {
        resolveFirst = resolve;
      });
      let calls = 0;
      const handoff = terminalTabs.streamScrollbackThenLive(
        "pane-slow-race",
        "session-slow-race",
        () => ++calls === 1 ? first : Promise.resolve(null),
      );
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-slow-race", { write: (data) => writes.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      expect(writes).toEqual([]);

      resolveFirst({ bytes: utf8Bytes("HISTORY"), degraded: false });
      await handoff;
      await new Promise((resolve) => requestAnimationFrame(resolve));
      expect(writes).toEqual(["HISTORY\r\n", "LIVE"]);
    });

    it("first-chunk failure marks degraded and still drains and unlocks live", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-first-failure", "session-first-failure");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-first-failure", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-first-failure");
      capturedHandler!({ session_id: "session-first-failure", kind: "stdout", data: utf8("BUFFERED") });

      await expect(terminalTabs.streamScrollbackThenLive(
        "pane-first-failure",
        "session-first-failure",
        async () => { throw new Error("first read failed"); },
      )).resolves.toEqual({ degraded: true });
      expect(writes).toEqual(["BUFFERED"]);
      capturedHandler!({ session_id: "session-first-failure", kind: "stdout", data: utf8("AFTER") });
      __flushPendingOutputForTests("pane-first-failure");
      expect(writes).toEqual(["BUFFERED", "AFTER"]);
    });

    it("middle-chunk failure keeps written history, marks degraded, then drains live", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-mid-failure", "session-mid-failure");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-mid-failure", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-mid-failure");
      capturedHandler!({ session_id: "session-mid-failure", kind: "stdout", data: utf8("LIVE") });
      let calls = 0;
      await expect(terminalTabs.streamScrollbackThenLive(
        "pane-mid-failure",
        "session-mid-failure",
        async () => {
          calls += 1;
          if (calls === 1) return { bytes: utf8Bytes("HISTORY"), degraded: false };
          throw new Error("middle read failed");
        },
      )).resolves.toEqual({ degraded: true });
      expect(writes).toEqual(["HISTORY", "\r\n", "LIVE"]);
    });

    it("15s without history progress marks degraded and releases live output", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-no-progress", "session-no-progress");
      terminalTabs.__setScrollbackChunkTimeoutForTests(30);
      const logSpy = vi.spyOn(tauriModule, "appendAppLog").mockResolvedValue("");
      try {
        const writes: string[] = [];
        terminalTabs.setActiveXtermRef("pane-no-progress", { write: (data) => writes.push(dec(data)) });
        terminalTabs.markScrollbackBuffering("pane-no-progress");
        capturedHandler!({ session_id: "session-no-progress", kind: "stdout", data: utf8("LIVE") });
        await expect(terminalTabs.streamScrollbackThenLive(
          "pane-no-progress",
          "session-no-progress",
          () => new Promise(() => {}),
        )).resolves.toEqual({ degraded: true });
        expect(writes).toEqual(["LIVE"]);
        expect(logSpy).toHaveBeenCalledWith(
          "scrollback-chunk-timeout",
          "warn",
          expect.objectContaining({ pane_id: "pane-no-progress", timeout_ms: 30 }),
        );
      } finally {
        terminalTabs.__setScrollbackChunkTimeoutForTests();
      }
    });

    it("ready is idempotent and reconnect reset permits a new handoff", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-ready", "session-ready");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-ready", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-ready");
      await terminalTabs.streamScrollbackThenLive("pane-ready", "session-ready", chunkSource(["BOOT"]));
      await terminalTabs.streamScrollbackThenLive("pane-ready", "session-ready", chunkSource(["DUPLICATE"]));
      expect(writes).toEqual(["BOOT", "\r\n"]);

      terminalTabs.resetScrollbackState("pane-ready", "session-ready");
      seedPane("pane-ready", "session-reconnected");
      terminalTabs.markScrollbackBuffering("pane-ready");
      await terminalTabs.streamScrollbackThenLive("pane-ready", "session-reconnected", chunkSource(["RECONNECT"]));
      expect(writes).toEqual(["BOOT", "\r\n", "RECONNECT", "\r\n"]);
    });

    it("no replay still drains early and pane-buffered live output", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedTabs([], "");
      capturedHandler!({ session_id: "session-empty", kind: "stdout", data: utf8("EARLY") });
      seedPane("pane-empty", "session-empty");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-empty", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-empty");
      capturedHandler!({ session_id: "session-empty", kind: "stdout", data: utf8("BUFFERED") });
      await terminalTabs.streamScrollbackThenLive("pane-empty", "session-empty", async () => null);
      expect(writes).toEqual(["EARLY", "BUFFERED"]);
    });

    it("static history does not feed OSC7; buffered live OSC7 keeps the live path", async () => {
      const terminalTabs = await import("../terminalTabs");
      const cwdSpy = vi.spyOn(tauriModule, "setTabCwd").mockResolvedValue({
        cwd: "/live",
        original_cwd: "/live",
        fell_back: false,
      });
      seedPane("pane-osc", "session-osc");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-osc", { write: (data) => writes.push(dec(data)) });
      terminalTabs.markScrollbackBuffering("pane-osc");
      capturedHandler!({
        session_id: "session-osc",
        kind: "stdout",
        data: utf8("\x1b]7;file://localhost/live\x07LIVE"),
      });
      await terminalTabs.streamScrollbackThenLive(
        "pane-osc",
        "session-osc",
        chunkSource(["\x1b]7;file://localhost/history\x07HISTORY"]),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(cwdSpy).toHaveBeenCalledWith("/live", "pane-osc", "localhost");
      expect(cwdSpy).not.toHaveBeenCalledWith("/history", "pane-osc", "localhost");
      expect(writes).toEqual(["\x1b]7;file://localhost/history\x07HISTORY", "\r\n", "\x1b]7;file://localhost/live\x07LIVE"]);
    });

    it("buffering overdue sentinel logs warn when buffering stays on", async () => {
      const terminalTabs = await import("../terminalTabs");
      const timerSpy = vi.spyOn(globalThis, "setTimeout");
      const logSpy = vi.spyOn(tauriModule, "appendAppLog").mockResolvedValue("");
      seedPane("pane-overdue", "session-overdue");
      terminalTabs.markScrollbackBuffering("pane-overdue");
      const callback = timerSpy.mock.calls.find((call) => call[1] === 90_000)?.[0] as () => void;
      callback();
      expect(logSpy).toHaveBeenCalledWith(
        "scrollback-buffering-overdue",
        "warn",
        expect.objectContaining({ pane_id: "pane-overdue", overdue_ms: 90_000 }),
      );
    });

    it("buffering overdue sentinel stays silent when reset unlocks in time", async () => {
      const terminalTabs = await import("../terminalTabs");
      const timerSpy = vi.spyOn(globalThis, "setTimeout");
      const logSpy = vi.spyOn(tauriModule, "appendAppLog").mockResolvedValue("");
      seedPane("pane-not-overdue", "session-not-overdue");
      terminalTabs.markScrollbackBuffering("pane-not-overdue");
      terminalTabs.resetScrollbackState("pane-not-overdue");
      const callback = timerSpy.mock.calls.find((call) => call[1] === 90_000)?.[0] as () => void;
      callback();
      expect(logSpy).not.toHaveBeenCalled();
    });

    it("user-created tab: no-writer output is preserved and drained on registration", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedPane("pane-new", "session-new");
      capturedHandler!({ session_id: "session-new", kind: "stdout", data: utf8("prompt") });
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-new", { write: (data) => writes.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      expect(writes).toEqual(["prompt"]);
    });

    it("unknown-session buffers remain bounded and EOF is not buffered", async () => {
      const terminalTabs = await import("../terminalTabs");
      seedTabs([], "");
      capturedHandler!({ session_id: "ghost", kind: "eof", data: utf8("") });
      for (let index = 1; index <= 33; index += 1) {
        capturedHandler!({ session_id: `orphan-${index}`, kind: "stdout", data: utf8(`chunk-${index}`) });
      }
      seedPane("pane-33", "orphan-33");
      const writes: string[] = [];
      terminalTabs.setActiveXtermRef("pane-33", { write: (data) => writes.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      expect(writes).toEqual(["chunk-33"]);
      seedPane("pane-ghost", "ghost");
      const ghostWrites: string[] = [];
      terminalTabs.setActiveXtermRef("pane-ghost", { write: (data) => ghostWrites.push(dec(data)) });
      await new Promise((resolve) => requestAnimationFrame(resolve));
      expect(ghostWrites).toEqual([]);
    });
  });

  // ── Round-111 review C8: OSC 7 cwd propagation from buffered chunks ─────
  //
  // The drain path in setActiveXtermRef re-feeds the buffered chunks
  // through the per-session OSC 7 scanner, then calls setTabCwd +
  // setTabCwdById if a cwd is decoded. This is critical because the
  // FIRST OSC 7 often arrives during the createShellSession race
  // window (before the live router takes over).
  describe("OSC 7 cwd propagation from buffered chunks (round-111 C8)", () => {
    let capturedHandler:
      | ((p: { session_id: string; kind: string; data: string }) => void)
      | null = null;

    async function installCaptureMock() {
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    }

    beforeEach(async () => {
      capturedHandler = null;
      await installCaptureMock();
      vi.restoreAllMocks();
      // Mock setTabCwd to return a validated result so the .then
      // branch fires and setTabCwdById runs.
      vi.spyOn(tauriModule, "setTabCwd").mockResolvedValue({
        cwd: "/Users/me/work",
        original_cwd: "/Users/me/work",
        fell_back: false,
      });
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    it("buffered chunks carrying OSC 7 → setTabCwd + setTabCwdById on writer mount", async () => {
      seedTabs(
        [
          {
            id: "t1",
            sessionId: "s1",
            title: "shell",
            cwd: "~",
            hasForeground: false,
            status: "pending",
            createdAt: 1,
          },
        ],
        "t1",
      );
      const terminalTabs = await import("../terminalTabs");

      // Buffer a chunk carrying an OSC 7 sequence:
      // \x1b]7;file://localhost/Users/me/work\x07
      const osc7 = utf8("\x1b]7;file://localhost/Users/me/work\x07");
      terminalTabs.markScrollbackBuffering("t1");
      capturedHandler!({ session_id: "s1", kind: "stdout", data: osc7 });

      // Register the writer → drains buffered chunks through OSC 7 scanner
      const writes: Uint8Array[] = [];
      terminalTabs.setActiveXtermRef("t1", { write: (d) => writes.push(d) });
      // requestAnimationFrame defers the drain; flush it
      await new Promise((r) => requestAnimationFrame(r));

      // setTabCwd was called with the decoded path + paneId (v31:
      // drain 路径也把 cwd 记进 history store,与 live 路由一致)
      expect(tauriModule.setTabCwd).toHaveBeenCalledWith("/Users/me/work", "t1", "localhost");
      // After the promise resolves, setTabCwdById mirrors to the tab
      await Promise.resolve();
      await Promise.resolve();
      const tab = useStore.getState().terminal.tabs.find((t) => t.id === "t1");
      expect(tab ? activePaneOf(tab).cwd : undefined).toBe("/Users/me/work");
    });
  });

  // ── OSC 7 path on initial mount (live router takes the cwd) ─────────────
  describe("OSC 7 cwd propagation via live router (round-111)", () => {
    let capturedHandler:
      | ((p: { session_id: string; kind: string; data: string }) => void)
      | null = null;

    async function installCaptureMock() {
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    }

    it("live OSC 7 chunk → setTabCwd fires (covers the post-takes-LastPath if(newCwd) branch)", async () => {
      seedTabs(
        [
          {
            id: "tLive",
            sessionId: "sLive",
            title: "shell",
            cwd: "~",
            hasForeground: false,
            status: "alive",
            createdAt: 1,
          },
        ],
        "tLive",
      );
      await installCaptureMock();
      vi.restoreAllMocks();
      vi.spyOn(tauriModule, "setTabCwd").mockResolvedValue({
        cwd: "/Users/me/live",
        original_cwd: "/Users/me/live",
        fell_back: false,
      });

      const terminalTabs = await import("../terminalTabs");
      terminalTabs.setActiveXtermRef("tLive", { write: () => {} });

      const osc7 = utf8("\x1b]7;file://localhost/Users/me/live\x07");
      capturedHandler!({ session_id: "sLive", kind: "stdout", data: osc7 });

      // let the .then fire
      await Promise.resolve();
      await Promise.resolve();
      expect(tauriModule.setTabCwd).toHaveBeenCalledWith("/Users/me/live", "tLive", "localhost");
    });

    it("live OSC 7 with fell_back=true shows a notice without writing to stdin", async () => {
      seedTabs(
        [
          {
            id: "tFb",
            sessionId: "sFb",
            title: "shell",
            cwd: "~",
            hasForeground: false,
            status: "alive",
            createdAt: 1,
          },
        ],
        "tFb",
      );
      await installCaptureMock();
      vi.restoreAllMocks();
      vi.spyOn(tauriModule, "setTabCwd").mockResolvedValue({
        cwd: "/Users/me",
        original_cwd: "/Users/me/old-deleted",
        fell_back: true,
      });
      const writeSpy = vi.spyOn(tauriModule, "writeToShell").mockResolvedValue(undefined);
      const notice = vi.spyOn(toast, "info").mockImplementation(() => {});

      const terminalTabs = await import("../terminalTabs");
      terminalTabs.setActiveXtermRef("tFb", { write: () => {} });

      const osc7 = utf8("\x1b]7;file://localhost/Users/me/old-deleted\x07");
      capturedHandler!({ session_id: "sFb", kind: "stdout", data: osc7 });

      await Promise.resolve();
      await Promise.resolve();
      expect(notice).toHaveBeenCalledExactlyOnceWith(
        expect.stringMatching(/\/Users\/me\/old-deleted.+\/Users\/me\b/),
      );
      expect(writeSpy).not.toHaveBeenCalled();
    });

    it("live OSC 7 with setTabCwd rejection → DEV console.warn", async () => {
      seedTabs(
        [
          {
            id: "tRej",
            sessionId: "sRej",
            title: "shell",
            cwd: "~",
            hasForeground: false,
            status: "alive",
            createdAt: 1,
          },
        ],
        "tRej",
      );
      await installCaptureMock();
      vi.restoreAllMocks();
      vi.spyOn(tauriModule, "setTabCwd").mockRejectedValue(new Error("IPC failed"));

      const terminalTabs = await import("../terminalTabs");
      terminalTabs.setActiveXtermRef("tRej", { write: () => {} });

      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

      const osc7 = utf8("\x1b]7;file://localhost/some/path\x07");
      capturedHandler!({ session_id: "sRej", kind: "stdout", data: osc7 });

      await Promise.resolve();
      await Promise.resolve();
      expect(warnSpy).toHaveBeenCalled();
      const oscWarn = warnSpy.mock.calls.find(
        (c) => typeof c[0] === "string" && c[0].includes("[osc7]"),
      );
      expect(oscWarn).toBeDefined();
      warnSpy.mockRestore();
    });
  });

  // ── Round-92: pendingChunksBySessionId drain with OSC 7 ─────────────
  //
  // When a chunk arrives BEFORE the tab is in the store (typical of
  // createShellSession race window), the router buffers it under
  // pendingChunksBySessionId. When setActiveXtermRef fires, it drains
  // the buffer through the OSC 7 scanner (covers terminalTabs.ts:571-577).
  describe("pendingChunksBySessionId drain with OSC 7 (round-92)", () => {
    let capturedHandler:
      | ((p: { session_id: string; kind: string; data: string }) => void)
      | null = null;

    async function installCaptureMock() {
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    }

    it("chunk with OSC 7 arrives before tab in store → drained via setActiveXtermRef", async () => {
      // Start with NO tabs in store (the createTab race window).
      seedTabs([], "");
      await installCaptureMock();
      vi.restoreAllMocks();
      vi.spyOn(tauriModule, "setTabCwd").mockResolvedValue({
        cwd: "/Users/me/race",
        original_cwd: "/Users/me/race",
        fell_back: false,
      });

      // OSC 7 chunk arrives for a not-yet-stored session_id
      const osc7 = utf8("\x1b]7;file://localhost/Users/me/race\x07");
      capturedHandler!({ session_id: "s_race", kind: "stdout", data: osc7 });

      // Now seed the tab + register the writer → drains via setActiveXtermRef
      seedTabs(
        [
          {
            id: "tRace",
            sessionId: "s_race",
            title: "shell",
            cwd: "~",
            hasForeground: false,
            status: "alive",
            createdAt: 1,
          },
        ],
        "tRace",
      );
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.setActiveXtermRef("tRace", { write: () => {} });
      await new Promise((r) => requestAnimationFrame(r));

      // setTabCwd was called with the decoded path + paneId
      expect(tauriModule.setTabCwd).toHaveBeenCalledWith("/Users/me/race", "tRace", "localhost");
      // And the cwd propagated to the pane
      await Promise.resolve();
      await Promise.resolve();
      const tab = useStore.getState().terminal.tabs.find((t) => t.id === "tRace");
      expect(tab ? activePaneOf(tab).cwd : undefined).toBe("/Users/me/race");
    });
  });

  // ── Terminal.tsx line 323: counter % 100 === 0 dev log ─────────────
  describe("DEV router counter log every 100 chunks (Terminal.tsx:323)", () => {
    let capturedHandler:
      | ((p: { session_id: string; kind: string; data: string }) => void)
      | null = null;

    async function installCaptureMock() {
      __resetShellOutputListenerForTests();
      const terminalTabs = await import("../terminalTabs");
      terminalTabs.__testResetShellOutputRouterForTests();
      vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
        async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
          capturedHandler = h;
          return () => {};
        },
      );
      await terminalTabs.installShellOutputRouter();
    }

    it("emits the [YH-PTY] router direct-write log every 100 chunks", async () => {
      seedTabs(
        [
          {
            id: "t100",
            sessionId: "s100",
            title: "shell",
            cwd: "~",
            hasForeground: false,
            status: "alive",
            createdAt: 1,
          },
        ],
        "t100",
      );
      await installCaptureMock();

      const terminalTabs = await import("../terminalTabs");
      terminalTabs.setActiveXtermRef("t100", { write: () => {} });

      // Reset counter on globalThis so the log fires on exactly chunk 100
      (globalThis as Record<string, unknown>).__yh_router_count = 99;

      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});

      // Send chunk 100
      capturedHandler!({ session_id: "s100", kind: "stdout", data: utf8("chunk-100") });
      const logCall = logSpy.mock.calls.find(
        (c) => typeof c[0] === "string" && c[0].includes("[YH-PTY] router") && c[0].includes("direct-write"),
      );
      expect(logCall).toBeDefined();
      expect(String(logCall![0])).toContain("(100 chunks total)");
      logSpy.mockRestore();
      delete (globalThis as Record<string, unknown>).__yh_router_count;
    });
  });

  // ── failed-merge tabId registry (round-120 F1) ─────────────────────────────
  // LocalStorage-backed set of tabIds whose append_history_to_global
  // failed during closeTab. Cleared on a future successful merge;
  // read at boot to keep the orphan history file alive until merge
  // succeeds. Covers lines 223-257 in terminalTabs.ts.

  describe("failed-merge tabId registry", () => {
    const FAILED_KEY = "kaya.failedMergeTabIds.v1";

    beforeEach(() => {
      localStorage.removeItem(FAILED_KEY);
    });

    afterEach(() => {
      localStorage.removeItem(FAILED_KEY);
    });

    it("loadFailedMergeTabIds returns [] when localStorage is empty", async () => {
      const { loadFailedMergeTabIds } = await import("../terminalTabs");
      expect(loadFailedMergeTabIds()).toEqual([]);
    });

    it("loadFailedMergeTabIds returns [] when stored value is corrupt JSON (catch path, line 233)", async () => {
      localStorage.setItem(FAILED_KEY, "not-valid-json{");
      const { loadFailedMergeTabIds } = await import("../terminalTabs");
      expect(loadFailedMergeTabIds()).toEqual([]);
    });

    it("loadFailedMergeTabIds returns [] when stored value is not an array", async () => {
      localStorage.setItem(FAILED_KEY, JSON.stringify({ nope: true }));
      const { loadFailedMergeTabIds } = await import("../terminalTabs");
      expect(loadFailedMergeTabIds()).toEqual([]);
    });

    it("loadFailedMergeTabIds filters out non-string entries", async () => {
      localStorage.setItem(
        FAILED_KEY,
        JSON.stringify(["t1", 42, null, "t2", true]),
      );
      const { loadFailedMergeTabIds } = await import("../terminalTabs");
      expect(loadFailedMergeTabIds()).toEqual(["t1", "t2"]);
    });

    it("addFailedMergeTabId appends a new id and persists it", async () => {
      const { addFailedMergeTabId } = await import("../terminalTabs");
      addFailedMergeTabId("tab-alpha");
      expect(JSON.parse(localStorage.getItem(FAILED_KEY)!)).toEqual([
        "tab-alpha",
      ]);
    });

    it("addFailedMergeTabId is idempotent (no duplicate append)", async () => {
      const { addFailedMergeTabId } = await import("../terminalTabs");
      addFailedMergeTabId("tab-dup");
      addFailedMergeTabId("tab-dup");
      addFailedMergeTabId("tab-dup");
      expect(JSON.parse(localStorage.getItem(FAILED_KEY)!)).toEqual([
        "tab-dup",
      ]);
    });

    it("clearFailedMergeTabId removes an existing id (line 252-253 path)", async () => {
      localStorage.setItem(
        FAILED_KEY,
        JSON.stringify(["tab-keep", "tab-drop", "tab-also-keep"]),
      );
      const { clearFailedMergeTabId } = await import("../terminalTabs");
      clearFailedMergeTabId("tab-drop");
      expect(JSON.parse(localStorage.getItem(FAILED_KEY)!)).toEqual([
        "tab-keep",
        "tab-also-keep",
      ]);
    });

    it("clearFailedMergeTabId is a no-op when id is not present", async () => {
      localStorage.setItem(FAILED_KEY, JSON.stringify(["tab-x"]));
      const { clearFailedMergeTabId } = await import("../terminalTabs");
      clearFailedMergeTabId("tab-not-there");
      expect(JSON.parse(localStorage.getItem(FAILED_KEY)!)).toEqual(["tab-x"]);
    });

    it("clearFailedMergeTabId is a no-op when list is empty", async () => {
      const { clearFailedMergeTabId } = await import("../terminalTabs");
      clearFailedMergeTabId("anything");
      expect(localStorage.getItem(FAILED_KEY)).toBeNull();
    });
  });

  // ── round-128: drainBeforeClose hard ceiling ───────────────────────────────
  //
  // 用户报告 "npm run tauri:dev 无法关闭" (2026-07-20)。根因之一是
  // Rust ExitRequested hook (lib.rs round-128 修复), 但同类症状的另
  // 一条路径是: 关闭 handler await drainBeforeClose, 若 merge IPC 挂
  // 起, Tauri async onCloseRequested 永不 settle → 窗口永不关闭。
  // drainBeforeClose 必须有硬上限 — 历史 merge 是 best-effort
  // (FAILED_MERGE_KEY 保留 per-tab HISTFILE 供后续 merge), 用户能关
  // app 永远优先。
  describe("round-128: drainBeforeClose timeout", () => {
    afterEach(() => {
      vi.restoreAllMocks();
      vi.useRealTimers();
    });

    it("stalled merge IPC does not block the drain past the timeout", async () => {
      seedTabs(
        [
          { id: "td1", sessionId: "sd1", title: "shell", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        ],
        "td1",
      );
      // merge IPC 挂起 — 模拟磁盘/iCloud stall。用 deferred 而不是
      // never-promise, 测试末尾 release 掉, 否则模块级
      // quitDrainInFlight 永不 settle, 泄漏到下一个测试。
      let releaseMerge: (() => void) | null = null;
      vi.spyOn(tauriModule, "appendTabHistoryToGlobal").mockImplementation(
        () =>
          new Promise<void>((res) => {
            releaseMerge = res;
          }),
      );
      const { drainBeforeClose, DRAIN_BEFORE_CLOSE_TIMEOUT_MS } =
        await import("../terminalTabs");
      vi.useFakeTimers();
      let resolved = false;
      const p = drainBeforeClose().then(() => {
        resolved = true;
      });
      // 超时前不 resolve
      await vi.advanceTimersByTimeAsync(DRAIN_BEFORE_CLOSE_TIMEOUT_MS - 1);
      expect(resolved).toBe(false);
      // 到达上限 → drain 放行, close handler 得以继续
      await vi.advanceTimersByTimeAsync(1);
      await p;
      expect(resolved).toBe(true);
      // cleanup: 放行挂起的 merge, 让 quitDrainInFlight 的 finally 清空
      releaseMerge!();
      await vi.advanceTimersByTimeAsync(0);
    });

    it("drain 调用用量上传退出补发,补发失败也不阻断退出", async () => {
      vi.spyOn(analyticsModule, "flushAnalyticsOnExit").mockResolvedValue();
      const syncNow = vi
        .spyOn(usageUploadModule, "usageUploadSyncNow")
        .mockRejectedValue(new Error("usage_upload_network"));
      const { drainBeforeClose } = await import("../terminalTabs");

      await expect(drainBeforeClose()).resolves.toBeUndefined();
      expect(syncNow).toHaveBeenCalledTimes(1);
    });

    it("挂起的用量上传退出补发仍共享 10s drain 上限", async () => {
      vi.spyOn(analyticsModule, "flushAnalyticsOnExit").mockResolvedValue();
      let releaseSync: (() => void) | null = null;
      vi.spyOn(usageUploadModule, "usageUploadSyncNow").mockImplementation(
        () =>
          new Promise((resolve) => {
            releaseSync = () =>
              resolve({
                enabled: false,
                consent_required: true,
                consent_version: "",
                device_id: null,
                bucket_size: null,
                backfill_pending: false,
                last_sync_at: null,
                last_error: null,
                last_result: null,
                last_result_buckets: null,
                last_result_reason: null,
                waiting_until: null,
                revoked: false,
                syncing: false,
                // 2026-10-30 新增的三个字段(暂停原因 / 回填抑制原因 /
                // 能否显式回填)。
                paused_reason: null,
                backfill_suppression_reason: null,
                backfill_history_available: false,
              });
          }),
      );
      const { drainBeforeClose, DRAIN_BEFORE_CLOSE_TIMEOUT_MS } =
        await import("../terminalTabs");
      vi.useFakeTimers();
      let resolved = false;
      const p = drainBeforeClose().then(() => {
        resolved = true;
      });

      await vi.advanceTimersByTimeAsync(DRAIN_BEFORE_CLOSE_TIMEOUT_MS - 1);
      expect(resolved).toBe(false);
      await vi.advanceTimersByTimeAsync(1);
      await p;
      expect(resolved).toBe(true);
      releaseSync!();
      await vi.advanceTimersByTimeAsync(0);
    });

    it("fast merge resolves immediately (timeout timer cleared, not waited)", async () => {
      seedTabs(
        [
          { id: "td2", sessionId: "sd2", title: "shell", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        ],
        "td2",
      );
      vi.spyOn(tauriModule, "appendTabHistoryToGlobal").mockResolvedValue();
      const { drainBeforeClose, DRAIN_BEFORE_CLOSE_TIMEOUT_MS } =
        await import("../terminalTabs");
      vi.useFakeTimers();
      let resolved = false;
      const p = drainBeforeClose().then(() => {
        resolved = true;
      });
      // 只推一个 microtask 级时间 — 若实现是"永远等满 timeout"这里会挂
      await vi.advanceTimersByTimeAsync(0);
      await p;
      expect(resolved).toBe(true);
      // 再推满整个窗口确认没有 trailing timer 影响后续断言
      await vi.advanceTimersByTimeAsync(DRAIN_BEFORE_CLOSE_TIMEOUT_MS);
    });
  });
});

// ─── round-131 (2026-07-20) review F2: prewarm no-progress guard ────────────
//
// prewarmPendingTabs 的串行循环每轮 fresh-find 第一个
// `status==="pending" && d1ByTabId.has(t.id)` 的 tab。若某个 d1() 不翻
// status 就 resolve(fit-bail / cancelled / 任何 silent-bail),循环会
// 每 120ms 反复命中同一个 tab 无限自旋。修:attempted Set,每个 tab
// 每轮预热最多尝试一次。

describe("terminalTabs — round-131 prewarm no-progress guard", () => {
  beforeEach(() => {
    __resetPrewarmForTests();
  });
  afterEach(() => {
    unregisterTabD1("t_stuck");
    __resetPrewarmForTests();
  });

  it("prewarm: D1 that resolves without flipping status → loop terminates, d1 tried exactly once", async () => {
    seedTabs(
      [
        { id: "t_stuck", sessionId: "", title: "S", cwd: "/", hasForeground: false, status: "pending", createdAt: 1 },
      ],
      "",
    );
    recordFittedPtySize("t_stuck", 100, 30);
    const d1 = vi.fn(async () => {
      // 不翻 status —— 模拟 doCreate 的 silent-bail 路径
    });
    registerTabD1("t_stuck", d1);

    // pre-fix: 无限自旋,prewarm 永不 resolve → race 超时。
    const winner = await Promise.race([
      prewarmPendingTabs({ proxyWaitMs: 50 }).then(() => "prewarm" as const),
      new Promise<"timeout">((r) => setTimeout(() => r("timeout"), 1500)),
    ]);
    expect(winner).toBe("prewarm");
    expect(d1).toHaveBeenCalledTimes(1);
  });
});

// ─── Task 8 (2026-08-11): prewarm 代理尺寸 per-tab 优先 ──────────────────
//
// getLastFittedPtySize(tabId) 传 tabId 时优先返回该 tab 自己的 fit 记录
// (预热 tab B 的隐藏 pane 用 tab B 实测尺寸),无记录才回落全局最近值。

describe("terminalTabs — Task 8 prewarm per-tab 代理尺寸", () => {
  beforeEach(() => {
    __resetPrewarmForTests();
  });
  afterEach(() => {
    __resetPrewarmForTests();
  });

  it("per-tab 优先:tabA 120×40、tabB 80×24 各自取回;未记录的 tabC 回落全局最近", () => {
    recordFittedPtySize("tabA", 120, 40);
    recordFittedPtySize("tabB", 80, 24);

    expect(getLastFittedPtySize("tabA")).toEqual({ cols: 120, rows: 40 });
    expect(getLastFittedPtySize("tabB")).toEqual({ cols: 80, rows: 24 });
    // tabC 无记录 → 回落全局最近(tabB 是 lastFittedTabId)。
    expect(getLastFittedPtySize("tabC")).toEqual({ cols: 80, rows: 24 });
    // 不传 tabId → 全局最近值,签名向后兼容。
    expect(getLastFittedPtySize()).toEqual({ cols: 80, rows: 24 });
  });

  it("完全无记录 → 传不传 tabId 都返回 null", () => {
    expect(getLastFittedPtySize()).toBeNull();
    expect(getLastFittedPtySize("tabX")).toBeNull();
  });
});

// ─── 2026-09-19 内存修复:两张只增不减的 map 补清理点 ────────────────────
//
// disposedXtermTabs(pane 关闭后标记永存)与 fittedPtySizeByTabId(tab
// 关闭无删除点)。锁三个清理出口:resetScrollbackState(统一 reset)、
// setActiveXtermRef(id, null)(unmount 终点)、closeTabCore(tab 移除)。

describe("terminalTabs — 2026-09-19 map 泄漏修复", () => {
  beforeEach(() => {
    __resetPrewarmForTests();
  });
  afterEach(async () => {
    __resetPrewarmForTests();
    // 顺带清 disposedXtermTabs,防跨测试污染。
    const tt = await import("../terminalTabs");
    tt.__testResetShellOutputRouterForTests();
  });

  it("resetScrollbackState 摘除 disposedXtermTabs 标记", async () => {
    const tt = await import("../terminalTabs");
    tt.markXtermDisposed("tX");
    expect(tt.__isXtermDisposedForTests("tX")).toBe(true);
    tt.resetScrollbackState("tX");
    expect(tt.__isXtermDisposedForTests("tX")).toBe(false);
  });

  it("setActiveXtermRef(id, null)(unmount 终点)摘除 dispose 标记", async () => {
    const tt = await import("../terminalTabs");
    // 模拟 Terminal.tsx unmount 顺序:creation cleanup 先打标,
    // registration cleanup 后注销 writer —— 注销后标记必须摘除,
    // 否则关 tab 一次在 Set 里永久残留一个 id。
    tt.markXtermDisposed("tU");
    expect(tt.__isXtermDisposedForTests("tU")).toBe(true);
    tt.setActiveXtermRef("tU", null);
    expect(tt.__isXtermDisposedForTests("tU")).toBe(false);
  });

  it("closeTabCore 清 fittedPtySizeByTabId,lastFittedTabId 让给存活 tab", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    recordFittedPtySize("t2", 80, 24);
    recordFittedPtySize("t1", 120, 40); // t1 是 lastFittedTabId
    const { closeTabCore } = await import("../terminalTabs");
    mockCloseTabCoreIPC();
    installRealShellAliveSetter();

    await closeTabCore("t1");

    // t1 的记录已删:全局最近回落到存活的 t2;直查 t1 也走同一回落
    // (t1 自己的桶没了),不再是 120×40。
    expect(getLastFittedPtySize()).toEqual({ cols: 80, rows: 24 });
    expect(getLastFittedPtySize("t1")).toEqual({ cols: 80, rows: 24 });
    expect(getLastFittedPtySize("t2")).toEqual({ cols: 80, rows: 24 });
  });

  it("closeTabCore 删掉唯一记录后,代理尺寸查询回落 null", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
      ],
      "t1",
    );
    recordFittedPtySize("t1", 120, 40);
    const { closeTabCore } = await import("../terminalTabs");
    mockCloseTabCoreIPC();
    installRealShellAliveSetter();

    await closeTabCore("t1");

    expect(getLastFittedPtySize()).toBeNull();
    expect(getLastFittedPtySize("t1")).toBeNull();
  });
});

describe("static handoff writer and generation ownership", () => {
  const paneId = "pane_handoff_owner";
  const sessionId = "session_handoff_owner";
  let tabs: typeof import("../terminalTabs");
  let frames: FrameRequestCallback[];
  let receive: (p: { session_id: string; kind: string; data: string }) => void;

  const flushMicrotasks = async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  };

  beforeEach(async () => {
    tabs = await import("../terminalTabs");
    tabs.__testResetShellOutputRouterForTests();
    __resetShellOutputListenerForTests();
    frames = [];
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      frames.push(cb);
      return frames.length;
    });
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(async (cb) => {
      receive = cb;
      return () => {};
    });
    seedTabs([{ id: paneId, sessionId, title: "S", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }], paneId);
    await tabs.installShellOutputRouter();
  });

  afterEach(() => {
    tabs.setActiveXtermRef(paneId, null);
    tabs.__testResetShellOutputRouterForTests();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("fast handoff: a late old-writer read neither writes nor drains the replacement buffer", async () => {
    const oldWrites: string[] = [];
    const release = tabs.setActiveXtermRef(paneId, { write: (data) => oldWrites.push(dec(data)) })!;
    frames.shift()!(0);
    tabs.markScrollbackBuffering(paneId);
    let resolveSecond!: (chunk: { bytes: Uint8Array; degraded: boolean } | null) => void;
    const second = new Promise<{ bytes: Uint8Array; degraded: boolean } | null>((resolve) => {
      resolveSecond = resolve;
    });
    let calls = 0;
    const oldHandoff = tabs.streamScrollbackThenLive(paneId, sessionId, () => ++calls === 1
      ? Promise.resolve({ bytes: utf8Bytes("HISTORY-A"), degraded: false })
      : second);
    await flushMicrotasks();
    expect(oldWrites).toEqual(["HISTORY-A"]);

    release();
    const currentWrites: string[] = [];
    tabs.setActiveXtermRef(paneId, { write: (data) => currentWrites.push(dec(data)) });
    receive({ session_id: sessionId, kind: "stdout", data: utf8("BUFFER-B") });
    resolveSecond({ bytes: utf8Bytes("STALE-A"), degraded: false });
    await oldHandoff;
    expect(oldWrites).toEqual(["HISTORY-A"]);
    expect(currentWrites).toEqual([]);

    frames.shift()!(0);
    expect(currentWrites).toEqual(["BUFFER-B"]);
    receive({ session_id: sessionId, kind: "stdout", data: utf8("LIVE-B") });
    tabs.__flushPendingOutputForTests(paneId);
    expect(currentWrites).toEqual(["BUFFER-B", "LIVE-B"]);
  });

  it("reconnect: a stale generation cannot write, clear, or unlock the new handoff", async () => {
    const writes: string[] = [];
    tabs.setActiveXtermRef(paneId, { write: (data) => writes.push(dec(data)) });
    frames.shift()!(0);
    tabs.markScrollbackBuffering(paneId);
    let resolveOld!: (chunk: { bytes: Uint8Array; degraded: boolean } | null) => void;
    const oldSecond = new Promise<{ bytes: Uint8Array; degraded: boolean } | null>((resolve) => {
      resolveOld = resolve;
    });
    let oldCalls = 0;
    const oldHandoff = tabs.streamScrollbackThenLive(paneId, sessionId, () => ++oldCalls === 1
      ? Promise.resolve({ bytes: utf8Bytes("OLD-1"), degraded: false })
      : oldSecond);
    await flushMicrotasks();
    expect(writes).toEqual(["OLD-1"]);

    tabs.resetScrollbackState(paneId, sessionId);
    const newSession = "session_handoff_new";
    seedTabs([{ id: paneId, sessionId: newSession, title: "S", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }], paneId);
    tabs.markScrollbackBuffering(paneId);
    let resolveNew!: (chunk: { bytes: Uint8Array; degraded: boolean } | null) => void;
    const newFirst = new Promise<{ bytes: Uint8Array; degraded: boolean } | null>((resolve) => {
      resolveNew = resolve;
    });
    let newCalls = 0;
    const newHandoff = tabs.streamScrollbackThenLive(paneId, newSession, () => ++newCalls === 1
      ? newFirst
      : Promise.resolve(null));
    receive({ session_id: newSession, kind: "stdout", data: utf8("NEW-LIVE") });

    resolveOld({ bytes: utf8Bytes("OLD-LATE"), degraded: false });
    await oldHandoff;
    expect(writes).toEqual(["OLD-1"]);
    resolveNew({ bytes: utf8Bytes("NEW-HISTORY"), degraded: false });
    await newHandoff;
    expect(writes).toEqual(["OLD-1", "NEW-HISTORY", "\r\n", "NEW-LIVE"]);
  });

  it("slow handoff: a stale completion cannot overwrite the newer stashed history", async () => {
    tabs.markScrollbackBuffering(paneId);
    let resolveOld!: (chunk: { bytes: Uint8Array; degraded: boolean } | null) => void;
    const oldHandoff = tabs.streamScrollbackThenLive(paneId, sessionId, () =>
      new Promise((resolve) => { resolveOld = resolve; }));
    await flushMicrotasks();
    tabs.resetScrollbackState(paneId, sessionId);
    const newSession = "session_handoff_slow_new";
    seedTabs([{ id: paneId, sessionId: newSession, title: "S", cwd: "/", hasForeground: false, status: "alive", createdAt: 1 }], paneId);
    tabs.markScrollbackBuffering(paneId);
    let newSent = false;
    const newHandoff = tabs.streamScrollbackThenLive(paneId, newSession, async () => {
      if (newSent) return null;
      newSent = true;
      return { bytes: utf8Bytes("NEW-HISTORY"), degraded: false };
    });
    resolveOld({ bytes: utf8Bytes("OLD-HISTORY"), degraded: false });
    await oldHandoff;
    await flushMicrotasks();

    const writes: string[] = [];
    tabs.setActiveXtermRef(paneId, { write: (data) => writes.push(dec(data)) });
    frames.shift()!(0);
    await newHandoff;
    expect(writes).toEqual(["NEW-HISTORY\r\n"]);
  });

  it("reset settles a command waiting for a slow drain without a writer", async () => {
    let sent = false;
    const handoff = tabs.streamScrollbackThenLive(paneId, sessionId, async () => {
      if (sent) return null;
      sent = true;
      return { bytes: utf8Bytes("HISTORY"), degraded: true };
    });
    await expect(handoff).resolves.toEqual({ degraded: true });
    const drain = tabs.waitForStaticHistoryDrain(paneId, sessionId);
    tabs.resetScrollbackState(paneId, sessionId);
    await expect(drain).resolves.toBeUndefined();
  });

  it("old registration RAF cannot consume the replacement writer's live buffer", async () => {
    const oldWrites: string[] = [];
    tabs.setActiveXtermRef(paneId, { write: (data) => oldWrites.push(dec(data)) });
    tabs.setActiveXtermRef(paneId, null);
    tabs.markScrollbackBuffering(paneId);
    receive({ session_id: sessionId, kind: "stdout", data: utf8("NEW-LIVE") });
    const newWrites: string[] = [];
    tabs.setActiveXtermRef(paneId, { write: (data) => newWrites.push(dec(data)) });
    frames.shift()!(0);
    expect(oldWrites).toEqual([]);
    expect(newWrites).toEqual([]);
    frames.shift()!(0);
    expect(newWrites).toEqual(["NEW-LIVE"]);
  });

  it("resetScrollbackState still flushes tail coalesced output to a live writer", async () => {
    const writes: string[] = [];
    tabs.setActiveXtermRef(paneId, { write: (data) => writes.push(dec(data)) });
    receive({ session_id: sessionId, kind: "stdout", data: utf8("tail-output\r\n") });
    expect(writes).toEqual([]);
    tabs.resetScrollbackState(paneId);
    expect(writes).toEqual(["tail-output\r\n"]);
  });
});

// ─── v31 (Task 3): tab.id ≠ pane.id 的路由契约 ─────────────────────────────
//
// 本文件其余用例的 seed 都是 paneId === tabId(v30→v31 迁移产物形态);
// createTab/splitPane 新建的 tab 两者是独立 UUID。这里刻意让两者不同,
// 锁定 router / writer 注册 / EOF 关闭全部按 paneId 寻址。
describe("terminalTabs — v31 paneId routing (tab.id ≠ pane.id)", () => {
  let capturedHandler:
    | ((p: { session_id: string; kind: string; data: string }) => void)
    | null = null;

  /** 构造 tab.id 与 paneId 不同的单 pane tab 并 seed 进 store。 */
  function seedDivergentTab(tabId: string, paneId: string, sessionId: string) {
    useStore.setState({
      terminal: {
        tabs: [
          {
            id: tabId,
            layout: { kind: "leaf" as const, paneId },
            panes: {
              [paneId]: {
                id: paneId,
                sessionId,
                title: "shell",
                cwd: "~",
                hasForeground: false,
                status: "alive" as const,
                createdAt: 1,
              },
            },
            activePaneId: paneId,
            createdAt: 1,
          },
        ],
        activeTabId: tabId,
      },
    });
  }

  beforeEach(async () => {
    capturedHandler = null;
    __resetShellOutputListenerForTests();
    const terminalTabs = await import("../terminalTabs");
    terminalTabs.__testResetShellOutputRouterForTests();
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
      async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
        capturedHandler = h;
        return () => {};
      },
    );
    await terminalTabs.installShellOutputRouter();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("chunk 按 pane.sessionId 找到 pane,写到 paneId key 的 writer(tabId key 注册则收不到)", async () => {
    seedDivergentTab("tabX", "paneX", "sessX");
    const { setActiveXtermRef } = await import("../terminalTabs");
    const writesPane: Uint8Array[] = [];
    const writesTab: Uint8Array[] = [];
    setActiveXtermRef("paneX", { write: (d) => writesPane.push(d) });
    setActiveXtermRef("tabX", { write: (d) => writesTab.push(d) });

    capturedHandler!({ session_id: "sessX", kind: "stdout", data: utf8("hi\r\n") });
    __flushPendingOutputForTests();
    expect(writesPane.map(dec)).toEqual(["hi\r\n"]);
    expect(writesTab).toEqual([]);
  });

  it("EOF 走 closePaneCore fallback:按 paneId 清理 history/scrollback,单 pane 树删空 → 整 tab 移除", async () => {
    seedDivergentTab("tabY", "paneY", "sessY");
    // v33 review: 补一个陪跑 tab —— 最后一个 tab 的最后一个 pane 的
    // EOF fallback 现在翻 dead 保留 tab(见上一 describe 的 v33 用例),
    // 本用例锁定的是「非最后 tab 的 fallback 仍按 paneId 完整清理」。
    const tabY = useStore.getState().terminal.tabs[0]!;
    useStore.setState({
      terminal: {
        tabs: [
          tabY,
          {
            id: "tZ",
            layout: { kind: "leaf" as const, paneId: "tZ" },
            panes: {
              tZ: {
                id: "tZ",
                sessionId: "sZ",
                title: "Z",
                cwd: "~",
                hasForeground: false,
                status: "alive" as const,
                createdAt: 99,
              },
            },
            activePaneId: "tZ",
            createdAt: 99,
          },
        ],
        activeTabId: "tabY",
      },
    });
    const { setActiveXtermRef } = await import("../terminalTabs");
    setActiveXtermRef("paneY", { write: () => {} });
    const { closeShellSession: closeShellMock, appendHistory, deleteScrollback: delSb, deleteHistory: delHist } =
      mockCloseTabCoreIPC();
    installRealShellAliveSetter();

    capturedHandler!({ session_id: "sessY", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));

    expect(closeShellMock).toHaveBeenCalledWith("sessY");
    // 磁盘/IPC 键是 paneId,不是 tabId
    expect(appendHistory).toHaveBeenCalledWith("paneY");
    expect(delSb).toHaveBeenCalledWith("paneY");
    expect(delHist).toHaveBeenCalledWith("paneY");
    expect(appendHistory).not.toHaveBeenCalledWith("tabY");
    // 单 pane 树删空 → tab 移除(陪跑 tab tZ 保留)
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(["tZ"]);
    expect(useStore.getState().shellAlive).toBe(true);
  });
});

// ─── v31 / Task 6: 关闭语义收口 —— closePaneCore 多 pane 布局 + EOF 按 paneId ───
//
// 锁定 spec §6.4/§6.7 的 pane 级关闭语义:
//   - 关中间 pane → 布局收缩(removeLeaf 父 split 被另一侧顶替),
//     activePaneId 落到 siblingLeafId(旧树);
//   - 关最后一 pane → 树删空 → 整 tab 移除 + activeTabId 切邻居 tab;
//   - EOF 经 closeOnEofHook 按 paneId 寻址,只关该 pane。
describe("terminalTabs — Task 6: closePaneCore 关闭语义(多 pane)", () => {
  let capturedHandler:
    | ((p: { session_id: string; kind: string; data: string }) => void)
    | null = null;

  function makePane(id: string, sessionId: string) {
    return {
      id,
      sessionId,
      title: "shell",
      cwd: "~",
      hasForeground: false,
      status: "alive" as const,
      createdAt: 1,
    };
  }

  /**
   * 3 pane tab:layout = split(row, split(row, p1, p2), p3),
   * 先序 leafIds = [p1, p2, p3],active = 中间的 p2。
   */
  function seedThreePaneTab() {
    useStore.setState({
      terminal: {
        tabs: [
          {
            id: "tabM",
            layout: {
              kind: "split" as const,
              id: "sp-root",
              dir: "row" as const,
              ratio: 0.5,
              first: {
                kind: "split" as const,
                id: "sp-inner",
                dir: "row" as const,
                ratio: 0.5,
                first: { kind: "leaf" as const, paneId: "p1" },
                second: { kind: "leaf" as const, paneId: "p2" },
              },
              second: { kind: "leaf" as const, paneId: "p3" },
            },
            panes: {
              p1: makePane("p1", "sess1"),
              p2: makePane("p2", "sess2"),
              p3: makePane("p3", "sess3"),
            },
            activePaneId: "p2",
            createdAt: 1,
          },
        ],
        activeTabId: "tabM",
      },
      setTerminalTabs: (t) =>
        useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: t } })),
      setActiveTabId: (id) =>
        useStore.setState((s) => ({ terminal: { ...s.terminal, activeTabId: id } })),
      setShellAlive: () => {},
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
    });
  }

  beforeEach(async () => {
    capturedHandler = null;
    __resetPendingOutputForTests();
    __resetShellOutputListenerForTests();
    const terminalTabs = await import("../terminalTabs");
    terminalTabs.__testResetShellOutputRouterForTests();
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
      async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
        capturedHandler = h;
        return () => {};
      },
    );
    await terminalTabs.installShellOutputRouter();
  });

  afterEach(async () => {
    const { setCloseOnEofHook } = await import("../terminalTabs");
    setCloseOnEofHook(null);
    vi.restoreAllMocks();
  });

  it("closePaneCore 删中间 pane:布局收缩 + activePaneId 切 sibling,其余 pane 不动", async () => {
    seedThreePaneTab();
    installRealShellAliveSetter();
    const { closeShellSession, appendHistory, deleteScrollback, deleteHistory } =
      mockCloseTabCoreIPC();
    const { closePaneCore } = await import("../terminalTabs");

    await closePaneCore("p2");

    // 只清理 p2 的 PTY / history / scrollback(键 = paneId)
    expect(closeShellSession).toHaveBeenCalledTimes(1);
    expect(closeShellSession).toHaveBeenCalledWith("sess2");
    expect(appendHistory).toHaveBeenCalledWith("p2");
    expect(deleteScrollback).toHaveBeenCalledWith("p2");
    expect(deleteHistory).toHaveBeenCalledWith("p2");
    // tab 还在,布局收缩:sp-inner 被 p1 顶替
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.length).toBe(1);
    const tab = tabs[0]!;
    expect(leafIds(tab.layout)).toEqual(["p1", "p3"]);
    expect(Object.keys(tab.panes).sort()).toEqual(["p1", "p3"]);
    // 关的是 active pane → activePaneId = siblingLeafId(旧树, p2) = p1
    expect(tab.activePaneId).toBe("p1");
    // 其余 pane 的 session 不受影响
    expect(tab.panes["p1"]!.sessionId).toBe("sess1");
    expect(tab.panes["p3"]!.sessionId).toBe("sess3");
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("closePaneCore 删非 active pane:activePaneId 不动", async () => {
    seedThreePaneTab();
    installRealShellAliveSetter();
    mockCloseTabCoreIPC();
    const { closePaneCore } = await import("../terminalTabs");

    await closePaneCore("p1"); // active 是 p2

    const tab = useStore.getState().terminal.tabs[0]!;
    expect(leafIds(tab.layout)).toEqual(["p2", "p3"]);
    expect(tab.activePaneId).toBe("p2");
  });

  it("closePaneCore 删最后一 pane:整 tab 移除 + activeTabId 切邻居", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        { id: "t3", sessionId: "s3", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
      ],
      "t2",
    );
    installRealShellAliveSetter();
    const { closeShellSession } = mockCloseTabCoreIPC();
    const { closePaneCore } = await import("../terminalTabs");

    // seedTabs 约定 paneId === tabId;单 pane 树删空 → 退化为整 tab 关闭
    await closePaneCore("t2");

    expect(closeShellSession).toHaveBeenCalledWith("s2");
    const state = useStore.getState().terminal;
    expect(state.tabs.map((t) => t.id)).toEqual(["t1", "t3"]);
    // 邻居选择同 closeTabCore:优先同 idx(右邻居 t3)
    expect(state.activeTabId).toBe("t3");
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("EOF 经 closeOnEofHook 按 paneId 触发:3 pane 中中间 exit 只收缩该 pane", async () => {
    seedThreePaneTab();
    installRealShellAliveSetter();
    const { closeShellSession } = mockCloseTabCoreIPC();
    const { setCloseOnEofHook, closePaneCore } = await import("../terminalTabs");
    // 模拟 useTerminalTabs 注册的 hook(生产里是 confirmClosePane → closePane;
    // 这里去掉 confirm,直接驱动 closePaneCore 锁定 paneId 寻址语义)。
    setCloseOnEofHook((paneId) => {
      void closePaneCore(paneId);
    });

    capturedHandler!({ session_id: "sess2", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));

    expect(closeShellSession).toHaveBeenCalledTimes(1);
    expect(closeShellSession).toHaveBeenCalledWith("sess2");
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.length).toBe(1);
    const tab = tabs[0]!;
    expect(leafIds(tab.layout)).toEqual(["p1", "p3"]);
    expect(tab.activePaneId).toBe("p1");
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("v2.0.1: closePaneCore in-flight 期间的 eof 不再触发 closeOnEofHook(⌘W 双弹窗回归)", async () => {
    // 真机实证(2026-08-19):⌘W 确认关 pane 后,closePaneCore 先 kill
    // 会话、后移除 store;kill 让 PTY dispatcher 发 eof,router 把它当
    // 用户 exit 走 closeOnEofHook → confirmClosePane 再弹一次确认。
    // 修复:in-flight 期间 eof 直接放行(intentionalClosePanes)。
    seedThreePaneTab();
    installRealShellAliveSetter();
    const { closeShellSession } = mockCloseTabCoreIPC();
    // kill 挂起,把 closePaneCore 固定在「会话已杀、store 未移除」窗口。
    let releaseKill!: () => void;
    closeShellSession.mockImplementation(
      () =>
        new Promise<void>((r) => {
          releaseKill = r;
        }),
    );
    const { setCloseOnEofHook, closePaneCore } = await import("../terminalTabs");
    const hook = vi.fn();
    setCloseOnEofHook(hook);

    const closing = closePaneCore("p2");
    await new Promise((r) => setTimeout(r, 0)); // 走到 kill await
    capturedHandler!({ session_id: "sess2", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));
    // 修复前:hook 被调(生产里 = 第二个确认框)
    expect(hook).not.toHaveBeenCalled();

    releaseKill();
    await closing;
    // close 正常完成:布局收缩、p2 移除
    const tab = useStore.getState().terminal.tabs[0]!;
    expect(leafIds(tab.layout)).toEqual(["p1", "p3"]);

    // finally 摘除登记后,真正的用户 exit 仍走 hook(不死锁后续 EOF)
    capturedHandler!({ session_id: "sess1", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));
    expect(hook).toHaveBeenCalledTimes(1);
    expect(hook).toHaveBeenCalledWith("p1");
  });

  it("v2.0.1: closeTabCore in-flight 期间的 eof 不再触发 closeOnEofHook(TabStrip × 双弹窗回归)", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t2",
    );
    installRealShellAliveSetter();
    const { closeShellSession } = mockCloseTabCoreIPC();
    let releaseKill!: () => void;
    closeShellSession.mockImplementation(
      () =>
        new Promise<void>((r) => {
          releaseKill = r;
        }),
    );
    const { setCloseOnEofHook, closeTabCore } = await import("../terminalTabs");
    const hook = vi.fn();
    setCloseOnEofHook(hook);

    const closing = closeTabCore("t2");
    await new Promise((r) => setTimeout(r, 0));
    capturedHandler!({ session_id: "s2", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));
    expect(hook).not.toHaveBeenCalled();

    releaseKill();
    await closing;
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(["t1"]);
  });

  it("EOF 最后一 pane exit:整 tab 移除 + activeTabId 切邻居", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t2",
    );
    installRealShellAliveSetter();
    mockCloseTabCoreIPC();
    const { setCloseOnEofHook, closePaneCore } = await import("../terminalTabs");
    setCloseOnEofHook((paneId) => {
      void closePaneCore(paneId);
    });

    capturedHandler!({ session_id: "s2", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));

    const state = useStore.getState().terminal;
    expect(state.tabs.map((t) => t.id)).toEqual(["t1"]);
    expect(state.activeTabId).toBe("t1");
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("closeTabCore late-sessionId guard:close 期间并发 split 的新 pane 晚到 sessionId 也补关(Task 3 deferred minor)", async () => {
    // Task 3 遗留:lateSid guard 原本只覆盖 entry 快照里的 leafIds ——
    // close 的 cleanup await 期间,并发 splitPane 插入的新 pane 若其 D1
    // 完成(sessionId 安上),tab 移出 store 后该 PTY 无人持有 → 泄漏。
    // 修复:fresh-read 当前 tab 的全部 pane 做差集,新 pane 的 sessionId
    // 一并 killSessionAndDropScanner。
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
      ],
      "t1",
    );
    installRealShellAliveSetter();
    const { closeShellSession, appendHistory } = mockCloseTabCoreIPC();
    // 挂起 cleanup 的第一个长 await,制造「close 进行中」窗口。
    let resolveAppend: (() => void) | null = null;
    appendHistory.mockImplementation(
      () =>
        new Promise<void>((r) => {
          resolveAppend = r;
        }),
    );
    const { closeTabCore } = await import("../terminalTabs");
    const closing = closeTabCore("t1");
    // 等 cleanup 走到 appendHistory 挂起点(microtask flush)。
    await new Promise((r) => setTimeout(r, 0));
    // close 进行中:并发 splitPane 出的新 pane,其 D1 已完成(sessionId 已安上)。
    const cur = useStore.getState().terminal.tabs[0]!;
    useStore.getState().setTerminalTabs([
      {
        ...cur,
        layout: {
          kind: "split" as const,
          id: "sp-late",
          dir: "row" as const,
          ratio: 0.5,
          first: { kind: "leaf" as const, paneId: "t1" },
          second: { kind: "leaf" as const, paneId: "pLate" },
        },
        panes: {
          ...cur.panes,
          pLate: makePane("pLate", "sessLate"),
        },
      },
    ]);
    resolveAppend!();
    await closing;

    expect(useStore.getState().terminal.tabs).toEqual([]);
    // entry 快照 pane 的 session + 并发新 pane 的晚到 session 都被补关
    expect(closeShellSession).toHaveBeenCalledWith("s1");
    expect(closeShellSession).toHaveBeenCalledWith("sessLate");
  });

  // round-2 review Important-2:closeTabCore 必须清掉该 tab 的未决授权
  // 请求镜像(controlGrants.pendingRequests)。否则僵尸条目会在下一次
  // messages 重置(新会话/capMessages)时被孤儿对账复活成一张指向死
  // tab 的授权卡。
  it("closeTabCore 清掉 pending 授权请求:messages 重置不复活死 tab 的卡", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    installRealShellAliveSetter();
    mockCloseTabCoreIPC();
    const { __resetGrantsForTests, handleControlGrantRequest } = await import(
      "../controlGrants"
    );
    __resetGrantsForTests();
    useStore.setState({ messages: [] });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 9200,
    });
    expect(useStore.getState().messages.some((m) => m.grantRequest)).toBe(true);

    const { closeTabCore } = await import("../terminalTabs");
    await closeTabCore("t1");
    expect(useStore.getState().terminal.tabs.map((t) => t.id)).toEqual(["t2"]);

    // 新会话清空 messages:pending 条目已随 close 清掉,不得复活卡片
    useStore.getState().startNewChatSession();
    expect(
      useStore.getState().messages.filter((m) => m.grantRequest),
    ).toHaveLength(0);
  });
});

describe("v33: 关最后一个 tab = 关 app(isLastPaneOfLastTab / isLastTab / confirmAndCloseApp)", () => {
  // v33 (2026-08-18): kaya 是 terminal —— 零 tab 的窗口是僵尸态(黑屏 +
  // shellAlive=false + Settings 重连必然报 "no pane to reconnect")。
  // 三个 UI 关闭入口(⌘W focus-in-shell / TabStrip × / EOF hook)在目标是
  // 最后一个 tab 的最后一个 pane 时改走 confirmAndCloseApp(app 级确认 +
  // drain + requestAppClose),iTerm2/WezTerm/VS Code 同款语义。
  beforeEach(() => {
    __resetConfirmDialogForTests();
    tauriModule.__resetKeyboardClosePendingForTests();
  });

  it("isLastPaneOfLastTab: 单 tab 单 pane → true", async () => {
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const { isLastPaneOfLastTab } = await import("../terminalTabs");
    expect(isLastPaneOfLastTab("t1")).toBe(true);
  });

  it("isLastPaneOfLastTab: 两个 tab → false", async () => {
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    const { isLastPaneOfLastTab } = await import("../terminalTabs");
    expect(isLastPaneOfLastTab("t1")).toBe(false);
    expect(isLastPaneOfLastTab("t2")).toBe(false);
  });

  it("isLastPaneOfLastTab: 单 tab 双 pane → false(关掉还剩一格)", async () => {
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const cur = useStore.getState().terminal.tabs[0]!;
    useStore.getState().setTerminalTabs([
      {
        ...cur,
        layout: {
          kind: "split" as const,
          id: "sp1",
          dir: "row" as const,
          ratio: 0.5,
          first: { kind: "leaf" as const, paneId: "t1" },
          second: { kind: "leaf" as const, paneId: "p2" },
        },
        panes: {
          ...cur.panes,
          p2: {
            id: "p2",
            sessionId: "s2",
            title: "B",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 2,
          },
        },
      },
    ]);
    const { isLastPaneOfLastTab } = await import("../terminalTabs");
    expect(isLastPaneOfLastTab("t1")).toBe(false);
    expect(isLastPaneOfLastTab("p2")).toBe(false);
  });

  it("isLastPaneOfLastTab: pane 不在唯一 tab 里 → false", async () => {
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const { isLastPaneOfLastTab } = await import("../terminalTabs");
    expect(isLastPaneOfLastTab("ghost")).toBe(false);
  });

  it("isLastTab: 唯一 tab id 匹配 → true;多 tab / 未知 id → false", async () => {
    const { isLastTab } = await import("../terminalTabs");
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    expect(isLastTab("t1")).toBe(true);
    expect(isLastTab("ghost")).toBe(false);
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    expect(isLastTab("t1")).toBe(false);
  });

  it("confirmAndCloseApp: 用户取消 → 不 drain 不 requestAppClose,tab 保留", async () => {
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    installRealShellAliveSetter();
    const { appendHistory } = mockCloseTabCoreIPC();
    const requestAppClose = vi
      .spyOn(tauriModule, "requestAppClose")
      .mockResolvedValue();
    const { confirmAndCloseApp } = await import("../terminalTabs");

    const p = confirmAndCloseApp();
    // askConfirm 同步挂起 modal(app 级措辞,不是 tab 级)
    expect(getCurrentConfirm()).not.toBeNull();
    expect(getCurrentConfirm()!.message).toContain("退出 kaya");
    resolveConfirm(false);
    await p;

    expect(requestAppClose).not.toHaveBeenCalled();
    expect(appendHistory).not.toHaveBeenCalled();
    expect(useStore.getState().terminal.tabs).toHaveLength(1);
  });

  it("confirmAndCloseApp: 用户 OK → drain(merge alive pane)+ requestAppClose,tab 保留在 store", async () => {
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    installRealShellAliveSetter();
    const { appendHistory } = mockCloseTabCoreIPC();
    const requestAppClose = vi
      .spyOn(tauriModule, "requestAppClose")
      .mockResolvedValue();
    const { confirmAndCloseApp } = await import("../terminalTabs");

    const p = confirmAndCloseApp();
    expect(getCurrentConfirm()).not.toBeNull();
    resolveConfirm(true);
    await p;

    // drainBeforeClose 合并 alive pane 的 HISTFILE
    expect(appendHistory).toHaveBeenCalledWith("t1");
    expect(requestAppClose).toHaveBeenCalledTimes(1);
    // tab 不移除 —— 与红 X 关窗一致:下次启动 restore(同红 X 语义)。
    expect(useStore.getState().terminal.tabs).toHaveLength(1);
  });

  it("confirmAndCloseApp: finally 里 reset keyboard-close-pending(cancel 也清)", async () => {
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    installRealShellAliveSetter();
    mockCloseTabCoreIPC();
    vi.spyOn(tauriModule, "requestAppClose").mockResolvedValue();
    const { confirmAndCloseApp } = await import("../terminalTabs");

    // ⌘W 入口在弹 confirm 前已 mark;cancel 后必须立刻清(round-91 同款语义),
    // 否则 200ms 窗口内改点 X 会被误按 ⌘W 拦截。
    tauriModule.markKeyboardClosePending();
    expect(tauriModule.isKeyboardClosePending()).toBe(true);
    const p = confirmAndCloseApp();
    resolveConfirm(false);
    await p;
    expect(tauriModule.isKeyboardClosePending()).toBe(false);
  });
});

// ─── Task 6 (2026-11-12): PTY 输出端到端背压(parser credit)────────────────
//
// Rust 侧每帧 data 输出带单调 seq + 原始字节数 raw_bytes,emit 前在共享
// 台账预留信用;前端 parser 完成(onParsed)后经 shell_output_ack 按精确
// 范围归还,consumer 重载经 shell_output_reset 整会话清账。这里的 RED
// 用例锁定 JS 所有权:入队即 lease、解析完成才 ACK、淘汰/EOF/失败路径
// 的 finalize 语义,以及绝不伪造 ACK 长度。
describe("Task 6 — parser credit(shell:output seq/raw_bytes + ACK/reset)", () => {
  let capturedHandler:
    | ((p: {
        session_id: string;
        kind: string;
        data: string;
        seq?: string;
        raw_bytes?: string;
      }) => void)
    | null = null;
  let ackMock: Mock;
  let resetMock: Mock;
  let closeShellMock: Mock;
  let resetReleases: Array<(receipt: { reset_watermark: string | null }) => void> = [];

  async function installCreditRouter() {
    __resetShellOutputListenerForTests();
    const terminalTabs = await import("../terminalTabs");
    terminalTabs.__testResetShellOutputRouterForTests();
    terminalTabs.__resetParserCreditForTests();
    terminalTabs.__resetPendingOutputForTests();
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
      async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
        capturedHandler = h as typeof capturedHandler;
        return () => {};
      },
    );
    ackMock = vi.spyOn(tauriModule, "shellOutputAck").mockResolvedValue();
    resetReleases = [];
    resetMock = vi
      .spyOn(tauriModule, "shellOutputReset")
      .mockImplementation(
        () =>
          new Promise<{ reset_watermark: string | null }>((r) => {
            resetReleases.push(r);
          }),
      );
    closeShellMock = vi
      .spyOn(tauriModule, "closeShellSession")
      .mockResolvedValue();
    await terminalTabs.installShellOutputRouter();
    return terminalTabs;
  }

  /** 依次 resolve 全部未决 reset(多个会话各持一个;首帧 seq1 已清账)。 */
  async function releaseAllResets() {
    for (const r of resetReleases) r({ reset_watermark: "1" });
    resetReleases = [];
    await new Promise((r) => setTimeout(r, 0));
  }

  beforeEach(async () => {
    capturedHandler = null;
    resetReleases = [];
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  /** 构造带 credit 元数据的 wire 帧。 */
  const frame = (sessionId: string, seq: number, body: string) => {
    const bytes = new TextEncoder().encode(body).length;
    return {
      session_id: sessionId,
      kind: "stdout",
      data: utf8(body),
      seq: String(seq),
      raw_bytes: String(bytes),
    };
  };

  // wrapper 形状:shellOutputReset(sessionId, consumerId) /
  // shellOutputAck(sessionId, consumerId, ranges) —— 位置参数。
  const resetCall = (index: number) =>
    resetMock.mock.calls[index] as [string, string];
  const ackCall = (index: number) =>
    ackMock.mock.calls[index] as [
      string,
      string,
      Array<{ start_seq: string; end_seq: string; raw_bytes: string }>,
    ];

  it("首帧到达即 lease:发出 reset 设定 consumer,入队本身不产生 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", { write: (d) => writes.push(d) });

    capturedHandler!(frame("s1", 1, "abc"));
    expect(resetMock).toHaveBeenCalledTimes(1);
    const [resetSid, resetConsumer] = resetCall(0);
    expect(resetSid).toBe("s1");
    expect(typeof resetConsumer).toBe("string");
    expect(resetConsumer.length).toBeGreaterThan(0);
    // 入队/emit 都不是消费:reset 未决前不得发 ACK。
    expect(ackMock).not.toHaveBeenCalled();
  });

  it("flush 后 onParsed 完成 → 按精确范围 ACK(原始字节和,十进制字符串)", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (d, onParsed) => {
        writes.push(d);
        if (onParsed) parsed.push(onParsed);
      },
    });

    // 牺牲帧:frame1 触发 reset;其 lease 归 reset 清账(协议:reset
    // 恰好归还一次)。resolve 后再到的 frame2/3 由 ACK 归还。
    capturedHandler!(frame("s1", 1, "ab"));
    // 显式 flush 首帧:reset await 是真实 macrotask,完整套件负载下
    // rAF 合帧窗可能在此期间合法触发(单文件 fast 路径下不触发,
    // T11 证据:writes 变 ["ab","cdef"])。合帧窗口的调度时机不是
    // 协议不变量 —— 测试显式控制,再分别验证两段语义。
    terminalTabs.__flushPendingOutputForTests();
    expect(writes.map(dec)).toEqual(["ab"]);
    expect(parsed).toHaveLength(1);
    await releaseAllResets();
    capturedHandler!(frame("s1", 2, "cd"));
    capturedHandler!(frame("s1", 3, "ef"));
    terminalTabs.__flushPendingOutputForTests();
    // 输出顺序与合帧边界:首帧单独写,frame2/3 合并写;跨写拼接
    // 仍等于到达顺序,不放宽为任意顺序。
    expect(writes.map(dec)).toEqual(["ab", "cdef"]);
    expect(parsed).toHaveLength(2);
    // parser 未完成前不 ACK。
    expect(ackMock).not.toHaveBeenCalled();
    // 首帧 onParsed:reset 已清其 lease → 零 ACK。
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).not.toHaveBeenCalled();
    // frame2/3 的 onParsed:精确范围 ACK(原始字节和,十进制字符串)。
    parsed[1]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    const [ackSid, ackConsumer, ackRanges] = ackCall(0);
    expect(ackSid).toBe("s1");
    expect(ackConsumer).toBe(resetCall(0)[1]);
    expect(ackRanges).toEqual([{ start_seq: "2", end_seq: "3", raw_bytes: "4" }]);
    // 本地 outstanding 已清零(对账口径)。
    const st = terminalTabs.__parserCreditStateForTests("s1");
    expect(st.outstanding).toBe(0);
  });

  it("reset 回执前的 post-reset 新帧不被清账:解析后只 ACK 水位后的 seq", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "a"));
    terminalTabs.__flushPendingOutputForTests();
    // Rust 已执行 reset(watermark=1)并继续 emit seq2/3,但 IPC 回执
    // 尚未回到 WebView;这两个新 lease 必须跨回执保留。
    capturedHandler!(frame("s1", 2, "bc"));
    capturedHandler!(frame("s1", 3, "de"));
    terminalTabs.__flushPendingOutputForTests();
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(3);
    resetReleases[0]!({
      reset_watermark: "1",
    });
    resetReleases = [];
    await new Promise((r) => setTimeout(r, 0));
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(2);
    for (const cb of parsed) cb();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "3", raw_bytes: "4" }]);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
  });

  it("parser 先于 reset 回执完成:旧新混批在发送时剔除水位内 seq", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "a"));
    capturedHandler!(frame("s1", 2, "bc"));
    capturedHandler!(frame("s1", 3, "de"));
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(1);
    parsed[0]!();
    expect(ackMock).not.toHaveBeenCalled();
    resetReleases[0]!({
      reset_watermark: "1",
    });
    resetReleases = [];
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "3", raw_bytes: "4" }]);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
  });

  it("水位内旧帧晚于 reset 回执到达:仍写终端但不重新占 lease 或参与混批 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (d, onParsed) => {
        writes.push(d);
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "a"));
    terminalTabs.__flushPendingOutputForTests();
    // seq2 已在 Rust reset 前预留并清账,但其事件晚于回执才到。
    resetReleases[0]!({
      reset_watermark: "2",
    });
    resetReleases = [];
    await new Promise((r) => setTimeout(r, 0));
    capturedHandler!(frame("s1", 2, "old"));
    capturedHandler!(frame("s1", 3, "new"));
    terminalTabs.__flushPendingOutputForTests();
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(1);
    for (const cb of parsed) cb();
    await new Promise((r) => setTimeout(r, 0));
    expect(writes.map(dec).join("")).toBe("aoldnew");
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "3", end_seq: "3", raw_bytes: "3" }]);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
  });

  it("重复 onParsed 不产生额外信用(duplicate callback 幂等)", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "pre"));
    // 显式控制首帧 flush(reset await 是真实 macrotask,rAF 窗口
    // 调度时机不是协议不变量,同上个用例)。
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(1);
    await releaseAllResets();
    capturedHandler!(frame("s1", 2, "x"));
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(2);
    // 首帧 onParsed(reset 清账)→ 零 ACK。
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).not.toHaveBeenCalled();
    // frame2 的 onParsed 重复触发不产生额外信用。
    parsed[1]!();
    parsed[1]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "2", raw_bytes: "1" }]);
  });

  it("reset 未决的解析不发送 stale ACK;resolve 后新帧正常 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    terminalTabs.__flushPendingOutputForTests();
    parsed[0]!(); // reset 仍未决
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).not.toHaveBeenCalled();
    await releaseAllResets();
    expect(ackMock).not.toHaveBeenCalled();
    capturedHandler!(frame("s1", 2, "y"));
    terminalTabs.__flushPendingOutputForTests();
    parsed[1]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "2", raw_bytes: "1" }]);
  });

  it("no-writer fallback:入队持 lease 不发 ACK,writer 注册 drain + onParsed 后 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    // 第一帧触发 reset(其 lease 归 reset 清账 —— 协议:reset 恰好
    // 归还一次);resolve 后第二帧起 lease 由 ACK 归还。
    capturedHandler!(frame("s1", 1, "first"));
    await releaseAllResets();
    // 先不给 writer:第二帧进 scrollbackBuffer(lease 在 reset 之后)。
    capturedHandler!(frame("s1", 2, "hello"));
    expect(ackMock).not.toHaveBeenCalled();
    // writer 注册:scheduleXtermDrain(rAF)drain buffer 并写入。
    const parsed: Array<() => void> = [];
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (d, onParsed) => {
        writes.push(d);
        if (onParsed) parsed.push(onParsed);
      },
    });
    // rAF drain:轮询代替固定 sleep(避免 CI 调度抖动)。
    for (let i = 0; i < 100 && writes.length === 0; i++) {
      await new Promise((r) => setTimeout(r, 5));
    }
    expect(writes.length).toBeGreaterThan(0);
    expect(ackMock).not.toHaveBeenCalled();
    for (const cb of parsed) cb();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([
      { start_seq: "2", end_seq: "2", raw_bytes: "5" },
    ]);
  });

  it("有界淘汰(drop-oldest)实际丢弃的帧 finalize:为被淘汰帧发 ACK,存活帧保持 lease", async () => {
    const terminalTabs = await installCreditRouter();
    terminalTabs.__setLiveBufferByteCapForTests(16);
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    // 第一帧触发 reset 并 resolve;之后每帧 8B lease 归 ACK。
    capturedHandler!(frame("s1", 1, "12345678"));
    await releaseAllResets();
    // 无 writer:全部进 buffer。cap 16B:f2 → 16 ≤ 16;f3 → 24 > 16
    // 淘汰 f1(reset 已清其 lease,不 ACK);f4 → 24 > 16 淘汰 f2
    // (post-reset lease → ACK 精确归还)。
    for (let i = 2; i <= 4; i++) {
      capturedHandler!(frame("s1", i, "12345678"));
    }
    // 被淘汰的帧被 finalize(ACK),且只为被淘汰的发。
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[0]).toBe("s1");
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "2", raw_bytes: "8" }]);
    // 存活帧(f3/f4)继续持有 lease。
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(2);
  });

  it("base64 解码失败/raw_bytes 不匹配:可见失败并精确关闭该 session,不伪造 ACK 长度", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", { write: (d) => writes.push(d) });
    // raw_bytes 声明 99,实际解码 3B → 无效内部帧。
    capturedHandler!({
      session_id: "s1",
      kind: "stdout",
      data: utf8("abc"),
      seq: "1",
      raw_bytes: "99",
    });
    await new Promise((r) => setTimeout(r, 0));
    expect(closeShellMock).toHaveBeenCalledWith("s1");
    expect(ackMock).not.toHaveBeenCalled();
    const st = terminalTabs.__parserCreditStateForTests("s1");
    expect(st.failed).toBe(true);
    expect(writes).toHaveLength(0);
  });

  it("Rust u64 拒收的 seq / raw_bytes 形态(0x / 指数 / 空白 / 负号 / 下划线 / 非 ASCII 数字)精确关闭,不发明信用", async () => {
    const terminalTabs = await installCreditRouter();
    const cases = [
      { sid: "s-hex", seq: "0x10", raw: "3", body: "abc" },
      { sid: "s-exp", seq: "1e3", raw: "3", body: "abc" },
      { sid: "s-space", seq: " 1", raw: "3", body: "abc" },
      { sid: "s-trailing-space", seq: "1 ", raw: "3", body: "abc" },
      { sid: "s-neg", seq: "-1", raw: "3", body: "abc" },
      { sid: "s-neg-zero", seq: "-0", raw: "3", body: "abc" },
      { sid: "s-underscore", seq: "1_0", raw: "3", body: "abc" },
      { sid: "s-double-plus", seq: "++1", raw: "3", body: "abc" },
      { sid: "s-empty", seq: "", raw: "3", body: "abc" },
      { sid: "s-non-ascii", seq: "١", raw: "3", body: "abc" },
      { sid: "s-raw-exp", seq: "1", raw: "1e1", body: "0123456789" },
      { sid: "s-raw-neg", seq: "1", raw: "-3", body: "abc" },
      // seq 语义从 1 起:+0 / 0 仍然非法。
      { sid: "s-plus-zero", seq: "+0", raw: "3", body: "abc" },
      { sid: "s-zero", seq: "0", raw: "3", body: "abc" },
      // 超出 JS 安全整数(含 Number 精度塌陷后「看起来安全」的形态)。
      { sid: "s-above-safe", seq: "9007199254740992", raw: "3", body: "abc" },
      { sid: "s-precision-collapse", seq: "9007199254740993", raw: "3", body: "abc" },
      { sid: "s-too-long", seq: "12345678901234567890", raw: "3", body: "abc" },
    ];
    for (const c of cases) {
      capturedHandler!({
        session_id: c.sid,
        kind: "stdout",
        data: utf8(c.body),
        seq: c.seq,
        raw_bytes: c.raw,
      });
    }
    await new Promise((r) => setTimeout(r, 0));
    // 绝不发明 ACK 长度:每个形态都按无效内部帧精确关闭该 session。
    expect(ackMock).not.toHaveBeenCalled();
    expect(closeShellMock.mock.calls.map((call) => call[0]).sort()).toEqual(
      cases.map((c) => c.sid).sort(),
    );
    for (const c of cases) {
      expect(terminalTabs.__parserCreditStateForTests(c.sid)).toEqual({
        outstanding: 0,
        resetDone: false,
        failed: true,
      });
    }
  });

  it("parser 失败后精确 pane 落 dead 可重连,后续 EOF 不再走用户 exit 确认(僵尸 pane 回归)", async () => {
    // React 级同路径(真实确认框 / confirmAndCloseApp / 重连按钮)另见
    // `src/lib/__tests__/useTerminalTabs.test.tsx` 的同名 describe;这里锁
    // router 状态机本身与 credit 台账隔离。
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    installRealShellAliveSetter();
    // useTerminalTabs 挂载后的真实 EOF 入口:弹 confirmClosePane /
    // confirmAndCloseApp。用户取消后 store 里就成了「活 pane + 死 PTY」,
    // 既不可重连也不会自愈 —— 必须完全不走到这里。
    const eofHook = vi.fn();
    terminalTabs.setCloseOnEofHook(eofHook);
    terminalTabs.setActiveXtermRef("t1", { write: () => {} });
    terminalTabs.setActiveXtermRef("t2", { write: () => {} });
    try {
      // 无效内部帧 → failParserSession 精确关闭 s1。
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("abc"),
        seq: "0x1",
        raw_bytes: "3",
      });
      await new Promise((r) => setTimeout(r, 0));
      expect(closeShellMock).toHaveBeenCalledWith("s1");
      // PTY 侧随后照例发 EOF(真实 dispatcher 在 master 关闭时必发)。
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));

      expect(eofHook, "parser 失败不是用户 exit,不得弹关闭 / 退出确认").not.toHaveBeenCalled();
      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.find((t) => t.id === "t1")!.panes["t1"]).toMatchObject({
        status: "dead",
        sessionId: "",
      });
      // 精确隔离:另一个 pane / 会话完全不受影响。
      expect(tabs.find((t) => t.id === "t2")!.panes["t2"]).toMatchObject({
        status: "alive",
        sessionId: "s2",
      });
      expect(terminalTabs.__parserCreditStateForTests("s2").failed).toBe(false);

      // dead 是既有「可重连」语义:reconnect 翻回 pending 交给 D1。
      const { reconnectShell } = await import("../reconnect");
      const result = await reconnectShell("t1");
      expect(result.ok).toBe(true);
      expect(
        useStore.getState().terminal.tabs.find((t) => t.id === "t1")!.panes["t1"],
      ).toMatchObject({ status: "pending", sessionId: "" });
    } finally {
      terminalTabs.setCloseOnEofHook(null);
    }
  });

  it("parser 失败于最后一个 pane:不弹退出确认,tab 保留可重连且 shellAlive 归 false", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    installRealShellAliveSetter();
    const eofHook = vi.fn();
    terminalTabs.setCloseOnEofHook(eofHook);
    terminalTabs.setActiveXtermRef("t1", { write: () => {} });
    try {
      terminalTabs.reportParserWriteFailure("s1");
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));

      expect(eofHook).not.toHaveBeenCalled();
      expect(useStore.getState().terminal.tabs).toHaveLength(1);
      expect(useStore.getState().terminal.tabs[0]!.panes["t1"]).toMatchObject({
        status: "dead",
        sessionId: "",
      });
      // 没有任何 pane 还持有 session → 全局离线(与 boot 初值同语义)。
      expect(useStore.getState().shellAlive).toBe(false);
    } finally {
      terminalTabs.setCloseOnEofHook(null);
    }
  });

  it("Rust u64 接受的形态(01 / +1 / +01 / 00)照常 lease 并规范化 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    // 每个形态独立会话(避免同 seq 覆盖 lease)各自一个 pane。
    seedTabs(
      [
        { id: "t-plus", sessionId: "s-plus", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t-leading", sessionId: "s-leading", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
        { id: "t-both", sessionId: "s-both", title: "C", cwd: "~", hasForeground: false, status: "alive", createdAt: 3 },
        { id: "t-zero", sessionId: "s-zero", title: "D", cwd: "~", hasForeground: false, status: "alive", createdAt: 4 },
      ],
      "t-plus",
    );
    const parsed: Array<() => void> = [];
    for (const paneId of ["t-plus", "t-leading", "t-both", "t-zero"]) {
      terminalTabs.setActiveXtermRef(paneId, {
        write: (_d, onParsed) => {
          if (onParsed) parsed.push(onParsed);
        },
      });
    }
    capturedHandler!({ session_id: "s-plus", kind: "stdout", data: utf8("abc"), seq: "+1", raw_bytes: "3" });
    capturedHandler!({ session_id: "s-leading", kind: "stdout", data: utf8("abc"), seq: "01", raw_bytes: "03" });
    capturedHandler!({ session_id: "s-both", kind: "stdout", data: utf8("abc"), seq: "+01", raw_bytes: "+3" });
    capturedHandler!({ session_id: "s-zero", kind: "stdout", data: "", seq: "1", raw_bytes: "00" });
    await new Promise((r) => setTimeout(r, 0));
    // 一个都不关闭,各自持一帧 lease。
    expect(closeShellMock).not.toHaveBeenCalled();
    for (const sid of ["s-plus", "s-leading", "s-both", "s-zero"]) {
      expect(terminalTabs.__parserCreditStateForTests(sid).outstanding).toBe(1);
      expect(terminalTabs.__parserCreditStateForTests(sid).failed).toBe(false);
    }
    // reset 水位 0:不归还任何 lease。
    for (const r of resetReleases) r({ reset_watermark: "0" });
    resetReleases = [];
    await new Promise((r) => setTimeout(r, 0));
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(4);
    for (const fire of parsed) fire();
    await new Promise((r) => setTimeout(r, 0));
    // ACK 只发明规范化十进制(不带 + / 前导零),raw_bytes 为精确和。
    const acked = new Map(
      ackMock.mock.calls.map((call) => {
        const [sid, , ranges] = call as [
          string,
          string,
          Array<{ start_seq: string; end_seq: string; raw_bytes: string }>,
        ];
        return [sid, ranges] as const;
      }),
    );
    expect(acked.get("s-plus")).toEqual([{ start_seq: "1", end_seq: "1", raw_bytes: "3" }]);
    expect(acked.get("s-leading")).toEqual([{ start_seq: "1", end_seq: "1", raw_bytes: "3" }]);
    expect(acked.get("s-both")).toEqual([{ start_seq: "1", end_seq: "1", raw_bytes: "3" }]);
    expect(acked.get("s-zero")).toEqual([{ start_seq: "1", end_seq: "1", raw_bytes: "0" }]);
  });

  it("reset 回执的 reset_watermark 与 Rust 同口径:接受 +01(按水位 1 清账)", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "ab"));
    // Rust 的 u64 解析接受单个 + 与前导零 —— 水位 1 归还 seq1。
    resetReleases[0]!({ reset_watermark: "+01" });
    await new Promise((r) => setTimeout(r, 0));
    expect(terminalTabs.__parserCreditStateForTests("s1").resetDone).toBe(true);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(1);
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).not.toHaveBeenCalled();
  });

  it("reset 回执的 reset_watermark 拒收 0x 形态:按 reset 失败处理(不放行 ACK)", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "ab"));
    resetReleases[0]!({ reset_watermark: "0x2" });
    await new Promise((r) => setTimeout(r, 0));
    // 非法水位不得被当成有效水位:reset 视为未成功(下一帧可重试)。
    expect(terminalTabs.__parserCreditStateForTests("s1").resetDone).toBe(false);
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(1);
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).not.toHaveBeenCalled();
  });

  it("同一 flush 跨 reconnect 多代 session:parser-fail 逐个精确关闭全部涉及会话", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s-old", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    // 旧 session 的帧还在合帧窗口里;同一 pane 重连换成新 session,
    // 新帧与旧帧被合并进同一次 xterm write(同一个 onParsed)。
    capturedHandler!(frame("s-old", 1, "aa"));
    useStore.getState().setTerminalTabs(
      useStore.getState().terminal.tabs.map((t) => ({
        ...t,
        panes: { ...t.panes, t1: { ...t.panes["t1"]!, sessionId: "s-new" } },
      })),
    );
    capturedHandler!(frame("s-new", 1, "bb"));
    terminalTabs.__flushPendingOutputForTests("t1");
    expect(parsed).toHaveLength(1);
    const hook = (globalThis as Record<string, unknown>).__yhXtermParseFail as (
      err: unknown,
      cb: unknown,
    ) => void;
    hook(new Error("boom"), parsed[0]);
    await new Promise((r) => setTimeout(r, 0));
    // 只关闭本次涉及的全部 session —— 旧实现只关 seqEntries[0] 那一代。
    expect(closeShellMock.mock.calls.map((call) => call[0]).sort()).toEqual(["s-new", "s-old"]);
  });

  it("eof:本地 outstanding 直接丢弃(由 Rust EOF 清账),不发 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", { write: (d) => writes.push(d) });
    capturedHandler!(frame("s1", 1, "ab"));
    capturedHandler!(frame("s1", 2, "cd"));
    await releaseAllResets();
    // 不 flush、不 onParsed,eof 到达。
    capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).not.toHaveBeenCalled();
    const st = terminalTabs.__parserCreditStateForTests("s1");
    expect(st.outstanding).toBe(0);
  });

  it("unknown-session orphan 淘汰:为被淘汰 session 的 post-reset 帧精确 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    terminalTabs.__setPendingChunksMaxOrphanSessionsForTests(2);
    // s-orphan-1 的 seq1 由 reset 清账;seq2 是 reset 后的有效 lease。
    capturedHandler!(frame("s-orphan-1", 1, "a"));
    await releaseAllResets();
    capturedHandler!(frame("s-orphan-1", 2, "b"));
    // 第三个未知 session 进入时触发最老(s-orphan-1)淘汰,只为未被
    // reset 清理的 seq2 归还信用。
    capturedHandler!(frame("s-orphan-2", 1, "c"));
    capturedHandler!(frame("s-orphan-3", 1, "d"));
    await releaseAllResets();
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[0]).toBe("s-orphan-1");
    expect(ackCall(0)[2]).toEqual([
      { start_seq: "2", end_seq: "2", raw_bytes: "1" },
    ]);
    // 未淘汰的 orphan 其首帧 lease 已被各自 reset 清账(outstanding 0)。
    expect(terminalTabs.__parserCreditStateForTests("s-orphan-2").outstanding).toBe(0);
    // 被淘汰会话的本地状态已整体丢弃。
    expect(terminalTabs.__parserCreditStateForTests("s-orphan-1").outstanding).toBe(0);
  });

  it("新会话(reconnect 新 sessionId)与旧会话 credit 状态互不影响", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const writes: Uint8Array[] = [];
    terminalTabs.setActiveXtermRef("t1", { write: (d) => writes.push(d) });
    capturedHandler!(frame("s1", 1, "old"));
    // 未 flush 未 ACK 时 pane 重连:新 session 的帧独立 lease/reset。
    useStore.getState().setTerminalTabs(
      useStore.getState().terminal.tabs.map((t) => ({
        ...t,
        panes: { ...t.panes, t1: { ...t.panes["t1"]!, sessionId: "s2" } },
      })),
    );
    capturedHandler!(frame("s2", 1, "new"));
    expect(resetMock).toHaveBeenCalledTimes(2);
    expect(resetCall(1)[0]).toBe("s2");
    // 旧会话的 outstanding 仍在(等 EOF/close 清账),新会话独立累计。
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(1);
    expect(terminalTabs.__parserCreditStateForTests("s2").outstanding).toBe(1);
  });

  // ── 2026-11-15 #187:结构性 ACK 被拒时不得永久丢信用 ────────────────
  //
  // 根因:finalizeParsedSeqs 先删本地 lease 再发 ACK,Rust 对结构性
  // malformed 整单零释放,前端 catch 只计数 —— 预算漂移时该会话的信用
  // 永久丢失并最终停住输出。结构性拒绝是「无法对账」:按精确 session
  // 走失败关闭(closeShellSession 让 Rust 清台账并唤醒等待者)。
  it("结构性 ACK 拒绝:精确关闭该会话并停止再 ACK,其它会话不受影响", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    const parsed: Array<() => void> = [];
    const writes: Record<string, string[]> = { t1: [], t2: [] };
    for (const paneId of ["t1", "t2"]) {
      terminalTabs.setActiveXtermRef(paneId, {
        write: (d, onParsed) => {
          writes[paneId]!.push(dec(d));
          if (onParsed) parsed.push(onParsed);
        },
      });
    }
    capturedHandler!(frame("s1", 1, "a"));
    capturedHandler!(frame("s2", 1, "b"));
    terminalTabs.__flushPendingOutputForTests();
    await releaseAllResets();
    // Rust 只对 s1 返回结构性固定短码(字节和对不上),整单零释放;
    // s2 的 ACK 照常成功。
    ackMock.mockImplementation(async (sessionId: string) => {
      if (sessionId === "s1") throw "ack_range_byte_sum_mismatch";
    });
    capturedHandler!(frame("s1", 2, "cd"));
    capturedHandler!(frame("s2", 2, "ef"));
    terminalTabs.__flushPendingOutputForTests();
    for (const cb of parsed) cb();
    await new Promise((r) => setTimeout(r, 0));
    // 只关闭被结构性拒绝的会话;另一会话继续正常工作。
    expect(closeShellMock.mock.calls.map((call) => call[0])).toEqual(["s1"]);
    expect(terminalTabs.__parserCreditStateForTests("s1").failed).toBe(true);
    expect(terminalTabs.__parserCreditStateForTests("s2").failed).toBe(false);
    ackMock.mockClear();
    closeShellMock.mockClear();
    parsed.length = 0;
    // 已失败关闭的会话不再 lease、不再写屏、不再发 ACK(信用由 Rust
    // close 清账);不是「继续计数然后等预算慢慢漏光」。
    capturedHandler!(frame("s1", 3, "gh"));
    terminalTabs.__flushPendingOutputForTests();
    expect(writes.t1).toEqual(["a", "cd"]);
    expect(parsed).toHaveLength(0);
    expect(ackMock).not.toHaveBeenCalled();
    expect(closeShellMock).not.toHaveBeenCalled();
  });

  it("wire 解析层结构性拒绝(ack_malformed_*):同样精确关闭该会话,不发明 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    // Rust 的 `parse_ack_ranges_wire` 在台账之前就拒了(Err + 零释放):
    // 与 parser_credit 的形状码同属「无法对账」,必须精确关闭。
    ackMock.mockRejectedValueOnce("ack_malformed_raw_bytes");
    capturedHandler!(frame("s1", 2, "y"));
    terminalTabs.__flushPendingOutputForTests();
    parsed.at(-1)!();
    await new Promise((r) => setTimeout(r, 0));
    expect(closeShellMock.mock.calls.map((call) => call[0])).toEqual(["s1"]);
    expect(terminalTabs.__parserCreditStateForTests("s1").failed).toBe(true);
    ackMock.mockClear();
    parsed.length = 0;
    capturedHandler!(frame("s1", 3, "z"));
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(0);
    expect(ackMock).not.toHaveBeenCalled();
  });

  it("transient ACK 传输失败(非结构性):只计数,不关闭会话,后续消费照常 ACK", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    // IPC / transport 层失败(通道关闭、WebView 忙)不是协议判决:
    // 绝不因发送失败野蛮关闭一个健康会话。
    ackMock.mockRejectedValueOnce("ipc transport closed");
    capturedHandler!(frame("s1", 2, "y"));
    terminalTabs.__flushPendingOutputForTests();
    parsed.at(-1)!();
    await new Promise((r) => setTimeout(r, 0));
    expect(closeShellMock).not.toHaveBeenCalled();
    expect(terminalTabs.__parserCreditStateForTests("s1").failed).toBe(false);
    // 下一帧的消费仍走同一会话并成功 ACK。
    ackMock.mockClear();
    capturedHandler!(frame("s1", 3, "z"));
    terminalTabs.__flushPendingOutputForTests();
    parsed.at(-1)!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "3", end_seq: "3", raw_bytes: "1" }]);
    expect(closeShellMock).not.toHaveBeenCalled();
  });

  // 合成场景:两端预算**漂移**时(前端租出的 lease 多于 Rust 每会话帧
  // 预算)拆包仍必须把整单压在 per_session_frames 以内。生产预算下
  // Rust 台账同一上限最多 1024 个 outstanding,因此线上拿不到 1100 帧
  // 的整单 —— 这里锁的是防御性拆包,不是可达路径(边界见下一个用例)。
  it("单次 finalize 的 ACK 整单总帧数不超过 Rust per_session_frames(漂移合成场景)", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    parsed.length = 0;
    // 同一次 flush 合并 1100 帧(1B/帧)—— 超过 Rust 每会话帧预算。
    // 拆包必须按 Rust 整单预算(条数 / 总帧数)切分,否则 Rust 以
    // 结构性 malformed 整单零释放。
    for (let seq = 2; seq <= 1101; seq++) {
      capturedHandler!(frame("s1", seq, "a"));
    }
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(1);
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock.mock.calls.length).toBeGreaterThanOrEqual(2);
    let frames = 0;
    for (let i = 0; i < ackMock.mock.calls.length; i++) {
      const ranges = ackCall(i)[2];
      expect(ranges.length).toBeLessThanOrEqual(1024);
      let callFrames = 0;
      for (const range of ranges) {
        const span = Number(range.end_seq) - Number(range.start_seq) + 1;
        expect(span).toBeLessThanOrEqual(1024);
        // 每 range 的 raw_bytes 是 1B/帧的精确和。
        expect(Number(range.raw_bytes)).toBe(span);
        callFrames += span;
      }
      expect(callFrames).toBeLessThanOrEqual(1024);
      frames += callFrames;
    }
    // 全部 1100 帧都被归还,一帧不漏;拆包按预算切在 1024 帧处。
    expect(frames).toBe(1100);
    expect(ackMock.mock.calls.length).toBe(2);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "1025", raw_bytes: "1024" }]);
    expect(ackCall(1)[2]).toEqual([{ start_seq: "1026", end_seq: "1101", raw_bytes: "76" }]);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
  });

  // 2026-11-16 复审:拆包的首批若被判结构性 malformed(Rust 整单零释放),
  // 该会话已在 catch 里失败关闭 —— 后续批次不得再各发一次"无人认领"的 ACK。
  // 同样是预算漂移合成场景:生产台账每会话 ≤1024 帧,一次 finalize 拿不到
  // 1101 帧的整单,所以这里锁的是防御性拆包,不是可达路径。
  it("预算漂移:首批结构性 ACK 拒绝后不再发后续批次,也不重复 close", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    parsed.length = 0;
    ackMock.mockRejectedValue("ack_range_byte_sum_mismatch");
    for (let seq = 2; seq <= 1101; seq++) {
      capturedHandler!(frame("s1", seq, "a"));
    }
    terminalTabs.__flushPendingOutputForTests();
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    // 只有首批真正发起 IPC;被判结构性后该会话已失败关闭,第二批不再发。
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(closeShellMock.mock.calls.map((call) => call[0])).toEqual(["s1"]);
    expect(terminalTabs.__parserCreditStateForTests("s1").failed).toBe(true);
    // 信用由 Rust close 清账,不在本地伪造第二次归还。
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
    // 后续消费同样不再发 ACK、不再重复 close。
    ackMock.mockClear();
    closeShellMock.mockClear();
    parsed.length = 0;
    capturedHandler!(frame("s1", 1102, "b"));
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(0);
    expect(ackMock).not.toHaveBeenCalled();
    expect(closeShellMock).not.toHaveBeenCalled();
  });

  // 对照:transient IPC / transport 失败不是协议判决,拆包的后续批次照常发,
  // 会话也不关闭(否则一次通道抖动就会打死健康会话的信用)。
  it("预算漂移:首批 transient 传输失败只计数,后续批次照常发完且不关闭会话", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    parsed.length = 0;
    ackMock.mockRejectedValueOnce("ipc transport closed");
    for (let seq = 2; seq <= 1101; seq++) {
      capturedHandler!(frame("s1", seq, "a"));
    }
    terminalTabs.__flushPendingOutputForTests();
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(2);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "1025", raw_bytes: "1024" }]);
    expect(ackCall(1)[2]).toEqual([{ start_seq: "1026", end_seq: "1101", raw_bytes: "76" }]);
    expect(closeShellMock).not.toHaveBeenCalled();
    expect(terminalTabs.__parserCreditStateForTests("s1").failed).toBe(false);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
  });

  // 真实可覆盖的边界:一次消费正好 1024 帧(等于 Rust 每会话帧预算)
  // 必须**一单**放行,且多字节帧的 raw_bytes 是**原始帧字节**的精确和
  // (不是 UTF-16 长度)。跨过 1024 的拆单只在预算漂移时才会出现,由上方
  // 合成用例覆盖,这里不暗示生产可达。
  it("1024 帧多字节帧的单次 ACK:一单放行且 raw_bytes 为原始字节精确和", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    parsed.length = 0;
    // 1024 帧 × 3B(「中」= 3 UTF-8 字节)= 3072B,单次消费。
    for (let seq = 2; seq <= 1025; seq++) {
      capturedHandler!(frame("s1", seq, "中"));
    }
    terminalTabs.__flushPendingOutputForTests();
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    // 1024 帧整单放行:一单、一个 range、字节 = 1024×3。
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[2]).toEqual([{ start_seq: "2", end_seq: "1025", raw_bytes: "3072" }]);
    expect(terminalTabs.__parserCreditStateForTests("s1").outstanding).toBe(0);
  });

  // ── 2026-11-21 Task 4(minor-issues 237/268):终端失败精确关闭与有界回收 ──
  //
  // 1) `{message: "ack_range_reversed"}` 普通对象是防御性 IPC wire 兼容
  //    形态:与 string/Error 逐字同权(只认对象自身 string message 的 own
  //    data descriptor,不触发 accessor、不按前缀/trim 扩大);
  // 2) failParserSession 复用 EOF fallback 的有界回收 owner(同 id 去重、
  //    固定 1s/3s backoff、3 次封顶),dead-flip 仍同步先行,最终失败诊断
  //    分清 parser/EOF,旧 EOF tag 与计数口径不变。

  it("Task 4: 结构性 ACK 拒绝的 {message} 对象形态:精确关闭该会话,pane dead 可重连,健康会话不受影响", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [
        { id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 },
        { id: "t2", sessionId: "s2", title: "B", cwd: "~", hasForeground: false, status: "alive", createdAt: 2 },
      ],
      "t1",
    );
    const parsed: Array<() => void> = [];
    for (const paneId of ["t1", "t2"]) {
      terminalTabs.setActiveXtermRef(paneId, {
        write: (_d, onParsed) => {
          if (onParsed) parsed.push(onParsed);
        },
      });
    }
    capturedHandler!(frame("s1", 1, "a"));
    capturedHandler!(frame("s2", 1, "b"));
    terminalTabs.__flushPendingOutputForTests();
    await releaseAllResets();
    // 某些传输层把 Rust 固定短码包成 {message: "..."} 普通对象(防御性
    // wire 兼容):必须与 string / Error 逐字同权,精确关闭 s1。
    ackMock.mockImplementation(async (sessionId: string) => {
      if (sessionId === "s1") throw { message: "ack_range_reversed" };
    });
    capturedHandler!(frame("s1", 2, "cd"));
    capturedHandler!(frame("s2", 2, "ef"));
    terminalTabs.__flushPendingOutputForTests();
    for (const cb of parsed) cb();
    await new Promise((r) => setTimeout(r, 0));
    // 受影响 pane dead 且清 sessionId(既有可重连语义);健康会话完全不受影响。
    expect(closeShellMock.mock.calls.map((call) => call[0])).toEqual(["s1"]);
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs.find((t) => t.id === "t1")!.panes["t1"]).toMatchObject({
      status: "dead",
      sessionId: "",
    });
    expect(tabs.find((t) => t.id === "t2")!.panes["t2"]).toMatchObject({
      status: "alive",
      sessionId: "s2",
    });
    expect(terminalTabs.__parserCreditStateForTests("s1").failed).toBe(true);
    expect(terminalTabs.__parserCreditStateForTests("s2").failed).toBe(false);
    ackMock.mockClear();
    closeShellMock.mockClear();
    parsed.length = 0;
    // 已失败会话不再 lease / 不再写屏 / 不再发 ACK、不再重复 close;
    // s2 的消费照常 ACK。
    capturedHandler!(frame("s1", 3, "gh"));
    capturedHandler!(frame("s2", 3, "z"));
    terminalTabs.__flushPendingOutputForTests();
    expect(parsed).toHaveLength(1);
    parsed[0]!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[0]).toBe("s2");
    expect(closeShellMock).not.toHaveBeenCalled();
  });

  it("Task 4: object message 的扩大形态(前后缀/空白/非白名单/accessor/非 string)只计数,绝不误关健康会话", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    const parsed: Array<() => void> = [];
    terminalTabs.setActiveXtermRef("t1", {
      write: (_d, onParsed) => {
        if (onParsed) parsed.push(onParsed);
      },
    });
    capturedHandler!(frame("s1", 1, "x"));
    await releaseAllResets();
    const accessorObj: object = {};
    Object.defineProperty(accessorObj, "message", {
      get: () => "ack_range_reversed",
    });
    const rejectionShapes: Array<{ shape: unknown; label: string }> = [
      { shape: { message: "ack_range_reversed " }, label: "尾部空白:不按 trim 扩大" },
      { shape: { message: "xack_range_reversed" }, label: "前缀:不按前缀扩大" },
      { shape: { message: "ipc transport closed" }, label: "非白名单文案" },
      { shape: { message: 42 }, label: "非 string message" },
      { shape: accessorObj, label: "accessor message:own data descriptor 之外" },
      { shape: ["ack_range_reversed"], label: "数组" },
      { shape: { code: "ack_range_reversed" }, label: "同码字但非 message 键" },
    ];
    let seq = 2;
    for (const { shape, label } of rejectionShapes) {
      ackMock.mockRejectedValueOnce(shape);
      capturedHandler!(frame("s1", seq, "y"));
      terminalTabs.__flushPendingOutputForTests();
      parsed.at(-1)!();
      await new Promise((r) => setTimeout(r, 0));
      expect(closeShellMock, label).not.toHaveBeenCalled();
      expect(terminalTabs.__parserCreditStateForTests("s1").failed, label).toBe(false);
      seq += 1;
    }
    // 会话继续正常工作:后续消费照常精确 ACK。
    ackMock.mockClear();
    capturedHandler!(frame("s1", seq, "z"));
    terminalTabs.__flushPendingOutputForTests();
    parsed.at(-1)!();
    await new Promise((r) => setTimeout(r, 0));
    expect(ackMock).toHaveBeenCalledTimes(1);
    expect(ackCall(0)[0]).toBe("s1");
    expect(ackCall(0)[2]).toEqual([{ start_seq: String(seq), end_seq: String(seq), raw_bytes: "1" }]);
  });

  it("Task 4: parser 失败 close 复用有界回收 owner — 3 次封顶(1s/3s backoff),最终诊断分清 parser/EOF", async () => {
    vi.useFakeTimers();
    try {
      const terminalTabs = await installCreditRouter();
      seedTabs(
        [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
        "t1",
      );
      terminalTabs.setActiveXtermRef("t1", { write: () => {} });
      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
      const logSpy = vi.spyOn(tauriModule, "appendAppLog").mockResolvedValue("");
      closeShellMock.mockRejectedValue(new Error("ipc gone"));
      installRealShellAliveSetter();

      // 无效内部帧 → failParserSession:dead-flip 同步先行,共享 owner
      // 立即发起第一次 close。
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("abc"),
        seq: "0x1",
        raw_bytes: "3",
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(closeShellMock).toHaveBeenCalledTimes(1);
      expect(terminalTabs.__eofFallbackCloseOwnersForTests()).toEqual(["s1"]);
      // dead-flip 是同步的:close 未决期间 pane 已 dead 且可重连。
      expect(useStore.getState().terminal.tabs[0]!.panes["t1"]).toMatchObject({
        status: "dead",
        sessionId: "",
      });

      await vi.advanceTimersByTimeAsync(1000); // backoff 1s
      expect(closeShellMock).toHaveBeenCalledTimes(2);
      await vi.advanceTimersByTimeAsync(3000); // backoff 3s
      expect(closeShellMock).toHaveBeenCalledTimes(3);
      // 封顶:再推进任意长时间也不得有第 4 次尝试(不无限重试),异常不抛穿。
      await vi.advanceTimersByTimeAsync(60000);
      expect(closeShellMock).toHaveBeenCalledTimes(3);

      expect(terminalTabs.__eofFallbackCloseOwnersForTests()).toEqual([]);
      // 最终失败:parser 专属 tag 与独立计数,绝不复用 EOF 的 tag/计数
      // (旧 EOF 测试口径因此不变),payload 只有计数,不含 session / 正文。
      expect(logSpy).toHaveBeenCalledTimes(1);
      expect(logSpy).toHaveBeenCalledWith("parser-close-failed", "warn", {
        attempts: 3,
        failures: 1,
      });
      const payload = logSpy.mock.calls[0]![2] as Record<string, unknown>;
      expect(Object.keys(payload).sort()).toEqual(["attempts", "failures"]);
      expect(terminalTabs.__parserCloseFailuresForTests()).toBe(1);
      expect(terminalTabs.__eofFallbackCloseFailuresForTests()).toBe(0);
      expect(
        warnSpy.mock.calls.filter((c) => String(c[0]).includes("parser-close")),
      ).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("Task 4: parser close owner 只关精确旧 id — reconnect 新 session / 迟到 EOF / 重复失败并存,scanner close-then-drop", async () => {
    const terminalTabs = await installCreditRouter();
    seedTabs(
      [{ id: "t1", sessionId: "s1", title: "A", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 }],
      "t1",
    );
    installRealShellAliveSetter();
    const eofHook = vi.fn();
    terminalTabs.setCloseOnEofHook(eofHook);
    terminalTabs.setActiveXtermRef("t1", { write: () => {} });
    try {
      // 正常帧:建立 s1 的 OSC 7 scanner + credit lease。
      capturedHandler!(frame("s1", 1, "a"));
      terminalTabs.__flushPendingOutputForTests();
      await releaseAllResets();
      expect(terminalTabs.__hasOsc7ScannerForTests("s1")).toBe(true);

      // 挂起 close:owner 第一轮尝试 pending(deferred IPC)。
      let releaseClose!: () => void;
      closeShellMock.mockImplementation(
        () =>
          new Promise<void>((r) => {
            releaseClose = r;
          }),
      );
      capturedHandler!({
        session_id: "s1",
        kind: "stdout",
        data: utf8("abc"),
        seq: "0x9",
        raw_bytes: "3",
      });
      expect(closeShellMock).toHaveBeenCalledTimes(1);
      expect(terminalTabs.__eofFallbackCloseOwnersForTests()).toEqual(["s1"]);
      expect(useStore.getState().terminal.tabs[0]!.panes["t1"]).toMatchObject({
        status: "dead",
        sessionId: "",
      });
      // close-then-drop:close 未决期间旧 session 的 scanner 不得提前摘除。
      expect(terminalTabs.__hasOsc7ScannerForTests("s1")).toBe(true);

      // 重复 parser 失败(同一旧 id):不叠加第二个 owner、不重发 close。
      terminalTabs.reportParserWriteFailure("s1");
      expect(closeShellMock).toHaveBeenCalledTimes(1);
      expect(terminalTabs.__eofFallbackCloseOwnersForTests()).toEqual(["s1"]);

      // reconnect:同一 pane 换成新 session s2,旧 owner 不得影响它。
      useStore.getState().setTerminalTabs(
        useStore.getState().terminal.tabs.map((t) => ({
          ...t,
          panes: {
            ...t.panes,
            t1: { ...t.panes["t1"]!, status: "alive" as const, sessionId: "s2" },
          },
        })),
      );
      // 迟到 EOF(旧 s1):无 pane 匹配 → no-op —— 不弹用户 exit 确认,
      // 也不为已回收的 id 再建 owner。
      capturedHandler!({ session_id: "s1", kind: "eof", data: utf8("") });
      await new Promise((r) => setTimeout(r, 0));
      expect(eofHook).not.toHaveBeenCalled();
      expect(closeShellMock).toHaveBeenCalledTimes(1);

      // 新 session 照常工作:新帧 lease + 独立 reset。
      capturedHandler!(frame("s2", 1, "new"));
      expect(terminalTabs.__parserCreditStateForTests("s2").failed).toBe(false);
      expect(terminalTabs.__parserCreditStateForTests("s2").outstanding).toBe(1);
      await releaseAllResets();

      // close 落定 → owner 摘除 + scanner close-then-drop,精确旧 id 只关一次。
      releaseClose();
      await new Promise((r) => setTimeout(r, 0));
      expect(closeShellMock).toHaveBeenCalledTimes(1);
      expect(closeShellMock).toHaveBeenCalledWith("s1");
      expect(terminalTabs.__eofFallbackCloseOwnersForTests()).toEqual([]);
      expect(terminalTabs.__hasOsc7ScannerForTests("s1")).toBe(false);
      // 新 session 的 scanner 与 pane 健康状态不受影响。
      expect(terminalTabs.__hasOsc7ScannerForTests("s2")).toBe(true);
      expect(useStore.getState().terminal.tabs[0]!.panes["t1"]).toMatchObject({
        status: "alive",
        sessionId: "s2",
      });
    } finally {
      terminalTabs.setCloseOnEofHook(null);
    }
  });
});

// 2026-11-15 #187:跨端预算 tripwire —— 前端 ACK 拆分上限与结构性拒绝
// 白名单必须与 Rust 台账逐字同源,任一侧漂移都会让信用永久丢失。
describe("Task 6 — parser credit 跨端预算 tripwire", () => {
  const rust = (): string =>
    readFileSync(
      resolve(__dirname, "../../../crates/kaya-core/src/pty/parser_credit.rs"),
      "utf8",
    );
  const ptyTauri = (): string =>
    readFileSync(resolve(__dirname, "../../../src-tauri/src/pty_tauri.rs"), "utf8");
  /** 从一个 Rust 文件里抽取 `const ACK_*: &str = "…"` 的短码。 */
  const ackCodes = (source: string): string[] =>
    [...source.matchAll(/const ACK_[A-Z0-9_]+: &str = "([a-z0-9_]+)";/g)].map((m) => m[1]!);

  it("前端单 range / 整单帧上限同时锁 Rust per_session_frames 与单 range 常量", () => {
    const source = rust();
    const production = source.slice(source.indexOf("pub const PRODUCTION"));
    expect(production).not.toBe("");
    const frames = production.match(/per_session_frames:\s*([0-9][0-9_]*)/);
    expect(frames, "必须能读到 per_session_frames").toBeTruthy();
    const singleRange = source.match(/const ACK_RANGE_MAX_FRAMES: u64 = ([0-9][0-9_]*);/);
    expect(singleRange, "必须能读到 ACK_RANGE_MAX_FRAMES").toBeTruthy();
    // 两处语义同源:只改一处就会先被这条 tripwire 拦住。
    expect(PARSER_ACK_FRAME_LIMIT).toBe(Number(frames![1]!.replace(/_/g, "")));
    expect(PARSER_ACK_FRAME_LIMIT).toBe(Number(singleRange![1]!.replace(/_/g, "")));
  });

  it("结构性 ACK 拒绝白名单 = parser_credit 形状码 + wire 解析三类(逐字,不放宽前缀)", () => {
    const ledgerCodes = ackCodes(rust());
    const wireCodes = ackCodes(ptyTauri());
    expect(ledgerCodes.length).toBeGreaterThan(0);
    // pty_tauri 侧只有 parse_ack_ranges_wire 的三个 malformed 短码。
    expect(wireCodes.length).toBe(3);
    expect(wireCodes.every((code) => code.startsWith("ack_malformed_"))).toBe(true);
    expect([...PARSER_ACK_STRUCTURAL_CODES].sort()).toEqual(
      [...ledgerCodes, ...wireCodes].sort(),
    );
    // 旧 wire 的人类可读文案(「写域忙」风格)绝不能进白名单。
    expect([...PARSER_ACK_STRUCTURAL_CODES].some((code) => code.includes(":"))).toBe(false);
  });
});
