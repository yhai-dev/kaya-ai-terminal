import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Terminal as XTerm } from "@xterm/xterm";
import { useStore } from "../store";
import * as tauriModule from "../tauri";
import { __resetShellOutputListenerForTests } from "../tauri";
import {
  setActiveXtermRef,
  installShellOutputRouter,
  markScrollbackBuffering,
  streamScrollbackThenLive,
  __testResetShellOutputRouterForTests,
  __resetParserCreditForTests,
  __flushPendingOutputForTests,
} from "../terminalTabs";

const utf8 = (value: string): Uint8Array => new TextEncoder().encode(value);

function seedTab(paneId: string, sessionId: string) {
  useStore.setState({
    terminal: {
      tabs: [{
        id: "tab_" + paneId,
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
      }],
      activeTabId: "tab_" + paneId,
    },
  } as never);
}

async function flushXterm(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 50));
}

describe("static history handoff with a real xterm parser", () => {
  let originalMatchMedia: typeof window.matchMedia | undefined;
  let originalGetContext: typeof HTMLCanvasElement.prototype.getContext;
  beforeEach(() => {
    __testResetShellOutputRouterForTests();
    originalMatchMedia = window.matchMedia;
    originalGetContext = HTMLCanvasElement.prototype.getContext;
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn((media: string) => ({
        matches: false,
        media,
        onchange: null,
        addListener: vi.fn(),
        removeListener: vi.fn(),
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
        dispatchEvent: vi.fn(() => false),
      })),
    });
    HTMLCanvasElement.prototype.getContext = ((
      type: string,
    ) => type === "2d" ? {
      font: "",
      measureText: (text: string) => ({ width: text.length * 7 }),
    } : null) as typeof HTMLCanvasElement.prototype.getContext;
  });
  afterEach(() => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      writable: true,
      value: originalMatchMedia,
    });
    HTMLCanvasElement.prototype.getContext = originalGetContext;
  });

  it("plain static text generates no responses; new-session DA/OSC/DECRPM/CPR queries still do", async () => {
    seedTab("pane_static", "session_static");
    const term = new XTerm({ cols: 80, rows: 24, allowProposedApi: true });
    const host = document.createElement("div");
    document.body.appendChild(host);
    term.open(host);
    const responses: string[] = [];
    term.onData((data) => responses.push(data));
    setActiveXtermRef("pane_static", { write: (data, callback) => term.write(data, callback) });
    markScrollbackBuffering("pane_static");

    let sent = false;
    await streamScrollbackThenLive("pane_static", "session_static", async () => {
      if (sent) return null;
      sent = true;
      return { bytes: utf8("OLD-HISTORY\r\nprompt$ "), degraded: false };
    });
    await flushXterm();
    expect(responses).toEqual([]);
    expect(term.buffer.active.getLine(0)?.translateToString(true)).toBe("OLD-HISTORY");
    expect(term.buffer.active.getLine(1)?.translateToString(true)).toBe("prompt$ ");

    term.write("\x1b[>c\x1b]11;?\x07\x1b[?2026$p\x1b[6n");
    await flushXterm();
    expect(responses.length).toBeGreaterThanOrEqual(3);
    expect(responses.some((data) => data.includes("c"))).toBe(true);
    expect(responses.some((data) => data.includes("\x1b]11;rgb:"))).toBe(true);
    expect(responses.some((data) => data.includes("$y"))).toBe(true);
    expect(responses.some((data) => data.endsWith("R"))).toBe(true);
    term.dispose();
    host.remove();
  });

  it("starts every LF-only projected history row at column zero in production xterm mode", async () => {
    seedTab("pane_lf_history", "session_lf_history");
    const term = new XTerm({ cols: 80, rows: 24, convertEol: false });
    setActiveXtermRef("pane_lf_history", {
      write: (data, callback) => term.write(data, callback),
    });
    markScrollbackBuffering("pane_lf_history");

    let sent = false;
    await streamScrollbackThenLive("pane_lf_history", "session_lf_history", async () => {
      if (sent) return null;
      sent = true;
      return { bytes: utf8("first\nsecond\nthird"), degraded: false };
    });
    await flushXterm();

    expect(term.buffer.active.getLine(0)?.translateToString(true)).toBe("first");
    expect(term.buffer.active.getLine(1)?.translateToString(true)).toBe("second");
    expect(term.buffer.active.getLine(2)?.translateToString(true)).toBe("third");
    expect(term.buffer.active.cursorX).toBe(0);
    term.dispose();
  });

  it("static history does not inject replay mode-reset bytes", async () => {
    seedTab("pane_no_reset", "session_no_reset");
    const term = new XTerm({ cols: 80, rows: 24 });
    const writes: string[] = [];
    setActiveXtermRef("pane_no_reset", {
      write: (data) => {
        writes.push(new TextDecoder().decode(data));
        term.write(data);
      },
    });
    markScrollbackBuffering("pane_no_reset");
    let sent = false;
    await streamScrollbackThenLive("pane_no_reset", "session_no_reset", async () => {
      if (sent) return null;
      sent = true;
      return { bytes: utf8("line1\r\nline2"), degraded: false };
    });
    await flushXterm();
    expect(writes).toEqual(["line1\r\nline2", "\r\n"]);
    expect(term.buffer.active.cursorX).toBe(0);
    expect(term.buffer.active.cursorY).toBe(2);
    term.dispose();
  });

  it("separates unterminated static history from the first early live prompt", async () => {
    const tauriModule = await import("../tauri");
    let emitLive: ((payload: { session_id: string; kind: string; data: string }) => void) | null = null;
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(async (handler) => {
      emitLive = handler;
      return () => {};
    });
    await installShellOutputRouter();
    seedTab("pane_history_boundary", "session_history_boundary");
    const term = new XTerm({ cols: 80, rows: 24, convertEol: false });
    setActiveXtermRef("pane_history_boundary", {
      write: (data, callback) => term.write(data, callback),
    });
    markScrollbackBuffering("pane_history_boundary");

    let sent = false;
    const handoff = streamScrollbackThenLive(
      "pane_history_boundary",
      "session_history_boundary",
      async () => {
        if (sent) return null;
        sent = true;
        return { bytes: utf8("history-tail"), degraded: false };
      },
    );
    const live = utf8("prompt$ ");
    emitLive!({
      session_id: "session_history_boundary",
      kind: "stdout",
      data: btoa(String.fromCharCode(...live)),
    });
    await handoff;
    await flushXterm();

    expect(term.buffer.active.getLine(0)?.translateToString(true)).toBe("history-tail");
    expect(term.buffer.active.getLine(1)?.translateToString(true)).toBe("prompt$ ");
    term.dispose();
  });
});

