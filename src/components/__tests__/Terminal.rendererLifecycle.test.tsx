// T5(mem-leak):Terminal 隐藏 renderer 预算与回收 —— 组件级 RED/GREEN 测试。
//
// 真实组件(TerminalPanelMulti → PaneTreeView → Terminal)+ 真实 zustand
// store + fake timers + 可控 fake WebglAddon。
// 锁定不变量(对应 task-5-brief Required RED tests):
//   1. hide/show 10s grace 内零回收;grace 后恰好一次 unregister/dispose;
//      回收后 show 走既有激活路径恰好一次新 register + 当前 xterm 全量 refresh。
//   2. 可见 split pane 永不回收;inactive-tab 与 chat-focused 两种隐藏语义都生效。
//   3. >2 个隐藏热 renderer 在 grace 窗口内按 LRU 立即驱逐;show 重排防陈旧驱逐。
//   4. close/unmount 取消挂起工作;context loss / 迟到回调 / 重建失败 /
//      maintenance sweep / freeze 与回收交错不 double-dispose、不复活、不腐计数。
//   5. 隐藏(含 DOM-fallback)期间 parser 输出照常写入;hide/show 后 xterm 实例不变。
//
// 注意:isThisPaneActive 是焦点不是可见性 —— split 下非 active pane 仍可见,
// 永不回收;真正的可见性 = isThisTabActive && viewMode !== "chat-focused"。
// 预算语义:任意时刻「隐藏且持有 renderer」≤ 2;grace(10s)到期即回收该 pane
// 的 renderer(稳态是 0 个隐藏 renderer,预算约束 grace 窗口内的并发数)。
//
// jsdom 环境说明:生产浏览器里 display:none 子树不可聚焦(Chromium/WebKit
// 规则),隐藏 tab 的 overlay.focus() 是 no-op;jsdom 没有这条规则,直接
// 多终端渲染会触发 refocus focusin 链的跨终端死循环(既有代码结构,与
// T5 无关)。这里按生产 DOM 结构渲染(TerminalPanelMulti + hidden 容器)
// 并打 focus shim 补齐浏览器语义。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, act, cleanup } from "@testing-library/react";
import { TerminalPanelMulti } from "../TerminalPanelMulti";
import { useStore } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";
import { invokeMock, listenMock } from "../../test/setup";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";
import { __resetShellOutputListenerForTests } from "../../lib/tauri";
import {
  RECYCLE_GRACE_MS,
  __resetRendererLifecycleForTests,
  __getTrackedCountForTests,
  __getHotHiddenCountForTests,
} from "../../lib/webglRendererLifecycle";
import {
  __resetAtlasMaintenanceForTests,
  clearSharedTextureAtlases,
} from "../../lib/webglAtlasMaintenance";

vi.mock("../../lib/reconnect", () => ({
  reconnectShell: vi.fn().mockResolvedValue({ ok: true }),
}));

// ─── 可控 fake WebglAddon ──────────────────────────────────────────────
const harness = vi.hoisted(() => ({
  createdAddons: [] as Array<{
    disposed: number;
    contextLossCb: (() => void) | null;
    clearTextureAtlas: () => void;
  }>,
  /** 置 true 后,mock xterm loadAddon(webgl addon)抛错(模拟激活失败)。 */
  activateShouldFail: false,
}));

vi.mock("@xterm/addon-webgl", () => ({
  WebglAddon: class FakeWebglAddon {
    disposed = 0;
    contextLossCb: (() => void) | null = null;
    onContextLoss(cb: () => void): void {
      this.contextLossCb = cb;
    }
    clearTextureAtlas(): void {
      /* sweep 会调;fake 无 GL 状态 */
    }
    dispose(): void {
      this.disposed += 1;
    }
    constructor() {
      harness.createdAddons.push(this);
    }
  },
}));

// ─── webglAtlasMaintenance 部分 mock:计数 register/unregister,其余走真实实现 ──
const regLog = vi.hoisted(() => ({
  registers: 0,
  unregisters: 0,
}));

vi.mock("../../lib/webglAtlasMaintenance", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("../../lib/webglAtlasMaintenance")>();
  return {
    ...actual,
    registerWebglTerminal: (term: unknown, addon: unknown) => {
      regLog.registers += 1;
      const unregister = actual.registerWebglTerminal(
        term as never,
        addon as never,
      );
      return () => {
        regLog.unregisters += 1;
        unregister();
      };
    },
  };
});

// ─── mock xterm + fit(jsdom 无 canvas)─────────────────────────────────
const termMocks = vi.hoisted(() => ({
  write: vi.fn(),
  dispose: vi.fn(),
  refresh: vi.fn(),
  constructed: 0,
  instances: [] as unknown[],
  renderListeners: [] as Array<{ owner: unknown; cb: () => void; active: boolean }>,
}));

