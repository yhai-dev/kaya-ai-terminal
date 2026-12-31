// Task 6D — D1 后台 WKWebView 的 PTY 初始化阻塞(2026-11-11)。
//
// 真机缺陷:后台 WKWebView(窗口不在前台 / 被遮挡)不派发
// requestAnimationFrame,document.fonts.ready 也可能永不 settle —— D1
// 裸 await 时整条 attempt 永久 pending:30s 看门狗只释放本轮占位,永远
// 不会产生 PTY(真机证据:新 tab 可见但 session 未注册,app_log 记
// `d1-timeout released-visible`)。
//
// 本文件锁的是**生产行为**(真实 Terminal 组件 + 真实 D1 链 + 真实
// createShellSession IPC),不是 mock 存在性:
//   - 帧不送达 → 仍走到真实 createShellSession(pane 落 alive);
//   - 字体 ready 不 settle → 同上;
//   - 历史准备不返回 → 同上(降级为「无历史回放」,纯显示层);
//   - 迟到结果不得建第二个 PTY / 覆盖新实例;
//   - 重复触发(切走切回 + RO 补踢)不得重复建 PTY;
//   - 卸载 / 关闭不得泄漏 PTY。
//
// 「不送达」用 RafStepper 模拟:rAF 回调入队,由测试显式决定何时泵入;
// 不泵 = 后台 WKWebView。
//
// D1 预算旋钮(`__setD1WaitBoundsForTests`)是 D1-6D 新增的导出 —— 用
// **可选调用**引用,让同一份测试既能对 pre-fix 代码跑出 RED(旋钮不存在
// → 用生产预算 → D1 永久 pending → 断言失败),也能对 post-fix 代码跑
// GREEN(旋钮把预算收紧到毫秒级,测试不付真实墙钟)。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, act } from "@testing-library/react";
import { TerminalPanelMulti } from "../TerminalPanelMulti";
import { useStore, type TerminalPane, type TerminalTab } from "../../lib/store";
import { __resetShellOutputListenerForTests } from "../../lib/tauri";
import { recordFittedPtySize, __resetPrewarmForTests } from "../../lib/terminalTabs";
import { invokeMock, listenMock } from "../../test/setup";
import * as TerminalModule from "../Terminal";

const POLL_TIMEOUT_MS = 20_000;

interface D1WaitBounds {
  fontsMs?: number;
  framesMs?: number;
}
const setD1WaitBounds = (bounds: D1WaitBounds | null) => {
  const knob = (
    TerminalModule as unknown as {
      __setD1WaitBoundsForTests?: (b: D1WaitBounds | null) => void;
    }
  ).__setD1WaitBoundsForTests;
  knob?.(bounds);
};

// — xterm mock(与 Terminal.boot-path.test.tsx 同款;尺寸与写行为是
//   生产形状的关键:resize 同步更新 cols/rows,D1 读到的就是它) —
const xtermWrites = vi.hoisted(() => [] as string[]);
vi.mock("@xterm/xterm", () => ({
  Terminal: class MockXTerm {
    cols = 80;
    rows = 24;
    element: any = null;
    textarea: HTMLTextAreaElement | null = null;
    modes = { mouseTracking: "none" as string };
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
      xtermWrites.push(new TextDecoder().decode(data));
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
    resize = vi.fn(function (this: any, c: number, r: number) {
      this.cols = c;
      this.rows = r;
    });
  },
}));

// fit mock:记录调用次数(生产 FitAddon 在无 paint 时是 no-op,不会抛)。
// proposeDimensions 是 FitAddon 的既有公开 API(scheduleFit 同款):
// undefined = 渲染器还没 paint(没有 cell 度量)→ 没有可用实测。
const fitCalls = vi.hoisted(() => ({ count: 0 }));
const fitControl = vi.hoisted(() => ({
  proposed: null as { cols: number; rows: number } | null,
}));
vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class MockFitAddon {
    fit = vi.fn(() => {
      fitCalls.count += 1;
    });
    proposeDimensions = vi.fn(() => fitControl.proposed);
  },
}));

// ResizeObserver mock:测试需要手动触发补踢。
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

