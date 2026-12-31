// Window close-requested intercept (round-76).
//
// Why this exists: macOS ⌘W triggers NSWindow.performClose: at the OS
// level, BYPASSING the WKWebView keydown handler entirely.  The previous
// architecture's `window.addEventListener("keydown", …)` listener caught
// the event on Chromium / Playwright (where it reached JS first) but
// silently failed on real macOS devices, closing the entire app instead
// of the active tab.  User complaint 2026-07-07:
//
//   "command + w 直接把整个应用杀了" — round-75 follow-up.
//
// This test suite locks down the contract of
// `installWindowCloseIntercept` (src/lib/tauri.ts):
//   - handler is invoked when CloseRequested fires
//   - if handler returns "intercept" → event.preventDefault() is called
//     (the window stays open)
//   - if handler returns "allow" → no preventDefault (the window closes)
//   - install is idempotent: a second call returns the same unlisten fn
//   - ⌘Q is NOT routed through here (verify by reading the App.tsx boot
//     effect: it does NOT install an `applicationShouldTerminate`
//     listener, so quit-the-app behavior is unchanged on macOS)

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  installWindowCloseIntercept,
  __resetWindowCloseInterceptForTests,
  markKeyboardClosePending,
  isKeyboardClosePending,
  __resetKeyboardClosePendingForTests,
  markAppCloseConfirmed,
  isAppCloseConfirmed,
  __resetAppCloseConfirmedForTests,
  requestAppClose,
  type WindowCloseDecision,
} from "../tauri";
import { getCurrentWindowMock } from "../../test/setup";

interface FakeCloseEvent {
  preventDefault: () => void;
  prevented: boolean;
}

function makeFakeEvent(): FakeCloseEvent {
  return {
    preventDefault: () => {},
    prevented: false,
  };
}