vi.mock("@xterm/xterm", () => ({
  Terminal: class MockXTerm {
    cols = 80;
    rows = 24;
    element: HTMLElement | null = null;
    textarea: HTMLTextAreaElement | null = null;
    _core = {
      _renderService: {
        dimensions: {
          css: { cell: { width: 7, height: 14 }, canvas: { width: 560, height: 336 } },
        },
      },
    };
    _keyDownSeen = false;
    _keyPressHandled = false;
    modes = { mouseTrackingMode: "none" as string };
    buffer = { active: { type: "normal" as string, cursorX: 0, cursorY: 0 } };
    options: Record<string, unknown> = {};
    constructor(opts: Record<string, unknown> = {}) {
      this.options = opts;
      termMocks.constructed += 1;
      termMocks.instances.push(this);
    }
    open = vi.fn(function (this: MockXTerm, el: HTMLElement) {
      this.element = el;
      el.classList.add("xterm");
      const screen = document.createElement("div");
      screen.className = "xterm-screen";
      const rows = document.createElement("div");
      rows.className = "xterm-rows";
      screen.appendChild(rows);
      el.appendChild(screen);
      const ta = document.createElement("textarea");
      ta.className = "xterm-helper-textarea";
      el.appendChild(ta);
      this.textarea = ta;
    });
    loadAddon = vi.fn((addon: unknown) => {
      if (
        harness.activateShouldFail &&
        addon &&
        typeof addon === "object" &&
        "onContextLoss" in addon
      ) {
        throw new Error("webgl init failed (test)");
      }
    });
    write = termMocks.write;
    clear = vi.fn();
    reset = vi.fn();
    focus = vi.fn();
    scrollToBottom = vi.fn();
    refresh = termMocks.refresh;
    resize = (c: number, r: number) => {
      this.cols = c;
      this.rows = r;
    };
    dispose = termMocks.dispose;
    attachCustomKeyEventHandler = () => ({ dispose: vi.fn() });
    onData = () => ({ dispose: vi.fn() });
    onCursorMove = () => ({ dispose: vi.fn() });
    onRender = vi.fn(function (this: MockXTerm, cb: () => void) {
      const listener = { owner: this as unknown, cb, active: true };
      termMocks.renderListeners.push(listener);
      return {
        dispose: vi.fn(() => {
          listener.active = false;
        }),
      };
    });
    hasSelection = () => false;
    getSelection = () => "";
  },
}));

vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class MockFitAddon {
    fit = vi.fn();
    proposeDimensions = () => ({ cols: 80, rows: 24 });
  },
}));

// jsdom 的 ResizeObserver polyfill(setup.ts)是 no-op;Terminal 的
// resize 路径经 resizeCoordinator + scheduleFit,本文件不需要驱动 RO。
if (typeof window !== "undefined") {
  window.ResizeObserver = class MockRO {
    observe = vi.fn();
    unobserve = vi.fn();
    disconnect = vi.fn();
  } as unknown as typeof ResizeObserver;
}

stubHostPlatformEach("darwin");

// ─── jsdom 补齐浏览器语义:hidden(display:none)子树不可聚焦 ──────────────
// 生产浏览器规则(Chromium/WebKit):display:none 容器内元素的 focus() 是
// no-op。jsdom 不实现该规则,多终端共存时 refocus 的 focusin 兜底会把
// 焦点在「可见 overlay ↔ 隐藏 tab overlay」间无限对抢(既有代码结构,
// 单终端测试因无竞争而不触发)。shim 只还原浏览器规则,不改任何被测逻辑。
const originalFocus = HTMLElement.prototype.focus;
function installHiddenFocusShim(): void {
  HTMLElement.prototype.focus = function (
    this: HTMLElement,
    ...args: [] | [FocusOptions]
  ) {
    if (this.closest("[hidden]")) return;
    return (originalFocus as (...a: unknown[]) => void).apply(this, args);
  };
}
function restoreFocusShim(): void {
  HTMLElement.prototype.focus = originalFocus;
}

// ─── 生产结构渲染:viewMode 隐藏容器 + TerminalPanelMulti(per-tab hidden)──
function TerminalArea() {
  const tabs = useStore((s) => s.terminal.tabs);
  const activeTabId = useStore((s) => s.terminal.activeTabId);
  const viewMode = useStore((s) => s.viewMode);
  return (
    <div className="pane-terminal" hidden={viewMode === "chat-focused"}>
      <TerminalPanelMulti tabs={tabs} activeTabId={activeTabId} />
    </div>
  );
}

// ─── store fixtures ────────────────────────────────────────────────────
function makePane(id: string, sessionId: string): TerminalPane {
  return {
    id,
    sessionId,
    title: "shell",
    cwd: "/tmp",
    hasForeground: false,
    status: "alive",
    createdAt: 1,
  };
}

function makeSingleTab(id: string, sessionId: string): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: { [id]: makePane(id, sessionId) },
    activePaneId: id,
    createdAt: 1,
  };
}

/** 当前 seed 的 pane 创建序(addonFor 依据;reattach 产生的新 addon 追加在后)。 */
let paneOrder: string[] = [];