// ─── T6 fix round 1:deferred synchronous _action throw(真实 WriteBuffer)──
//
// 场景:_innerWrite 经 setTimeout(0) 调度(_scheduleInnerWrite)时,
// _action 的**纯同步 throw** 不经 Terminal writer 的 inline try/catch,
// 也不经 promise-rejection 的 parse-fail 锚点 —— 异常落在 timer 回调,
// 失败帧停在 _bufferOffset,onParsed 永不触发 → 会话静默楔死。
// 这里用**真实 WriteBuffer 调度**驱动:第 1 次 _action 返回 20ms 后
// resolve 的 promise(走异步分支 → .then(l) → 预算耗尽 → setTimeout
// 调度),第 2 次 _action 同步 throw(发生在 timer 回调里)。fix1 补丁
// 必须把它接到 __yhXtermParseFail,凭 onParsed 上的 __yhSessionId
// 精确关闭该 session,且不产生任何继续 emit/ACK 的假象。
describe("T6 fix1 — deferred sync throw 归因与精确关闭(真实 WriteBuffer)", () => {
  let originalMatchMedia: typeof window.matchMedia | undefined;
  let originalGetContext: typeof HTMLCanvasElement.prototype.getContext;
  let capturedHandler:
    | ((p: {
        session_id: string;
        kind: string;
        data: string;
        seq?: string;
        raw_bytes?: string;
      }) => void)
    | null = null;
  let ackMock: ReturnType<typeof vi.spyOn>;
  let closeShellMock: ReturnType<typeof vi.spyOn>;

  const b64 = (body: string) => {
    const bytes = new TextEncoder().encode(body);
    let bin = "";
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin);
  };
  const frame = (sessionId: string, seq: number, body: string) => ({
    session_id: sessionId,
    kind: "stdout",
    data: b64(body),
    seq: String(seq),
    raw_bytes: String(new TextEncoder().encode(body).length),
  });

  beforeEach(async () => {
    // 与 static-history describe 同款 jsdom 补齐(真实 browser
    // CoreBrowserTerminal 需要 matchMedia / 2d measureText)。
    originalMatchMedia = window.matchMedia;
    originalGetContext = HTMLCanvasElement.prototype.getContext;
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn((media: string) => ({
        matches: false,
        media,
        onchange: null,
        addListener: vi.fn(),
        removeListener: vi.fn(),
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
        dispatchEvent: vi.fn(() => false),
      })),
    });
    HTMLCanvasElement.prototype.getContext = ((
      type: string,
    ) => type === "2d" ? {
      font: "",
      measureText: (text: string) => ({ width: text.length * 7 }),
    } : null) as typeof HTMLCanvasElement.prototype.getContext;
    __resetShellOutputListenerForTests();
    __testResetShellOutputRouterForTests();
    __resetParserCreditForTests();
    capturedHandler = null;
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
      async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
        capturedHandler = h as typeof capturedHandler;
        return () => {};
      },
    );
    ackMock = vi.spyOn(tauriModule, "shellOutputAck").mockResolvedValue();
    vi.spyOn(tauriModule, "shellOutputReset").mockResolvedValue({ reset_watermark: "1" });
    closeShellMock = vi
      .spyOn(tauriModule, "closeShellSession")
      .mockResolvedValue();
    await installShellOutputRouter();
  });

  afterEach(() => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      writable: true,
      value: originalMatchMedia,
    });
    HTMLCanvasElement.prototype.getContext = originalGetContext;
    vi.restoreAllMocks();
  });

  it("deferred sync throw:钩子归因到正确 session,精确 close 一次,无继续 ACK", async () => {
    seedTab("pane_fix1", "sess_fix1");
    const term = new XTerm({ cols: 80, rows: 24, allowProposedApi: true });
    const host = document.createElement("div");
    document.body.appendChild(host);
    term.open(host);
    let writeCount = 0;
    setActiveXtermRef("pane_fix1", {
      write: (d, cb) => {
        writeCount += 1;
        term.write(d, cb);
      },
    });

    // frame 1(触发 reset,mock 立即 resolve)+ frame 2 合并成一次
    // term.write;其 onParsed 挂 __yhSessionId。
    capturedHandler!(frame("sess_fix1", 1, "ok"));
    capturedHandler!(frame("sess_fix1", 2, "boom"));
    __flushPendingOutputForTests("pane_fix1");
    expect(writeCount).toBe(1);

    // 劫持 WriteBuffer._action(真实实例):
    // 第 1 次返回 20ms 后 resolve 的 promise(走异步分支);
    // 第 2 次同步 throw —— 由 .then(l) 预算耗尽后的 setTimeout(0)
    // 调度触发 = deferred 路径。
    const core = term as unknown as {
      _core?: { _writeBuffer?: { _action?: unknown } };
      coreService?: { _writeBuffer?: { _action?: unknown } };
    };
    const wb = core._core?._writeBuffer ?? core.coreService?._writeBuffer;
    expect(wb).toBeTruthy();
    let actionCalls = 0;
    (wb as { _action: unknown })._action = () => {
      actionCalls += 1;
      if (actionCalls === 1) {
        return new Promise<void>((resolve) => setTimeout(resolve, 20));
      }
      throw new Error("deferred sync boom (test)");
    };

    // frame 3:楔死后到达,不得产生继续 emit/ACK 的假象。
    capturedHandler!(frame("sess_fix1", 3, "after"));

    // 等 deferred 调度发生(timer 20ms + setTimeout(0))。
    let closed = false;
    for (let i = 0; i < 100 && !closed; i++) {
      await new Promise((r) => setTimeout(r, 10));
      closed = closeShellMock.mock.calls.length > 0;
    }

    // 归因:钩子凭 onParsed.__yhSessionId 精确关闭 sess_fix1,恰好一次。
    expect(closeShellMock).toHaveBeenCalledTimes(1);
    expect(closeShellMock).toHaveBeenCalledWith("sess_fix1");
    // 无 ACK 假象:onParsed 从未触发,frame 3 也没有被消费。
    expect(ackMock).not.toHaveBeenCalled();
    // _action 被调了 2 次(inline 1 次 + deferred 1 次)——证明真实
    // WriteBuffer 调度路径被驱动,而非直接调钩子。
    expect(actionCalls).toBe(2);

    term.dispose();
    host.remove();
  });
});