describe("installWindowCloseIntercept — round-76", () => {
  let lastHandler:
    | ((event: FakeCloseEvent) => Promise<WindowCloseDecision>)
    | null = null;
  let onCloseRequestedMock: ReturnType<typeof vi.fn>;

  beforeEach(async () => {
    __resetWindowCloseInterceptForTests();
    lastHandler = null;
    onCloseRequestedMock = vi.fn(async (_h: unknown) => () => {});
    getCurrentWindowMock.mockReset();
    getCurrentWindowMock.mockImplementation(() => ({
      onCloseRequested: onCloseRequestedMock,
      // Round-91: requestAppClose() now calls getCurrentWindow().close();
      // this test doesn't exercise that path, so the no-op default is fine.
      close: vi.fn(async () => {}),
      // Round-128: allow path calls window.destroy().
      destroy: vi.fn(async () => {}),
    }));
    onCloseRequestedMock.mockImplementation((h: unknown) => {
      lastHandler = h as typeof lastHandler & {};
      return Promise.resolve(() => {});
    });
  });

  afterEach(() => {
    __resetWindowCloseInterceptForTests();
    __resetAppCloseConfirmedForTests();
    vi.clearAllMocks();
  });

  it("registers the handler via getCurrentWindow().onCloseRequested", async () => {
    const handler = vi.fn(async () => "allow" as const);
    await installWindowCloseIntercept(handler);
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(1);
    expect(lastHandler).not.toBeNull();
  });

  it("when handler returns 'intercept', event.preventDefault() is called", async () => {
    const ev = makeFakeEvent();
    let calls = 0;
    const evWithCounter: FakeCloseEvent = {
      preventDefault: () => {
        calls++;
      },
      prevented: false,
    };
    await installWindowCloseIntercept(async (): Promise<WindowCloseDecision> => "intercept");
    expect(lastHandler).not.toBeNull();
    await lastHandler!(evWithCounter);
    expect(calls).toBe(1);
    void ev;
  });

  it("when handler returns 'allow', event.preventDefault() is NOT called", async () => {
    const ev = makeFakeEvent();
    let calls = 0;
    const evWithCounter: FakeCloseEvent = {
      preventDefault: () => {
        calls++;
      },
      prevented: false,
    };
    await installWindowCloseIntercept(async (): Promise<WindowCloseDecision> => "allow");
    await lastHandler!(evWithCounter);
    expect(calls).toBe(0);
    void ev;
  });

  it("when handler returns 'allow', we do NOT self-destroy — Tauri's onCloseRequested wrapper owns it (round-129 root-cause fix)", async () => {
    await installWindowCloseIntercept(async (): Promise<WindowCloseDecision> => "allow");
    await lastHandler!(makeFakeEvent());
    const win = getCurrentWindowMock.mock.results.at(-1)?.value as {
      destroy: ReturnType<typeof vi.fn>;
      close: ReturnType<typeof vi.fn>;
    };
    // round-129 真根因: round-122 误删 core:window:allow-destroy,
    // 而 @tauri-apps/api 的 onCloseRequested wrapper 在 handler 未
    // preventDefault 时内部固定 `await this.destroy()` — 该 invoke
    // 被 ACL 静默拒绝 → "确认后 app 不关闭"。round-128 误诊为 dev
    // build default close 失效并在此显式 destroy()(同一个被拒命令,
    // rejection 中断 handler)。round-129 恢复权限后, allow 路径只需
    // return, destroy 由 Tauri wrapper 完成 — 本测试锁定我们【不】
    // 自己调 destroy/close, 防止回退到 round-128 的双重 destroy。
    // 权限存在性由 Rust tripwire
    // capabilities_default_has_exactly_4_permissions 锁定。
    expect(win.destroy).not.toHaveBeenCalled();
    expect(win.close).not.toHaveBeenCalled();
  });

  it("handler can decide async (returns a Promise<WindowCloseDecision>)", async () => {
    const ev = makeFakeEvent();
    let calls = 0;
    const evWithCounter: FakeCloseEvent = {
      preventDefault: () => {
        calls++;
      },
      prevented: false,
    };
    await installWindowCloseIntercept(async (): Promise<WindowCloseDecision> => {
      // simulate a 5ms async close-tab flow before deciding
      await new Promise((r) => setTimeout(r, 5));
      return "intercept";
    });
    await lastHandler!(evWithCounter);
    expect(calls).toBe(1);
    void ev;
  });

  it("handler can decide synchronously (returns WindowCloseDecision)", async () => {
    const ev = makeFakeEvent();
    let calls = 0;
    const evWithCounter: FakeCloseEvent = {
      preventDefault: () => {
        calls++;
      },
      prevented: false,
    };
    await installWindowCloseIntercept(() => "allow");
    await lastHandler!(evWithCounter);
    expect(calls).toBe(0);
    void ev;
  });

  it("install is idempotent: second install call does NOT register a new listener", async () => {
    const handler1 = vi.fn(async () => "allow" as const);
    const handler2 = vi.fn(async () => "intercept" as const);
    await installWindowCloseIntercept(handler1);
    await installWindowCloseIntercept(handler2);
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(1);
    // first installed handler is the one used
    const ev: FakeCloseEvent = makeFakeEvent();
    await lastHandler!(ev);
    expect(handler1).toHaveBeenCalled();
    expect(handler2).not.toHaveBeenCalled();
  });

  it("concurrent install while registration is in flight registers exactly ONE listener (v2.0.1 race fix)", async () => {
    // 双弹窗根因(~/.kaya/logs 实证:2026-08-15 一次关闭手势 2 个
    // handler、08-09 4 个 → confirmDialog singleton 连环顶替,用户
    // 看到"弹两次"):await onCloseRequested 挂起期间 singleton 未
    // 赋值,两个并发 install(App.tsx effect 因 locale/HMR 重跑)双
    // 双通过 null 检查 → 重复注册且先注册的成为孤儿。修复后并发调
    // 用复用同一次注册。
    let resolveRegistration: ((unlisten: () => void) => void) | null =
      null;
    onCloseRequestedMock.mockImplementation(
      (h: unknown) =>
        new Promise<() => void>((resolve) => {
          lastHandler = h as typeof lastHandler & {};
          resolveRegistration = resolve;
        }),
    );
    const handler1 = vi.fn(async () => "allow" as const);
    const handler2 = vi.fn(async () => "intercept" as const);
    const p1 = installWindowCloseIntercept(handler1);
    const p2 = installWindowCloseIntercept(handler2); // 注册仍在挂起
    resolveRegistration!(() => {});
    const [u1, u2] = await Promise.all([p1, p2]);
    // 只注册了一次,且两个调用拿到同一个 unlisten
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(1);
    expect(u1).toBe(u2);
    // 生效的是第一个 handler
    await lastHandler!(makeFakeEvent());
    expect(handler1).toHaveBeenCalled();
    expect(handler2).not.toHaveBeenCalled();
  });

  it("unlisten clears the singleton: re-install after unlisten registers a FRESH listener (locale-switch regression)", async () => {
    // App.tsx 的 close-intercept effect deps 含 `t`(翻译函数)——语言
    // 切换会先 cleanup(unlisten)再重跑 effect 体重新 install。
    // Pre-fix:`installWindowCloseIntercept` 的单例守卫在 unlisten 后
    // 仍返回旧的(已被反注册的)unlisten → 新 handler 从不注册,拦截器
    // 永久失效(红 X / ⌘W 静默跳过确认 + drainBeforeClose)。修复后
    // unlisten 清空单例,重装必须注册新的 onCloseRequested listener。
    const handler1 = vi.fn(async () => "allow" as const);
    const unlisten1 = await installWindowCloseIntercept(handler1);
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(1);
    const lastHandler1 = lastHandler;

    // 模拟 App effect cleanup(locale 切换)
    unlisten1();
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(1);

    // effect 重跑 → 重新 install → 必须注册新 listener
    const handler2 = vi.fn(async () => "intercept" as const);
    const unlisten2 = await installWindowCloseIntercept(handler2);
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(2);

    // 新注册的 handler 才是生效的(旧 handler 已反注册)
    expect(lastHandler).not.toBe(lastHandler1);
    const ev: FakeCloseEvent = {
      preventDefault: () => {
        ev.prevented = true;
      },
      prevented: false,
    };
    await lastHandler!(ev);
    expect(handler1).not.toHaveBeenCalled();
    expect(handler2).toHaveBeenCalledTimes(1);
    expect(ev.prevented).toBe(true);

    unlisten2();
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(2);
    // 全部 unlisten 后再次 install 仍能注册(单例已彻底清空)
    await installWindowCloseIntercept(vi.fn(async () => "allow" as const));
    expect(onCloseRequestedMock).toHaveBeenCalledTimes(3);
  });

  it("each close-requested invocation calls the user handler exactly once", async () => {
    const handler = vi.fn(async () => "allow" as const);
    await installWindowCloseIntercept(handler);
    const ev1 = makeFakeEvent();
    const ev2 = makeFakeEvent();
    await lastHandler!(ev1);
    await lastHandler!(ev2);
    // The user handler is called once per CloseRequested — Tauri's
    // wrapper runs handler() and decides whether to call preventDefault
    // based on the returned decision.
    expect(handler).toHaveBeenCalledTimes(2);
  });

  it("allows returning different decisions on different close attempts (e.g. 'allow' after all tabs closed)", async () => {
    let decision: WindowCloseDecision = "intercept";
    await installWindowCloseIntercept(async () => decision);

    // 1st close: tabs still exist → intercept
    const ev1: FakeCloseEvent = {
      preventDefault: () => {
        ev1.prevented = true;
      },
      prevented: false,
    };
    await lastHandler!(ev1);
    expect(ev1.prevented).toBe(true);

    // User closes more tabs. 2nd attempt: no tabs left → allow.
    decision = "allow";
    const ev2: FakeCloseEvent = {
      preventDefault: () => {
        ev2.prevented = true;
      },
      prevented: false,
    };
    await lastHandler!(ev2);
    expect(ev2.prevented).toBe(false);
  });
});