/** 三个单 pane tab(tab_1 active)—— 用于 grace/reattach 基础语义。 */
function seedSingleTabs() {
  paneOrder = ["tab_1", "tab_2", "tab_3"];
  useStore.setState({
    shell: { sessionId: "sid_1", shell: "/bin/zsh", cwd: "/" },
    shellAlive: true,
    viewMode: "split",
    terminal: {
      tabs: [
        makeSingleTab("tab_1", "sid_1"),
        makeSingleTab("tab_2", "sid_2"),
        makeSingleTab("tab_3", "sid_3"),
      ],
      activeTabId: "tab_1",
    },
  });
}

/** tab_1 = 两个 pane 的 split(active),tab_2/tab_3 单 pane(inactive)。 */
function seedSplitTabs() {
  paneOrder = ["p1a", "p1b", "tab_2", "tab_3"];
  const p1a = makePane("p1a", "sid_1a");
  const p1b = makePane("p1b", "sid_1b");
  const tab1: TerminalTab = {
    id: "tab_1",
    layout: {
      kind: "split",
      id: "sp1",
      dir: "row",
      ratio: 0.5,
      first: { kind: "leaf", paneId: "p1a" },
      second: { kind: "leaf", paneId: "p1b" },
    },
    panes: { p1a, p1b },
    activePaneId: "p1a",
    createdAt: 1,
  };
  useStore.setState({
    shell: { sessionId: "sid_1a", shell: "/bin/zsh", cwd: "/" },
    shellAlive: true,
    viewMode: "split",
    terminal: {
      tabs: [tab1, makeSingleTab("tab_2", "sid_2"), makeSingleTab("tab_3", "sid_3")],
      activeTabId: "tab_1",
    },
  });
}

function setActiveTab(id: string) {
  act(() => {
    useStore.setState((s) => ({
      terminal: { ...s.terminal, activeTabId: id },
    }));
  });
}

function setViewMode(m: "split" | "chat-focused" | "terminal-focused") {
  act(() => {
    useStore.getState().setViewMode(m);
  });
}

function advance(ms: number) {
  act(() => {
    vi.advanceTimersByTime(ms);
  });
}

function addonFor(paneId: string) {
  const idx = paneOrder.indexOf(paneId);
  if (idx < 0 || idx >= harness.createdAddons.length)
    throw new Error(
      `no addon for ${paneId} (created=${harness.createdAddons.length})`,
    );
  return harness.createdAddons[idx];
}

function activeFirstTermRenderListeners() {
  const owner = termMocks.instances[0];
  return termMocks.renderListeners.filter((listener) => listener.owner === owner && listener.active);
}

function fireFirstTermRender() {
  const owner = termMocks.instances[0];
  for (const listener of termMocks.renderListeners) {
    if (listener.owner === owner && listener.active) listener.cb();
  }
}

beforeEach(() => {
  vi.useFakeTimers();
  installHiddenFocusShim();
  harness.createdAddons.length = 0;
  harness.activateShouldFail = false;
  regLog.registers = 0;
  regLog.unregisters = 0;
  termMocks.write.mockClear();
  termMocks.dispose.mockClear();
  termMocks.refresh.mockClear();
  termMocks.constructed = 0;
  termMocks.instances.length = 0;
  termMocks.renderListeners.length = 0;
  cleanup();
  useStore.setState(useStore.getInitialState());
  seedSplitTabs();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  __resetShellOutputListenerForTests();
  __resetAtlasMaintenanceForTests();
  __resetRendererLifecycleForTests();
});

afterEach(() => {
  cleanup();
  restoreFocusShim();
  __resetAtlasMaintenanceForTests();
  __resetRendererLifecycleForTests();
  vi.useRealTimers();
});