// —— RafStepper:rAF 回调入队,测试显式泵入 ——
// 不泵 = 后台 WKWebView(永不派发帧)。泵 = 帧正常送达。
interface RafStepper {
  pump: () => void;
  queued: () => number;
  restore: () => void;
}
function installRafStepper(): RafStepper {
  const original = window.requestAnimationFrame;
  const originalCancel = window.cancelAnimationFrame;
  const queue: FrameRequestCallback[] = [];
  window.requestAnimationFrame = ((cb: FrameRequestCallback) => {
    queue.push(cb);
    return queue.length;
  }) as typeof window.requestAnimationFrame;
  window.cancelAnimationFrame = (() => {}) as typeof window.cancelAnimationFrame;
  return {
    pump: () => {
      const cbs = queue.splice(0);
      for (const cb of cbs) {
        try {
          cb(0);
        } catch {
          /* 单个回调抛错不得阻断其余(与浏览器每帧独立调度一致) */
        }
      }
    },
    queued: () => queue.length,
    restore: () => {
      window.requestAnimationFrame = original;
      window.cancelAnimationFrame = originalCancel;
      queue.length = 0;
    },
  };
}

let rafStepper: RafStepper | null = null;
let fontsStub: { ready: Promise<unknown> } | null = null;
// jsdom 不做布局:clientWidth 恒为 0。D1 的退化路径要求「容器已布局」
// 才信实测尺寸(同 scheduleFit 的守卫),所以测试要显式给出容器宽度。
const clientWidth = { value: 0 };
const originalClientWidth = Object.getOwnPropertyDescriptor(
  Element.prototype,
  "clientWidth",
);

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  __resetShellOutputListenerForTests();
  // 模块级状态(代理尺寸 / prewarm 注册表)跨用例不复位 —— 必须清,
  // 否则上一例记录的代理尺寸会渗进下一例的尺寸判定。
  __resetPrewarmForTests();
  fitCalls.count = 0;
  fitControl.proposed = null;
  xtermWrites.length = 0;
  clientWidth.value = 0;
  Object.defineProperty(Element.prototype, "clientWidth", {
    configurable: true,
    get: () => clientWidth.value,
  });
  mockROInstances.length = 0;
  rafStepper = installRafStepper();
  fontsStub = null;
  // D1 预算收紧:测试不付真实墙钟(生产值见 Terminal.tsx 常量)。
  setD1WaitBounds({ fontsMs: 60, framesMs: 60 });
});

afterEach(() => {
  rafStepper?.restore();
  rafStepper = null;
  if (fontsStub) {
    delete (document as unknown as { fonts?: unknown }).fonts;
    fontsStub = null;
  }
  if (originalClientWidth) {
    Object.defineProperty(Element.prototype, "clientWidth", originalClientWidth);
  }
  setD1WaitBounds(null);
});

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

function Harness() {
  const tabs = useStore((s) => s.terminal.tabs);
  const activeTabId = useStore((s) => s.terminal.activeTabId);
  return <TerminalPanelMulti tabs={tabs} activeTabId={activeTabId} />;
}

function seedPendingTab(id = "tab_1") {
  useStore.setState({
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
    shellAlive: false,
    terminal: {
      tabs: [
        makeTab(id, {
          sessionId: "",
          title: "shell",
          cwd: "/",
          status: "pending",
          createdAt: 0,
        }),
      ],
      activeTabId: id,
    },
  });
}

const paneStatus = (id = "tab_1") =>
  useStore.getState().terminal.tabs[0]?.panes[id]?.status;
const paneSessionId = (id = "tab_1") =>
  useStore.getState().terminal.tabs[0]?.panes[id]?.sessionId;
const createCalls = () =>
  invokeMock.mock.calls.filter((c) => c[0] === "create_shell_session");
const closeCalls = () =>
  invokeMock.mock.calls.filter((c) => c[0] === "close_shell_session");
const appLogArgs = () =>
  invokeMock.mock.calls
    .filter((c) => c[0] === "app_log_append")
    .map(
      (c) =>
        (c[1] as {
          args?: { tag?: string; payload?: { outcome?: string; reasons?: string } };
        })?.args,
    );
const appLogTags = () => appLogArgs().map((a) => a?.tag);

// 泵若干帧(D1 的两帧是顺序 await,一帧只放行一级)。
async function pumpFrames(times = 8): Promise<void> {
  for (let i = 0; i < times; i++) {
    rafStepper?.pump();
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10));
    });
  }
}