// Round-78: keyboard-close flag — see App.tsx and the round-78 docs for
// the design.  `markKeyboardClosePending()` is called from App's ⌘W
// keydown handler BEFORE the closeTab promise resolves; the close-
// requested handler reads `isKeyboardClosePending()` to identify ⌘W as
// the source of a macOS-native close and intercept it (vs. an X click
// or system close, which return "allow").
describe("keyboard-close flag (round-78)", () => {
  beforeEach(() => {
    __resetKeyboardClosePendingForTests();
  });

  afterEach(() => {
    __resetKeyboardClosePendingForTests();
  });

  it("starts in the cleared state", () => {
    expect(isKeyboardClosePending()).toBe(false);
  });

  it("markKeyboardClosePending() flips the flag to true", () => {
    markKeyboardClosePending();
    expect(isKeyboardClosePending()).toBe(true);
  });

  it("auto-resets to false after ~200ms (timer-based)", async () => {
    markKeyboardClosePending();
    expect(isKeyboardClosePending()).toBe(true);
    // 250ms is comfortably past the 200ms reset window.
    await new Promise((r) => setTimeout(r, 250));
    expect(isKeyboardClosePending()).toBe(false);
  });

  it("multiple markKeyboardClosePending() calls in quick succession debounce the reset", async () => {
    markKeyboardClosePending();
    await new Promise((r) => setTimeout(r, 100));
    // 100ms in (still inside the 200ms window) — re-mark to extend.
    markKeyboardClosePending();
    await new Promise((r) => setTimeout(r, 150));
    // 250ms since first mark, but the SECOND mark was 150ms ago — still
    // inside its 200ms window → flag should still be true.
    expect(isKeyboardClosePending()).toBe(true);
  });

  // Round-91 review fix: 修 200ms race。confirmCloseTab 走完
  // 不管 user 选 OK / Cancel,都立即 reset flag(取消 200ms
  // timer)。这个 reset 路径跟 auto-reset 同效但即时,不污染
  // 用户从 ⌘W 切到 X 按钮的窗口。
  it("resetKeyboardClosePending() is exposed for confirmCloseTab to clear the flag immediately", () => {
    markKeyboardClosePending();
    expect(isKeyboardClosePending()).toBe(true);
    __resetKeyboardClosePendingForTests();
    expect(isKeyboardClosePending()).toBe(false);
  });

  it("resetKeyboardClosePending() cancels the deferred 200ms timer (no late false→true flip)", async () => {
    markKeyboardClosePending();
    // 在 200ms 窗口内手动 reset
    __resetKeyboardClosePendingForTests();
    // 等过 250ms,原 timer 已经被 cancel,不会再次"重置"(已经
    // 是 false)
    await new Promise((r) => setTimeout(r, 250));
    expect(isKeyboardClosePending()).toBe(false);
  });

  it("__resetKeyboardClosePendingForTests() clears the flag immediately", () => {
    markKeyboardClosePending();
    expect(isKeyboardClosePending()).toBe(true);
    __resetKeyboardClosePendingForTests();
    expect(isKeyboardClosePending()).toBe(false);
  });

  it("__resetKeyboardClosePendingForTests() cancels the deferred reset timer", async () => {
    markKeyboardClosePending();
    // Reset before the 200ms window elapses — flag should stay false
    // even after the original window has passed.
    __resetKeyboardClosePendingForTests();
    await new Promise((r) => setTimeout(r, 250));
    expect(isKeyboardClosePending()).toBe(false);
  });
});