describe("T5 renderer lifecycle — grace 与 reattach(单 pane tabs)", () => {
  beforeEach(() => {
    seedSingleTabs();
  });

  it("初始 3 tab 各注册一次;可见 pane 任意久不回收", () => {
    render(<TerminalArea />);
    expect(regLog.registers).toBe(3);
    expect(regLog.unregisters).toBe(0);
    advance(60 * 60 * 1000);
    expect(addonFor("tab_1").disposed).toBe(0); // 可见,永不回收
  });

  it("grace 内 show 取消回收:零 dispose / 零 register;xterm 实例不变", () => {
    render(<TerminalArea />);
    const constructedAtMount = termMocks.constructed;
    setActiveTab("tab_2"); // tab_1 隐藏(hot={tab_3, tab_1} = 2,不驱逐)
    advance(RECYCLE_GRACE_MS - 1);
    setActiveTab("tab_1"); // tab_1 在 grace 内 show
    // 此刻:任何 pane 都未达 grace,零回收
    expect(regLog.unregisters).toBe(0);
    expect(harness.createdAddons.every((a) => a.disposed === 0)).toBe(true);
    expect(regLog.registers).toBe(3);
    expect(termMocks.constructed).toBe(constructedAtMount);
    // 继续:tab_3(t=0 隐藏)与 tab_2 先后到点回收 —— 正常预算行为
    advance(RECYCLE_GRACE_MS * 2);
    expect(addonFor("tab_1").disposed).toBe(0); // show 过的 tab_1 安然无恙
    expect(__getHotHiddenCountForTests()).toBe(0);
  });

  it("grace 后隐藏 pane 恰好一次 unregister/dispose;show 后恰好一次新 register + 当前 xterm 全量 refresh", () => {
    render(<TerminalArea />);
    const constructedAtMount = termMocks.constructed;
    setActiveTab("tab_2"); // tab_1 隐藏
    expect(regLog.unregisters).toBe(0);
    advance(RECYCLE_GRACE_MS);
    // tab_3(t=0 隐藏)与 tab_1 都到点:各自恰好一次
    expect(addonFor("tab_1").disposed).toBe(1);
    expect(regLog.unregisters).toBe(2);
    // 幂等:再久也不重复 dispose
    advance(RECYCLE_GRACE_MS * 3);
    expect(addonFor("tab_1").disposed).toBe(1);
    // show tab_1(已回收)→ 经既有激活路径恰好重建一次
    // refresh 断言排他(2026-11-15):先清 mock,只锁定 reattach 的那一次
    // 同步刷新 —— 此前步骤与 tab-visible 的异步刷新都可能产生同参数调用,
    // 不清零就无法区分「重建确实刷新过」和「旧调用恰好命中」。
    termMocks.refresh.mockClear();
    setActiveTab("tab_1");
    expect(regLog.registers).toBe(4);
    expect(regLog.unregisters).toBe(2);
    expect(termMocks.refresh).toHaveBeenCalledTimes(1);
    expect(termMocks.refresh).toHaveBeenCalledWith(0, 23); // (0, rows-1)
    expect(termMocks.constructed).toBe(constructedAtMount); // xterm 未重建
  });

  it("DEV cursor-paint 订阅跨多轮 recycle/show 至多一个,单次 paint 不重复,unmount 后归零", () => {
    const view = render(<TerminalArea />);
    expect(activeFirstTermRenderListeners()).toHaveLength(1);
    for (let cycle = 0; cycle < 4; cycle += 1) {
      setActiveTab("tab_2");
      advance(RECYCLE_GRACE_MS);
      setActiveTab("tab_1");
      expect(activeFirstTermRenderListeners()).toHaveLength(1);
    }

    invokeMock.mockClear();
    act(() => {
      fireFirstTermRender();
    });
    const cursorPaintLogs = () => invokeMock.mock.calls.filter(
      (call) => call[0] === "app_log_append" &&
        (call[1] as { args?: { tag?: string } }).args?.tag === "cursor-paint",
    );
    expect(cursorPaintLogs()).toHaveLength(1);
    act(() => {
      fireFirstTermRender();
    });
    expect(cursorPaintLogs()).toHaveLength(1);

    view.unmount();
    expect(activeFirstTermRenderListeners()).toHaveLength(0);
  });

  it("DEV cursor-paint 诊断在 context-loss 转 DOM fallback 后同步释放(只针对 WebGL)", () => {
    // 2026-11-15:该诊断解释的是 WebGL 渲染帧;context loss 后 xterm 永留
    // DOM renderer,继续记录 DOM paint 只是噪音,且与新语义无关。
    render(<TerminalArea />);
    expect(activeFirstTermRenderListeners()).toHaveLength(1);
    const addon1 = addonFor("tab_1");
    act(() => {
      addon1.contextLossCb?.();
    });
    expect(addon1.disposed).toBe(1);
    // 订阅至多一个:回落时同步 dispose,之后不再有活动订阅。
    expect(activeFirstTermRenderListeners()).toHaveLength(0);
    invokeMock.mockClear();
    act(() => {
      fireFirstTermRender();
    });
    expect(
      invokeMock.mock.calls.filter(
        (call) => call[0] === "app_log_append" &&
          (call[1] as { args?: { tag?: string } }).args?.tag === "cursor-paint",
      ),
    ).toHaveLength(0);
  });
});