describe("Task 6D — D1 在后台 WKWebView(无帧 / 无字体 / 无历史)下仍建真实 PTY", () => {
  it("帧永不送达 → 仍走真实 createShellSession,pane 落 alive,且无 d1-timeout", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_bg_frames" };
      return undefined;
    });
    seedPendingTab();
    render(<Harness />);

    // 不泵帧 = 后台 WKWebView:requestAnimationFrame 永不回调。
    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    expect(paneSessionId()).toBe("sid_bg_frames");
    // 真实 IPC(不是假 session):createShellSession 被真实调用一次。
    expect(createCalls()).toHaveLength(1);
    // 没有走看门狗超时路径(那正是真机症状)。
    expect(appLogTags()).not.toContain("d1-timeout");
    expect(appLogTags()).not.toContain("d1-give-up");
    // 退化诊断:记「帧超时」这一元数据。
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-degraded" &&
          (a?.payload?.reasons ?? "").includes("frames-timeout"),
      ),
    ).toBe(true);
    // 没有帧 → 没有可信实测尺寸 → 不调用 fit(改走安全尺寸回退)。
    expect(fitCalls.count).toBe(0);
    // 退化尺寸 = 终端构造默认(80×24),经 normalizeTerminalSize 夹紧。
    const args = createCalls()[0]?.[1] as { args: { cols: number; rows: number } };
    expect(args.args.cols).toBe(80);
    expect(args.args.rows).toBe(24);
  });

  it("有代理尺寸时,退化路径用代理尺寸建 PTY(项目既有安全回退)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_bg_proxy" };
      return undefined;
    });
    // 另一个 pane 实测到的尺寸(全局代理尺寸回退的来源)。
    recordFittedPtySize("tab_other", 177, 45);
    seedPendingTab();
    render(<Harness />);

    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    const args = createCalls()[0]?.[1] as { args: { cols: number; rows: number } };
    expect(args.args.cols).toBe(177);
    expect(args.args.rows).toBe(45);
    expect(createCalls()).toHaveLength(1);
  });

  it("帧迟到但渲染器已有度量时,退化路径仍用实测尺寸建 PTY", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_bg_measured" };
      return undefined;
    });
    // 容器已布局 + 渲染器有 cell 度量(帧迟到,不是没 paint)。
    clientWidth.value = 400;
    fitControl.proposed = { cols: 52, rows: 24 };
    seedPendingTab();
    render(<Harness />);

    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    const args = createCalls()[0]?.[1] as { args: { cols: number; rows: number } };
    expect(args.args.cols).toBe(52);
    expect(args.args.rows).toBe(24);
    expect(createCalls()).toHaveLength(1);
  });

  it("document.fonts.ready 永不 settle → 仍走真实 createShellSession", async () => {
    // jsdom 没有 FontFaceSet —— 模拟真实浏览器的「字体一直加载不完」。
    fontsStub = { ready: new Promise(() => {}) };
    Object.defineProperty(document, "fonts", {
      configurable: true,
      get: () => fontsStub,
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_bg_fonts" };
      return undefined;
    });
    seedPendingTab();
    render(<Harness />);

    // 帧照常送达(只有字体不 settle):帧在预算内到位 → 实测尺寸可信。
    await pumpFrames();
    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    expect(paneSessionId()).toBe("sid_bg_fonts");
    expect(createCalls()).toHaveLength(1);
    expect(appLogTags()).not.toContain("d1-timeout");
    // 字体超时本身不使实测尺寸不可信(帧照常送达 → fit 照常测量)。
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-degraded" &&
          (a?.payload?.reasons ?? "").includes("fonts-timeout"),
      ),
    ).toBe(true);
    expect(fitCalls.count).toBeGreaterThan(0);
  });

  it("历史准备永不返回 → 降级为「无历史回放」,PTY 照常创建", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return new Promise(() => {}); // 永不返回
      }
      if (cmd === "create_shell_session") return { session_id: "sid_bg_history" };
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab();
    render(<Harness />);

    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    expect(paneSessionId()).toBe("sid_bg_history");
    expect(createCalls()).toHaveLength(1);
    expect(appLogTags()).not.toContain("d1-timeout");
  });

  it("迟到的结果不建第二个 PTY、不覆盖已落地的 session", async () => {
    let releasePrepare!: (v: { replay_id: string; truncated: boolean }) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return new Promise((resolve) => {
          releasePrepare = resolve;
        });
      }
      if (cmd === "create_shell_session") return { session_id: "sid_late_1" };
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab();
    render(<Harness />);

    // 历史预算到期 → D1 走退化路径建 PTY(此时帧/字体也超时)。
    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    expect(createCalls()).toHaveLength(1);
    const sessionAfterCreate = paneSessionId();

    // 迟到:历史 lease 到达(必须被丢弃,不得泄漏)+ 帧被泵入(迟到的帧
    // 不得触发第二次建会话)。
    await act(async () => {
      releasePrepare({ replay_id: "replay-late", truncated: false });
      await new Promise((r) => setTimeout(r, 50));
    });
    rafStepper?.pump();
    await act(async () => {
      await new Promise((r) => setTimeout(r, 100));
    });

    expect(createCalls()).toHaveLength(1);
    expect(paneSessionId()).toBe(sessionAfterCreate);
    // 迟到的 replay lease 被丢弃(不泄漏 Rust 侧 replay 容量)。
    await expect
      .poll(
        () =>
          invokeMock.mock.calls.filter(
            (c) => c[0] === "discard_scrollback_replay",
          ).length,
        { timeout: POLL_TIMEOUT_MS },
      )
      .toBeGreaterThan(0);
  });

  it("退化路径在飞时重复触发(切走切回 + RO 补踢)只建一个 PTY", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_single" };
      return undefined;
    });
    seedPendingTab();
    render(<Harness />);

    // 退化路径在飞(帧不送达)时:切走 → 切回 + RO 补踢。
    act(() => {
      useStore.getState().setActiveTabId("tab_other");
    });
    act(() => {
      useStore.getState().setActiveTabId("tab_1");
    });
    act(() => {
      for (const ro of mockROInstances) ro.cb();
    });

    await expect.poll(() => paneStatus(), { timeout: POLL_TIMEOUT_MS }).toBe("alive");
    await act(async () => {
      await new Promise((r) => setTimeout(r, 100));
    });
    expect(createCalls()).toHaveLength(1);
    expect(paneSessionId()).toBe("sid_single");
    expect(appLogTags()).not.toContain("d1-timeout");
  });

  it("退化路径在飞时卸载 → 不建 PTY、不泄漏会话", async () => {
    let releaseCreate!: (v: { session_id: string }) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") {
        return new Promise((resolve) => {
          releaseCreate = resolve;
        });
      }
      return undefined;
    });
    seedPendingTab();
    const view = render(<Harness />);

    // 等到真实 IPC 发出(帧预算到期后 D1 走到 createShellSession)。
    await expect
      .poll(() => createCalls().length, { timeout: POLL_TIMEOUT_MS })
      .toBe(1);

    // 卸载(等价于关闭 tab):attempt 变 stale → 已建出的会话走孤儿清理。
    view.unmount();
    await act(async () => {
      releaseCreate({ session_id: "sid_orphan" });
      await new Promise((r) => setTimeout(r, 100));
    });

    // 会话不得落进 store;已建出的会话必须被关闭(不泄漏 PTY)。
    expect(paneSessionId()).toBe("");
    await expect
      .poll(() => closeCalls().length, { timeout: POLL_TIMEOUT_MS })
      .toBe(1);
    const closeArgs = closeCalls()[0]?.[1] as { session_id?: string };
    expect(closeArgs?.session_id).toBe("sid_orphan");
  });
});