// ─── Round-91: isAppCloseConfirmed flag + requestAppClose 路径 ───
//
// tauri.ts:432-436 的 isAppCloseConfirmed 提前 return 路径之前
// 没被直接单测,只通过集成测试走 happy path。这里锁住:
//   1. flag 标记 / 查询 / 200ms 自动 reset / __reset helper
//   2. requestAppClose() = mark + getCurrentWindow().close()
//   3. close-requested handler 看到 isAppCloseConfirmed=true →
//      不调内层 handler,直接 allow(不弹第二次 confirm)

describe("isAppCloseConfirmed flag — round-91", () => {
  beforeEach(() => {
    __resetAppCloseConfirmedForTests();
  });

  afterEach(async () => {
    __resetAppCloseConfirmedForTests();
    // 200ms 窗口内可能有 pending timer,排空避免污染下一个 test
    await new Promise((r) => setTimeout(r, 250));
  });

  it("flag is false initially, true after markAppCloseConfirmed", () => {
    expect(isAppCloseConfirmed()).toBe(false);
    markAppCloseConfirmed();
    expect(isAppCloseConfirmed()).toBe(true);
  });

  it("flag auto-resets to false after ~200ms", async () => {
    markAppCloseConfirmed();
    expect(isAppCloseConfirmed()).toBe(true);
    await new Promise((r) => setTimeout(r, 250));
    expect(isAppCloseConfirmed()).toBe(false);
  });

  it("__resetAppCloseConfirmedForTests clears the flag immediately", () => {
    markAppCloseConfirmed();
    expect(isAppCloseConfirmed()).toBe(true);
    __resetAppCloseConfirmedForTests();
    expect(isAppCloseConfirmed()).toBe(false);
  });
});