describe("T5 renderer lifecycle — 可见性语义(split + viewMode)", () => {
  it("split 下非 active pane(焦点≠可见)与 active pane 都永不回收", () => {
    render(<TerminalArea />);
    expect(regLog.registers).toBe(4);
    advance(30 * 60 * 1000);
    expect(addonFor("p1a").disposed).toBe(0);
    expect(addonFor("p1b").disposed).toBe(0); // 焦点在 p1a,p1b 仍可见
  });

  it("切走 tab:整组 split pane 隐藏,grace 后各自回收", () => {
    render(<TerminalArea />);
    setActiveTab("tab_2"); // p1a/p1b 隐藏(hot={tab_3, p1a, p1b} → 驱逐 tab_3)
    advance(RECYCLE_GRACE_MS);
    expect(addonFor("p1a").disposed).toBe(1);
    expect(addonFor("p1b").disposed).toBe(1);
  });

  it("chat-focused 下 active tab 也隐藏;回 split 后回收的 pane 各自重建", () => {
    render(<TerminalArea />);
    setViewMode("chat-focused"); // p1a/p1b 加入隐藏集(tab_2/tab_3 自 mount 已隐藏)
    advance(1); // 预算 settle:隐藏集 = {tab_2, tab_3, p1a, p1b} = 4 → 驱逐最旧两个
    // LRU = tab_2/tab_3(mount 起一直隐藏);p1a/p1b 刚可见过,留在热集
    expect(addonFor("tab_2").disposed).toBe(1);
    expect(addonFor("tab_3").disposed).toBe(1);
    expect(addonFor("p1a").disposed).toBe(0);
    expect(addonFor("p1b").disposed).toBe(0);
    expect(__getHotHiddenCountForTests()).toBe(2);
    advance(RECYCLE_GRACE_MS); // p1a/p1b grace 到期回收
    expect(addonFor("p1a").disposed).toBe(1);
    expect(addonFor("p1b").disposed).toBe(1);
    expect(__getHotHiddenCountForTests()).toBe(0);
    // 回 split:tab_1 两个 pane 可见,各自经既有激活路径重建恰好一次。
    // 排他断言(2026-11-15):先清 mock,只锁定这两个 pane 的重建刷新,
    // 不让此前步骤累积的 refresh 调用掩盖「重建没有 refresh」。
    termMocks.refresh.mockClear();
    setViewMode("split");
    expect(regLog.registers).toBe(6);
    expect(termMocks.refresh).toHaveBeenCalledTimes(2);
    expect(termMocks.refresh).toHaveBeenNthCalledWith(1, 0, 23);
    expect(termMocks.refresh).toHaveBeenNthCalledWith(2, 0, 23);
    expect(__getHotHiddenCountForTests()).toBe(0);
  });
});

describe("T5 renderer lifecycle — 预算与 LRU 顺序", () => {
  it("回收 reason 可区分:预算驱逐 → hidden-budget;grace 到期 → grace-expired(零内容固定短串)", () => {
    render(<TerminalArea />);
    const recycleReasons = () =>
      invokeMock.mock.calls
        .filter((call) => call[0] === "app_log_append")
        .map((call) => (call[1] as {
          args?: { tag?: string; payload?: { renderer?: string; reason?: string } };
        }).args)
        .filter((args) => args?.tag === "renderer" && args?.payload?.renderer === "webgl-recycled")
        .map((args) => args?.payload?.reason);
    expect(recycleReasons()).toEqual([]);

    setActiveTab("tab_2");
    advance(1); // 预算 settle:隐藏集 = {tab_3, p1a, p1b} = 3 → 驱逐最旧 tab_3
    expect(addonFor("tab_3").disposed).toBe(1);
    expect(recycleReasons()).toEqual(["hidden-budget"]);

    advance(RECYCLE_GRACE_MS); // p1a / p1b 的 grace 到期
    expect(recycleReasons().slice(1).sort()).toEqual(["grace-expired", "grace-expired"]);
  });

  it("隐藏第 3 个热 renderer 按 LRU 驱逐,不等 grace;show 重排防陈旧驱逐", () => {
    render(<TerminalArea />);
    // tab_2 → active(同帧:p1a/p1b 隐藏 + tab_2 show)。tab_2 在 grace 内
    // show 零成本(不 dispose/reattach)。
    setActiveTab("tab_2");
    advance(1); // 预算 settle:隐藏集 = {tab_3, p1a, p1b} = 3 → 驱逐最旧 tab_3
    expect(__getHotHiddenCountForTests()).toBe(2);
    expect(addonFor("tab_3").disposed).toBe(1);
    expect(regLog.registers).toBe(4); // 无 reattach
    advance(1000);
    // tab_3 → active(被驱逐过 → 重建);tab_2 同帧隐藏。
    setActiveTab("tab_3");
    expect(regLog.registers).toBe(5); // tab_3 重建
    advance(1); // settle:隐藏集 = {p1a, p1b, tab_2} = 3 → 驱逐最旧 p1a
    expect(addonFor("p1a").disposed).toBe(1);
    expect(addonFor("p1b").disposed).toBe(0);
    expect(addonFor("tab_2").disposed).toBe(0);
    // tab_1 → active:p1a/p1b 都重新可见(p1a 被驱逐过 → 重建;tab_3 隐藏)
    setActiveTab("tab_1");
    expect(regLog.registers).toBe(6); // p1a 重建
    advance(1);
    // settle:隐藏集 = {tab_2, tab_3} = 2 → 无驱逐;p1b 从未被驱逐
    expect(addonFor("p1b").disposed).toBe(0);
    expect(addonFor("tab_2").disposed).toBe(0);
    // 再切回 tab_3:p1a/p1b 同帧隐藏。刚可见过的它们拿最新 LRU 序,
    // 被驱逐的是最陈旧的 tab_2(自 step 2 起一直隐藏)——防陈旧驱逐。
    setActiveTab("tab_3");
    advance(1);
    expect(addonFor("tab_2").disposed).toBe(1);
    expect(addonFor("p1a").disposed).toBe(1); // 仅 step-2 那一次
    expect(addonFor("p1b").disposed).toBe(0); // 全程未被驱逐
    expect(__getHotHiddenCountForTests()).toBe(2);
  });
});