// ─── Task 6D round 1(review I1 / I2) ────────────────────────────────────
//
// I2:静态历史准备与「真实 PTY 创建」解耦 —— prepare 先发起(不挡路),
//     PTY 立刻建;lease 只有在「快照早于新会话输出」时才可用,否则按
//     「迟到 lease」丢弃(不得污染新实例)。前台的静态回放不再因为
//     「为了建 PTY」而被强加数据丢失期限。
// I1:退化分支不得绕过 isActiveNow —— 可见但非 active 的 split pane
//     在没有实测/代理尺寸时,保持既有语义(不建错尺寸的 PTY)。
describe("Task 6D round 1 — 历史准备与 PTY 创建解耦 + isActiveNow 语义", () => {
  const paneOf = (tabId: string, paneId: string) =>
    useStore.getState().terminal.tabs
      .find((t) => t.id === tabId)
      ?.panes[paneId];

  it("prepare 在 PTY 之前落定 → 保留回放(pre-PTY-settled lease)", async () => {
    // prepare 立即返回(在 D1 建 PTY 之前就落定)→ 快照早于新会话输出。
    const callOrder: string[] = [];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        callOrder.push("prepare");
        return { replay_id: "replay-early", truncated: false };
      }
      if (cmd === "create_shell_session") {
        callOrder.push("create");
        return { session_id: "sid_early_history" };
      }
      if (cmd === "read_scrollback_chunk") {
        callOrder.push("replay");
        return { data: "STATIC-EARLY\n", next_offset: 0, done: true };
      }
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab("tab_early");
    render(<Harness />);

    await expect
      .poll(() => paneStatus("tab_early"), { timeout: POLL_TIMEOUT_MS })
      .toBe("alive");
    expect(paneSessionId("tab_early")).toBe("sid_early_history");
    // prepare 先落定,PTY 后创建 —— 顺序证据成立。
    expect(callOrder.indexOf("prepare")).toBeLessThan(callOrder.indexOf("create"));
    // 静态回放照旧保留。
    await expect
      .poll(() => callOrder.filter((c) => c === "replay").length, {
        timeout: POLL_TIMEOUT_MS,
      })
      .toBeGreaterThan(0);
    expect(xtermWrites.join("")).toContain("STATIC-EARLY");
    // 历史没有降级。
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-degraded" &&
          (a?.payload?.reasons ?? "").includes("history-degraded"),
      ),
    ).toBe(false);
  });

  it("prepare 晚于 PTY 落定 → 不回放 / 不重复 / discard + history-degraded", async () => {
    // prepare 在 PTY 创建之后才返回:快照可能已含新会话首批输出。
    const callOrder: string[] = [];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        // 晚于 PTY 创建(D1 在字体/帧等待后就建 PTY)。
        await new Promise((r) => setTimeout(r, 400));
        callOrder.push("prepare");
        return { replay_id: "replay-late", truncated: false };
      }
      if (cmd === "create_shell_session") {
        callOrder.push("create");
        return { session_id: "sid_late_history" };
      }
      if (cmd === "read_scrollback_chunk") {
        callOrder.push("replay");
        return { data: "STATIC-LATE\n", next_offset: 0, done: true };
      }
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab("tab_latehist");
    render(<Harness />);

    // PTY 先落地(不等 prepare):创建发生在 prepare 落定之前。
    await expect
      .poll(() => createCalls().length, { timeout: POLL_TIMEOUT_MS })
      .toBe(1);
    await expect
      .poll(() => paneStatus("tab_latehist"), { timeout: POLL_TIMEOUT_MS })
      .toBe("alive");

    // 迟到的 lease 必须被丢弃,不得回放(否则新会话的首批输出会重复)。
    await expect
      .poll(
        () =>
          invokeMock.mock.calls.filter(
            (c) => c[0] === "discard_scrollback_replay",
          ).length,
        { timeout: POLL_TIMEOUT_MS },
      )
      .toBeGreaterThan(0);
    // 顺序证据:PTY 先建,prepare 后落定 → 快照可能晚于新会话输出。
    expect(callOrder.indexOf("create")).toBeLessThan(callOrder.indexOf("prepare"));
    expect(callOrder).not.toContain("replay");
    expect(xtermWrites.join("")).not.toContain("STATIC-LATE");
    // 明确的历史降级提示。
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-degraded" &&
          (a?.payload?.reasons ?? "").includes("history-degraded"),
      ),
    ).toBe(true);
    expect(paneSessionId("tab_latehist")).toBe("sid_late_history");
    expect(createCalls()).toHaveLength(1);
  });

  it("prepare 永不返回 → 不阻塞 PTY,lease 被丢弃 + history-degraded", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") return new Promise(() => {});
      if (cmd === "create_shell_session") return { session_id: "sid_never" };
      if (cmd === "read_scrollback_chunk") {
        return { data: "STATIC-NEVER\n", next_offset: 0, done: true };
      }
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab("tab_never");
    render(<Harness />);

    // PTY 不为等历史而推迟。
    await expect
      .poll(() => createCalls().length, { timeout: POLL_TIMEOUT_MS })
      .toBe(1);
    await expect
      .poll(() => paneStatus("tab_never"), { timeout: POLL_TIMEOUT_MS })
      .toBe("alive");
    expect(
      appLogArgs().some(
        (a) =>
          a?.tag === "d1-degraded" &&
          (a?.payload?.reasons ?? "").includes("history-degraded"),
      ),
    ).toBe(true);
    expect(xtermWrites.join("")).not.toContain("STATIC-NEVER");
  });

  it("关闭/卸载:attempt 取消后迟到的 lease 仍被丢弃(不泄漏,不写进任何实例)", async () => {
    let releasePrepare!: (v: { replay_id: string; truncated: boolean }) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return new Promise((resolve) => {
          releasePrepare = resolve;
        });
      }
      if (cmd === "create_shell_session") return { session_id: "sid_unmount" };
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab("tab_unmount");
    const view = render(<Harness />);

    await expect.poll(() => invokeMock.mock.calls.some(
      (c) => c[0] === "prepare_scrollback_replay",
    )).toBe(true);

    // 卸载(等价于关闭 tab):本轮 attempt 结束。
    view.unmount();
    await act(async () => {
      releasePrepare({ replay_id: "replay-after-unmount", truncated: false });
      await new Promise((r) => setTimeout(r, 200));
    });

    // 迟到的 lease 必须被丢弃(不留在 Rust 侧)。
    await expect
      .poll(
        () =>
          invokeMock.mock.calls.filter(
            (c) => c[0] === "discard_scrollback_replay",
          ).length,
        { timeout: POLL_TIMEOUT_MS },
      )
      .toBeGreaterThan(0);
    expect(xtermWrites.join("")).not.toContain("replay-after-unmount");
  });

  it("正常顺序:静态历史在 PTY 落地之后回放,顺序不变(历史先、live 后)", async () => {
    const callOrder: string[] = [];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "prepare_scrollback_replay") {
        return { replay_id: "replay-normal", truncated: false };
      }
      if (cmd === "create_shell_session") {
        callOrder.push("create");
        return { session_id: "sid_normal_order" };
      }
      if (cmd === "read_scrollback_chunk") {
        callOrder.push("replay");
        return { data: "STATIC-OK\n", next_offset: 0, done: true };
      }
      return undefined;
    });
    useStore.setState({ scrollbackPersistence: true });
    seedPendingTab("tab_order");
    render(<Harness />);

    await expect
      .poll(() => paneStatus("tab_order"), { timeout: POLL_TIMEOUT_MS })
      .toBe("alive");
    await expect
      .poll(() => callOrder.filter((c) => c === "replay").length, {
        timeout: POLL_TIMEOUT_MS,
      })
      .toBeGreaterThan(0);
    // PTY 先落地,静态历史后回放(round 1 的解耦语义)。
    expect(callOrder.indexOf("create")).toBeLessThan(callOrder.indexOf("replay"));
    // 静态回放正文进了终端,本轮没有走退化(历史未降级)。
    expect(xtermWrites.join("")).toContain("STATIC-OK");
  });

  it("I1:可见但非 active 的 split pane 在退化分支里不建 PTY(保持 pending,不重复创建)", async () => {
    // 同 tab 两个 pane:tab_split_b 是 active pane,tab_split_a 不是 —— 两者
    // 容器都可见(隐藏只发生在 tab 级),但 tab_split_a 的 isActiveNow 为 false。
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/" },
      shellAlive: false,
      terminal: {
        tabs: [
          {
            id: "tab_split",
            layout: { kind: "leaf", paneId: "tab_split_a" },
            panes: {
              tab_split_a: {
                id: "tab_split_a",
                sessionId: "",
                title: "shell",
                cwd: "/",
                hasForeground: false,
                status: "pending",
                createdAt: 0,
              },
              tab_split_b: {
                id: "tab_split_b",
                sessionId: "",
                title: "shell",
                cwd: "/",
                hasForeground: false,
                status: "pending",
                createdAt: 1,
              },
            },
            activePaneId: "tab_split_b",
            createdAt: 1,
          },
        ],
        activeTabId: "tab_split",
      },
    });
    // 帧永不送达(退化路径)+ 没有代理尺寸 + 容器没有实测。
    clientWidth.value = 0;
    fitControl.proposed = null;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "create_shell_session") return { session_id: "sid_split" };
      return undefined;
    });
    render(<Harness />);

    // 非 active 的 pane:不得被按 80×24 建出 PTY(pre-fix 语义:无代理尺寸
    // → 有界重试,耗尽翻 dead;绝不用错尺寸建会话)。
    await act(async () => { await new Promise((r) => setTimeout(r, 300)); });
    expect(paneOf("tab_split", "tab_split_a")?.status).toBe("pending");
    expect(paneOf("tab_split", "tab_split_a")?.sessionId).toBe("");
    // 不得为这个 pane 建 PTY(active 的那个 pane 建不建与本断言无关)。
    const createdFor = (paneId: string) =>
      invokeMock.mock.calls.filter(
        (c) =>
          c[0] === "create_shell_session" &&
          (c[1] as { args?: { tab_id?: string } })?.args?.tab_id === paneId,
      );
    expect(createdFor("tab_split_a")).toHaveLength(0);
    // 不重复创建:重试链不得反复建会话。
    await act(async () => { await new Promise((r) => setTimeout(r, 300)); });
    expect(createdFor("tab_split_a")).toHaveLength(0);
  });
});