describe("requestAppClose — round-91", () => {
  // 重用 installWindowCloseIntercept 那块的 lastHandler capture
  // 模式(模拟 Tauri 真的 fire close-requested 时 installWindowCloseIntercept
  // 装的那个 handler 被 invoke)。这样我们可以手动 invoke lastHandler
  // 验证 tauri.ts:432-436 短路逻辑。
  let lastHandler:
    | ((event: FakeCloseEvent) => Promise<WindowCloseDecision>)
    | null = null;
  let onCloseRequestedMock: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    __resetAppCloseConfirmedForTests();
    __resetWindowCloseInterceptForTests();
    lastHandler = null;
    onCloseRequestedMock = vi.fn(async (_h: unknown) => () => {});
    getCurrentWindowMock.mockReset();
    getCurrentWindowMock.mockImplementation(() => ({
      onCloseRequested: onCloseRequestedMock,
      close: vi.fn(async () => {}),
      destroy: vi.fn(async () => {}),
    }));
    onCloseRequestedMock.mockImplementation((h: unknown) => {
      lastHandler = h as typeof lastHandler & {};
      return Promise.resolve(() => {});
    });
  });

  afterEach(() => {
    __resetAppCloseConfirmedForTests();
    __resetWindowCloseInterceptForTests();
  });

  it("requestAppClose() marks flag + calls getCurrentWindow().destroy()", async () => {
    await requestAppClose();
    expect(isAppCloseConfirmed()).toBe(true);
    expect(getCurrentWindowMock).toHaveBeenCalled();
    // destroy() (not close()) — destroy 不重新 fire close-requested,
    // 无递归; close() 会重走 handler 二次弹窗。destroy 需要
    // core:window:allow-destroy (round-129 恢复, round-122 曾误删
    // 导致此路径静默失效)。
    const win = getCurrentWindowMock.mock.results[0]?.value as {
      destroy: ReturnType<typeof vi.fn>;
      close: ReturnType<typeof vi.fn>;
    };
    expect(win.destroy).toHaveBeenCalledTimes(1);
    expect(win.close).not.toHaveBeenCalled();
  });

  it("installWindowCloseIntercept: isAppCloseConfirmed=true 时不调内层 handler,也不 preventDefault", async () => {
    // 真触发 lastHandler(模拟 Tauri fire close-requested),验证
    // 短路逻辑正确:handler 不会被调到,event.preventDefault 也不会被调
    // (Tauri 默认走 "allow" 路径 → 真关掉 WebView)
    let handlerCalls = 0;
    const handler = vi.fn(async () => {
      handlerCalls++;
      return "intercept" as const;
    });
    await installWindowCloseIntercept(handler);
    expect(lastHandler).not.toBeNull();
    // 在 close-requested 触发前 mark → flag 在
    markAppCloseConfirmed();
    const ev: FakeCloseEvent = {
      preventDefault: () => {
        ev.prevented = true;
      },
      prevented: false,
    };
    await lastHandler!(ev);
    // 内层 handler 没被调
    expect(handlerCalls).toBe(0);
    // 没调 preventDefault → Tauri 走 "allow" 默认 → 关 window
    expect(ev.prevented).toBe(false);
    // 触发后 flag 已经被 __resetAppCloseConfirmedForTests 清掉
    // (避免 "已确认" 状态粘太久污染下一次 close-requested)
    expect(isAppCloseConfirmed()).toBe(false);
  });
});