describe("T5 renderer lifecycle — close/unmount 与交错", () => {
  it("unmount 取消挂起 grace;注册表摘除;之后到点不再驱动死实例", () => {
    render(<TerminalArea />);
    setActiveTab("tab_2"); // p1a/p1b 隐藏,grace 挂起(hot={tab_3,p1a,p1b} → tab_3 被驱逐)
    advance(RECYCLE_GRACE_MS / 2);
    const unregistersBeforeClose = regLog.unregisters;
    // 关闭 tab_1(两个 pane unmount)
    act(() => {
      const s = useStore.getState();
      s.setTerminalTabs(s.terminal.tabs.filter((t) => t.id !== "tab_1"));
    });
    expect(__getTrackedCountForTests()).toBe(2); // 只剩 tab_2/tab_3 的条目
    advance(RECYCLE_GRACE_MS * 2);
    // p1a/p1b 的 grace 已被 detach 取消:生命周期不得再调它们的 disposeRenderer
    expect(regLog.unregisters).toBe(unregistersBeforeClose + 2); // unmount 各注销一次
    expect(addonFor("p1a").disposed).toBe(0);
    expect(addonFor("p1b").disposed).toBe(0);
    expect(__getTrackedCountForTests()).toBe(2);
  });

  it("context loss:dispose 一次;迟到回调不 double-dispose;grace 不再驱动;show 不重建(既有 DOM 降级语义)", () => {
    render(<TerminalArea />);
    // tab_2 隐藏但在 grace 内
    const addon2 = addonFor("tab_2");
    expect(addon2.disposed).toBe(0);
    // WKWebView 回收 canvas → context loss(既有行为:dispose → 永留 DOM)
    act(() => {
      addon2.contextLossCb?.();
    });
    expect(addon2.disposed).toBe(1);
    expect(regLog.unregisters).toBe(1);
    // 迟到的第二次回调:不得 double-dispose
    act(() => {
      addon2.contextLossCb?.();
    });
    expect(addon2.disposed).toBe(1);
    // grace 到点不得再次驱动(context-loss 已从注册表摘除)
    advance(RECYCLE_GRACE_MS * 2);
    expect(addon2.disposed).toBe(1);
    // show tab_2:context-loss 是终态,不走回收重建路径
    setActiveTab("tab_2");
    expect(regLog.registers).toBe(4);
    expect(addon2.disposed).toBe(1);
  });

  it("重建失败:show 后保留 DOM fallback,无 register,无异常,注册表摘除该 pane", () => {
    render(<TerminalArea />);
    setActiveTab("tab_2"); // p1a/p1b 隐藏(tab_3 被预算驱逐)
    advance(RECYCLE_GRACE_MS); // p1a/p1b 回收
    expect(addonFor("p1a").disposed).toBe(1);
    const trackedBefore = __getTrackedCountForTests();
    // 模拟 GPU 仍不可用:reattach 时 loadAddon 抛错 → 保留 DOM fallback
    harness.activateShouldFail = true;
    let threw = false;
    try {
      setActiveTab("tab_1");
    } catch {
      threw = true;
    }
    harness.activateShouldFail = false;
    expect(threw).toBe(false);
    expect(regLog.registers).toBe(4); // 无新 register
    // 失败的 pane 移出预算注册表(等同首挂失败的 DOM 终端)
    expect(__getTrackedCountForTests()).toBe(trackedBefore - 2);
  });

  it("maintenance sweep 与回收交错:不复活已回收 renderer、不抛错、计数不腐", () => {
    render(<TerminalArea />);
    setActiveTab("tab_2");
    advance(RECYCLE_GRACE_MS); // p1a/p1b(及 tab_3)回收
    const disposedBefore = addonFor("p1a").disposed;
    let threw = false;
    try {
      act(() => {
        clearSharedTextureAtlases("test-interleave");
      });
    } catch {
      threw = true;
    }
    expect(threw).toBe(false);
    expect(addonFor("p1a").disposed).toBe(disposedBefore); // 未复活/未再处置
    expect(__getHotHiddenCountForTests()).toBe(0);
  });

  it("freeze 降级(overflow window error)与 grace 交错:不抛错、注册表计数一致", () => {
    render(<TerminalArea />);
    setActiveTab("tab_2"); // tab_3 被预算驱逐(disposed=1)
    advance(1000);
    // 模拟 atlas 溢出冻结:maintenance 对所有 live addon 做 DOM 降级
    act(() => {
      window.dispatchEvent(
        new ErrorEvent("error", {
          message: "Cannot read properties of undefined (reading 'version')",
        }),
      );
    });
    // 现有 freeze 行为:全部 live addon dispose(p1a/p1b/tab_2;tab_3 已注销)
    expect(addonFor("p1a").disposed).toBe(1);
    expect(addonFor("p1b").disposed).toBe(1);
    expect(addonFor("tab_2").disposed).toBe(1);
    // 隐藏的 p1a/p1b grace 到点再驱动 disposeRenderer:不得抛错、不得破坏计数
    let threw = false;
    try {
      advance(RECYCLE_GRACE_MS * 2);
    } catch {
      threw = true;
    }
    expect(threw).toBe(false);
    expect(__getHotHiddenCountForTests()).toBe(0);
    expect(__getTrackedCountForTests()).toBeGreaterThan(0);
  });
});

describe("T5 renderer lifecycle — 隐藏期间输出消费", () => {
  it("回收(DOM-fallback)的隐藏 pane 继续接受 parser 写入;无 xterm/PTY 重建", async () => {
    seedSingleTabs();
    const tt = await import("../../lib/terminalTabs");
    tt.__testResetShellOutputRouterForTests();
    let emit: ((e: unknown) => void) | undefined;
    listenMock.mockImplementation(async (name, cb) => {
      if (name === "shell:output") {
        emit = cb as (e: unknown) => void;
      }
      return () => {};
    });
    await tt.installShellOutputRouter();
    render(<TerminalArea />);
    // tab_2 隐藏并超过 grace → 回收,renderer 回落 DOM
    setActiveTab("tab_3");
    advance(RECYCLE_GRACE_MS);
    expect(addonFor("tab_2").disposed).toBe(1);
    termMocks.write.mockClear();
    const constructedBefore = termMocks.constructed;
    // 隐藏 tab_2 的会话收到输出:必须照常写入同一 xterm buffer
    emit!({
      payload: { session_id: "sid_2", kind: "stdout", data: btoa("0123456789ABCDEF") },
    });
    tt.__flushPendingOutputForTests("tab_2");
    expect(termMocks.write).toHaveBeenCalled();
    const written = termMocks.write.mock.calls[0][0] as Uint8Array;
    expect(new TextDecoder().decode(written)).toContain("0123456789ABCDEF");
    // 没有重建 xterm / PTY
    expect(termMocks.constructed).toBe(constructedBefore);
    tt.__resetPendingOutputForTests();
  });
});

// ─── T6(mem-leak):parser credit —— writer onParsed / ED3 空写 / 失败关闭 ────
//
// 与 T5「隐藏期间输出消费」同 harness(真实组件 + 真实 terminalTabs),
// 锁定 Task 6 JS 所有权不变量:
//   1. writer 把 onParsed 透传给 xterm;flush 后 parser 完成 → 精确
//      范围 ACK(seq 连续、raw_bytes 为原始字节和、十进制字符串)。
//   2. ED3 filter 整块剥离后仍走空写 + onParsed:原始字节照常 finalize。
//   3. term.write 同步抛错 → 可见失败,精确关闭该 session,不 ACK 继续。
//   4. patch-xterm 的 parse-fail 钩子(全局 __yhXtermParseFail)能凭
//      onParsed 上的 session 标记定位会话并走同一失败关闭路径。
describe("T6 parser credit — writer 生命周期与失败关闭", () => {
  const utf8b64 = (s: string) => {
    const bytes = new TextEncoder().encode(s);
    let bin = "";
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin);
  };
  const frame = (sessionId: string, seq: number, body: string) => ({
    payload: {
      session_id: sessionId,
      kind: "stdout",
      data: utf8b64(body),
      seq: String(seq),
      raw_bytes: String(new TextEncoder().encode(body).length),
    },
  });

  let emit: ((e: unknown) => void) | undefined;
  let tt: typeof import("../../lib/terminalTabs");

  /** fake timers 下 setTimeout 不推进:ACK 链全在 microtask 上,用
   *  queueMicrotask flush 即可穿透。 */
  const flushMicrotasks = async () => {
    for (let i = 0; i < 6; i++) {
      await new Promise<void>((r) => queueMicrotask(r));
    }
  };

  beforeEach(async () => {
    seedSingleTabs();
    tt = await import("../../lib/terminalTabs");
    tt.__testResetShellOutputRouterForTests();
    tt.__resetParserCreditForTests();
    emit = undefined;
    listenMock.mockImplementation(async (name, cb) => {
      if (name === "shell:output") {
        emit = cb as (e: unknown) => void;
      }
      return () => {};
    });
    await tt.installShellOutputRouter();
    render(<TerminalArea />);
    termMocks.write.mockClear();
    invokeMock.mockClear();
    invokeMock.mockImplementation((command: string) =>
      Promise.resolve(command === "shell_output_reset" ? { reset_watermark: "1" } : undefined),
    );
  });

  afterEach(() => {
    tt.__resetPendingOutputForTests();
    tt.__resetParserCreditForTests();
  });

  const ackInvocations = () =>
    invokeMock.mock.calls.filter((c) => c[0] === "shell_output_ack");
  const resetInvocations = () =>
    invokeMock.mock.calls.filter((c) => c[0] === "shell_output_reset");

  it("writer 透传 onParsed;reset 后的 parser 完成按精确范围 ACK", async () => {
    // seq1 由 reset 清账,不得再 ACK。
    emit!(frame("sid_1", 1, "reset"));
    tt.__flushPendingOutputForTests("tab_1");
    const [, initialParsed] = termMocks.write.mock.calls[0] as [
      Uint8Array,
      (() => void) | undefined,
    ];
    initialParsed!();
    await flushMicrotasks();
    expect(resetInvocations().length).toBe(1);
    expect(ackInvocations().length).toBe(0);
    termMocks.write.mockClear();

    emit!(frame("sid_1", 2, "ab"));
    emit!(frame("sid_1", 3, "cd"));
    tt.__flushPendingOutputForTests("tab_1");
    expect(termMocks.write).toHaveBeenCalledTimes(1);
    const [, onParsed] = termMocks.write.mock.calls[0] as [
      Uint8Array,
      (() => void) | undefined,
    ];
    expect(typeof onParsed).toBe("function");
    expect(ackInvocations().length).toBe(0);
    onParsed!();
    await flushMicrotasks();
    expect(ackInvocations().length).toBe(1);
    const ackArgs = ackInvocations()[0]![1] as {
      args: {
        session_id: string;
        consumer_id: string;
        ranges: Array<{ start_seq: string; end_seq: string; raw_bytes: string }>;
      };
    };
    expect(ackArgs.args.session_id).toBe("sid_1");
    expect(ackArgs.args.ranges).toEqual([
      { start_seq: "2", end_seq: "3", raw_bytes: "4" },
    ]);
  });

  it("ED3 整块剥离:filter 替换写仍完成 onParsed,原始字节照常 finalize", async () => {
    emit!(frame("sid_1", 1, "reset"));
    tt.__flushPendingOutputForTests("tab_1");
    const [, initialParsed] = termMocks.write.mock.calls[0] as [
      Uint8Array,
      (() => void) | undefined,
    ];
    initialParsed!();
    await flushMicrotasks();
    termMocks.write.mockClear();

    // 裸 ESC[3J(scrollback erase)被 filter 剥掉并替换为视口清序列
    //(round-145 语义,写非空)—— 关键是 Terminal.tsx 仍带 onParsed
    // 调 term.write:该帧的原始 4B 必须在 onParsed 后按原值 ACK
    //(ACK 货币是原始帧字节,不是过滤后长度)。
    emit!(frame("sid_1", 2, "\x1b[3J"));
    tt.__flushPendingOutputForTests("tab_1");
    expect(termMocks.write).toHaveBeenCalledTimes(1);
    const [data, onParsed] = termMocks.write.mock.calls[0] as [
      Uint8Array,
      (() => void) | undefined,
    ];
    // 过滤后内容形态不在本锁内(替换序列由既有 filter 语义决定),
    // 锁的是:写发生了 + onParsed 被透传。
    expect(data.byteLength).toBeGreaterThanOrEqual(0);
    expect(typeof onParsed).toBe("function");
    onParsed!();
    await flushMicrotasks();
    expect(ackInvocations().length).toBe(1);
    const ackArgs = ackInvocations()[0]![1] as {
      args: { ranges: Array<{ start_seq: string; end_seq: string; raw_bytes: string }> };
    };
    expect(ackArgs.args.ranges).toEqual([
      { start_seq: "2", end_seq: "2", raw_bytes: "4" },
    ]);
  });

  it("term.write 同步抛错:可见失败,精确关闭该 session,不 ACK", async () => {
    termMocks.write.mockImplementationOnce(() => {
      throw new Error("wedged parser (test)");
    });
    emit!(frame("sid_1", 1, "abc"));
    tt.__flushPendingOutputForTests("tab_1");
    await flushMicrotasks();
    const closeCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    );
    expect(closeCalls.length).toBe(1);
    expect((closeCalls[0]![1] as { session_id: string }).session_id).toBe("sid_1");
    // 失败会话不得再发 ACK(不 ACK-and-continue 进 wedged parser)。
    expect(ackInvocations().length).toBe(0);
  });

  it("patch-xterm parse-fail 钩子:凭 onParsed 的 session 标记走同一关闭路径", async () => {
    emit!(frame("sid_1", 1, "abc"));
    tt.__flushPendingOutputForTests("tab_1");
    const [, onParsed] = termMocks.write.mock.calls[0] as [
      Uint8Array,
      (() => void) | undefined,
    ];
    const hook = (globalThis as Record<string, unknown>).__yhXtermParseFail as
      | ((err: unknown, cb: unknown) => void)
      | undefined;
    expect(typeof hook).toBe("function");
    hook!(new Error("async parse rejection (test)"), onParsed);
    await flushMicrotasks();
    const closeCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "close_shell_session",
    );
    expect(closeCalls.length).toBe(1);
    expect((closeCalls[0]![1] as { session_id: string }).session_id).toBe("sid_1");
  });
});
