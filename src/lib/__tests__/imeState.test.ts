// src/lib/imeState.ts — IME composition 状态机(纯函数,无 timer)
//
// 三态状态机驱动所有键盘 / beforeinput / composition 事件:
//   idle ─────────► composing ────────► justCommitted ───► idle
//     ▲                  │                     │              │
//     │                  └─────────────────────┘              │
//     │                       compositionend                 │
//     └──────────── blur / 非 Enter keydown ─────────────────┘
//
// 转换严格只由事件触发,无 setTimeout/clearTimeout。
//
// "justCommitted" 是 compositionend 之后的 post-commit guard 状态:
//   - compositionstart 在 justCommitted 状态被吞掉(macOS WKWebView IME
//     commit 候选词后会立即自动 fire 一次无 user input 的 compositionstart)
//   - Enter 在 justCommitted 状态写 \r 后**保持**该状态(让 post-commit
//     IME auto-fire 之后的连续 Enter 继续走 \r)
//   - 非 Enter 键 / beforeinput / blur 把 justCommitted 转回 idle
//
// 设计动机(2026-07-01 调研):Alacritty / WezTerm / VSCode terminal /
// 主流 emulator 全部走 OS native IME 事件,纯事件驱动,无 timer。

import { describe, it, expect, beforeEach, afterEach } from "vitest";
import {
  initialState,
  decide,
  type ImState,
  type ImEvent,
  type ImDecision,
} from "../imeState";

// 平台形态 stub(idiom 同 platform.test.ts):本文件的既有用例断言的是
// macOS WKWebView 行为(尤其 justCommitted 的 1st Enter swallow,Windows
// 移植 Phase 3b 起按 isMacPlatform() 门控),文件级钉死 darwin 让用例
// 与跑测试的宿主平台无关;Windows 形态用例见文件末尾的 describe。
const origPlatform = Object.getOwnPropertyDescriptor(process, "platform")!;
function stubPlatform(value: string) {
  Object.defineProperty(process, "platform", { value, configurable: true });
}
beforeEach(() => stubPlatform("darwin"));
afterEach(() => Object.defineProperty(process, "platform", origPlatform));

// ─── compositionstart ─────────────────────────────────────────────────────

describe("imeState — compositionstart", () => {
  it("idle + hasUserActivity=true → composing(用户主动开 IME session)", () => {
    // 用户 keydown 之后 hasUserActivity=true,下一个 compositionstart
    // 是用户主动开 IME → 转 composing
    const idle: ImState = {
      kind: "idle",
      lastData: "",
      hasUserActivity: true,
    };
    const r = decide(idle, { type: "compositionstart" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("composing");
    if (r.nextState.kind === "composing") {
      expect(r.nextState.lastData).toBe("");
      expect(r.nextState.beforeinputWrote).toBe(false);
    }
  });

  it("idle + hasUserActivity=false → noop(IME 自动 fire,不让 state 拉回 composing)", () => {
    // 用户 2026-07-01 真机回归:IME commit 后 fire 多次 compositionstart
    // (无 user input)→ 不该让 state 从 idle 变 composing,否则 Delete / Backspace
    // 等键会被守卫吞。
    const r = decide(initialState(), { type: "compositionstart" });
    expect(r.action).toBe("noop");
    expect(r.nextState.kind).toBe("idle");
  });

  it("composing → composing (重置 lastData + beforeinputWrote)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "old",
      beforeinputWrote: true,
    };
    const r = decide(state, { type: "compositionstart" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("composing");
    if (r.nextState.kind === "composing") {
      expect(r.nextState.lastData).toBe("");
      expect(r.nextState.beforeinputWrote).toBe(false);
    }
  });

  it("justCommitted + compositionstart(IME 自动 fire)→ 吞掉,状态不变", () => {
    // macOS 简拼 IME commit 候选词后会立即 fire 一次 compositionstart
    // 但无 user input → 我们吞掉,保持 justCommitted 让 2nd Enter 走 \r。
    const r = decide(
      { kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true },
      { type: "compositionstart" },
    );
    expect(r.action).toBe("noop");
    expect(r.nextState.kind).toBe("justCommitted");
  });
});

// ─── compositionupdate ───────────────────────────────────────────────────

describe("imeState — compositionupdate", () => {
  it("composing + update('ni') → 缓存 lastData", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "n",
      beforeinputWrote: false,
    };
    const r = decide(state, { type: "compositionupdate", data: "ni" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("composing");
    if (r.nextState.kind === "composing") {
      expect(r.nextState.lastData).toBe("ni");
    }
  });

  it("justCommitted + update → 缓存 lastData(rapid repeat 用)", () => {
    const r = decide(
      { kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true },
      { type: "compositionupdate", data: "ni" },
    );
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("justCommitted");
    if (r.nextState.kind === "justCommitted") {
      expect(r.nextState.lastData).toBe("ni");
    }
  });

  it("idle + update → 缓存 lastData(blur 中断 lifecycle 后 compositionupdate 还能写)", () => {
    const r = decide(initialState(), {
      type: "compositionupdate",
      data: "h",
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
    if (r.nextState.kind === "idle") {
      expect(r.nextState.lastData).toBe("h");
    }
  });

  it("composing + update(undefined) → noop (no string data → skip)", () => {
    // W3C CompositionEvent.data 是 string,但 TS 类型放宽了 string | undefined
    // (实际 WKWebView 在 IME 重置瞬间偶尔 fire undefined)。onCompositionUpdate
    // 必须守 typeof data !== "string" → noop,避免错误把 undefined 写进 lastData。
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const r = decide(state, { type: "compositionupdate", data: undefined });
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual(state);
  });

  it("justCommitted + update(undefined) → noop (不变更 lastData)", () => {
    const state: ImState = {
      kind: "justCommitted",
      lastData: "",
      lastWrite: "你",
      isFirstEnter: true,
    };
    const r = decide(state, { type: "compositionupdate", data: undefined });
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual(state);
  });

  it("idle + update(undefined) → noop", () => {
    const r = decide(initialState(), {
      type: "compositionupdate",
      data: undefined,
    });
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual(initialState());
  });
});

// ─── compositionend ──────────────────────────────────────────────────────

describe("imeState — compositionend", () => {
  it("composing + end('你') + beforeinputWrote=false → write '你', nextState=justCommitted", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const r = decide(state, { type: "compositionend", data: "你" });
    expect(r.action).toBe("write");
    expect(r.data).toBe("你");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("composing + end('') → fallback 到 lastData", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "你",
      beforeinputWrote: false,
    };
    const r = decide(state, { type: "compositionend", data: "" });
    expect(r.action).toBe("write");
    expect(r.data).toBe("你");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("composing + end + beforeinputWrote=true → 不写(double-fire 防御),nextState=justCommitted", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "h",
      beforeinputWrote: true,
    };
    const r = decide(state, { type: "compositionend", data: "h" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("composing + end + 空 data + 空 lastData → 不写,nextState=justCommitted", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "",
      beforeinputWrote: false,
    };
    const r = decide(state, { type: "compositionend", data: "" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("justCommitted + end('你') → write '你',保持 justCommitted(rapid repeat)", () => {
    // 10 个连续 composition 周期,每个周期都写最终字符
    const state: ImState = { kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true };
    const r = decide(state, { type: "compositionend", data: "你" });
    expect(r.action).toBe("write");
    expect(r.data).toBe("你");
    expect(r.nextState.kind).toBe("justCommitted"); // stay
  });

  it("justCommitted + end + 空 data + 空 lastData → noop,保持 justCommitted", () => {
    const r = decide(
      { kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true },
      { type: "compositionend", data: "" },
    );
    expect(r.action).toBe("noop");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("idle + end('未提交') → write '未提交',nextState=justCommitted(blur 中断 lifecycle 后 compositionend 仍写)", () => {
    const state: ImState = { kind: "idle", lastData: "", hasUserActivity: false };
    const r = decide(state, { type: "compositionend", data: "未提交" });
    expect(r.action).toBe("write");
    expect(r.data).toBe("未提交");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("idle + end('') + lastData='h' → write 'h'(blur 中断 lifecycle,lastData fallback)", () => {
    const state: ImState = { kind: "idle", lastData: "h", hasUserActivity: false };
    const r = decide(state, { type: "compositionend", data: "" });
    expect(r.action).toBe("write");
    expect(r.data).toBe("h");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("idle + end('') + lastData='' + no composed → noop (什么都没可写)", () => {
    // 边界:compositionend 来到 idle 状态(blur 中断了 lifecycle)但既无 data 也无
    // lastData 可写 → 必须 noop,不能错误地把 state 推进到 justCommitted
    // (否则后续 Enter 会走 swallow 路径,意外拦截用户操作)。
    const state: ImState = { kind: "idle", lastData: "", hasUserActivity: false };
    const r = decide(state, { type: "compositionend", data: "" });
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual(state);
  });

  it("idle + end(undefined) + lastData='' → noop", () => {
    const state: ImState = { kind: "idle", lastData: "", hasUserActivity: false };
    const r = decide(state, { type: "compositionend", data: undefined });
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual(state);
  });
});

// ─── decide() exhaustiveness ──────────────────────────────────────────────

describe("imeState — decide() exhaustiveness", () => {
  it("unknown event type → noop + state unchanged (defensive fallback)", () => {
    // decide() 的 default 分支 (`const _exhaustive: never = event`) 是 TS
    // exhaustiveness 检查,但 v8 coverage 把它算成未覆盖代码。我们用类型断言
    // 注入一个非 ImEvent 类型的对象,模拟 future 有人加新 ImEvent 变体但
    // 没更新 decide() 的情况 —— fallback 应该是 noop,不写 PTY。
    const state: ImState = { kind: "idle", lastData: "", hasUserActivity: true };
    const fakeEvent = { type: "future-event" } as unknown as ImEvent;
    const r = decide(state, fakeEvent);
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual(state);
  });

  it("unknown state kind for keydown → passthrough + state unchanged (defensive fallback)", () => {
    // onKeyDown 末尾的 `return { action: "passthrough", nextState: state }` 是
    // TS exhaustiveness 兜底,所有 3 个 state kind 都在前面处理过,但 v8
    // coverage 算未覆盖。我们用类型断言注入一个未来状态变体。
    const fakeState = {
      kind: "future-state",
      lastData: "",
      extra: "x",
    } as unknown as ImState;
    const r = decide(fakeState, {
      type: "keydown",
      key: "a",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState).toBe(fakeState);
  });

  it("unknown state kind for beforeinput → noop + state unchanged (defensive fallback)", () => {
    // onBeforeInput 末尾的 fallback 也是 TS exhaustiveness,类似思路覆盖。
    // 注意:必须用非 insertText 的 inputType 才能到达末尾 fallback,
    // 否则会命中 idle + insertText → write 路径(因为 fake state.kind 不匹配任何 guard)。
    const fakeState = {
      kind: "future-state",
      lastData: "",
      extra: "x",
    } as unknown as ImState;
    const r = decide(fakeState, {
      type: "beforeinput",
      inputType: "deleteContentBackward",
      data: "",
      isComposing: false,
    });
    expect(r.action).toBe("noop");
    expect(r.nextState).toBe(fakeState);
  });
});

// ─── keydown ─────────────────────────────────────────────────────────────

describe("imeState — keydown", () => {
  const enterEvt: ImEvent = {
    type: "keydown",
    key: "Enter",
    isComposing: false,
    modifiers: { ctrl: false, meta: false, alt: false },
  };

  it("composing + Enter(无 modifier) → swallow(让 IME commit)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const r = decide(state, enterEvt);
    expect(r.action).toBe("swallow");
    expect(r.nextState.kind).toBe("composing");
  });

  it("idle + isComposing=true 的 keydown → passthrough(不 swallow — 防 WKWebView isComposing 卡 true bug)", () => {
    // WKWebView + macOS 在中文 IME 输入后 isComposing 偶尔会卡在
    // true 不清零(ca04c67)。如果 swallow,Enter / Delete / Backspace
    // 会"假死"。新架构只信 state.kind === "composing",不信 isComposing。
    const r = decide(initialState(), {
      type: "keydown",
      key: "Backspace",
      isComposing: true,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  it("composing + isComposing=true 的 keydown → swallow(IME 实际在 processing)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "n",
      beforeinputWrote: false,
    };
    const r = decide(state, {
      type: "keydown",
      key: "Backspace",
      isComposing: true,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("swallow");
  });

  it("justCommitted + Enter(无 modifier,isFirstEnter=true) → swallow + isFirstEnter=false,保持 justCommitted", () => {
    // 2026-07-02 跟 iTerm2 / WezTerm 行为对齐:1st Enter in justCommitted
    // 是 IME 同步 fire 的 keydown(IME 消费 Enter 触发 commit),swallow +
    // isFirstEnter=false + 保持 justCommitted(让 compositionend 还能 dedupe
    // 避免 double-write)。2nd Enter(isFirstEnter=false)写 \r + 保持
    // justCommitted(rapid Enter 支持)。
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, enterEvt);
    expect(r.action).toBe("swallow");
    expect(r.nextState.kind).toBe("justCommitted");
    if (r.nextState.kind === "justCommitted") {
      expect(r.nextState.isFirstEnter).toBe(false);
    }
  });

  it("justCommitted + Enter(无 modifier,isFirstEnter=false) → write \\r + 保持 justCommitted(用户主动 execute)", () => {
    // 2nd Enter(用户主动按)→ 写 \r + 保持 justCommitted,支持 rapid Enter
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "你", isFirstEnter: false }, enterEvt);
    expect(r.action).toBe("write");
    expect(r.data).toBe("\r");
    expect(r.nextState.kind).toBe("justCommitted"); // stay
  });

  it("justCommitted + Enter + Ctrl → passthrough + idle(浏览器/OS 快捷键)", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: true, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  it("justCommitted + non-Enter keydown → passthrough + idle(post-commit guard 结束)", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "h",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  // ─── Delete/Backspace fast path (2026-07-02 真机回归) ───
  // 根因:macOS WKWebView Chinese IME 在 post-commit selection mode 会吞
  // 掉用户后续的 Backspace/Delete keydown(用来做"清候选"等内部操作)。
  // 走 passthrough → encodeKey() 这条路在 IME active 时 keydown 可能根本
  // 不到达 textarea,导致 1 次按键不生效。
  // 解决:跟 Enter 一样在 state machine 内部直接 write 字节,不依赖
  // encodeKey() 二次进入。Enter 用 nextState: state 保持 justCommitted
  // (post-commit guard 维持),Delete/Backspace 用 nextState: idle + 清除
  // post-commit guard(操作 commit 后的字符,后续 IME 行为独立判断)。

  it("justCommitted + Backspace(无 modifier) → write \\x7f,转 idle(hasUserActivity=false)", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Backspace",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("\x7f");
    expect(r.nextState.kind).toBe("idle");
    if (r.nextState.kind === "idle") {
      expect(r.nextState.hasUserActivity).toBe(false);
      expect(r.nextState.lastData).toBe("");
    }
  });

  it("justCommitted + Delete(无 modifier) → write \\x1b[3~,转 idle(hasUserActivity=false)", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Delete",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("\x1b[3~");
    expect(r.nextState.kind).toBe("idle");
    if (r.nextState.kind === "idle") {
      expect(r.nextState.hasUserActivity).toBe(false);
    }
  });

  it("justCommitted + Backspace + Ctrl → passthrough + idle(浏览器/OS 快捷键不抢)", () => {
    // Ctrl+Backspace 是 deleteWordBackward,可能由 beforeinput / encodeKey
    // 翻译成更复杂的字节序列,不在 fast path 范围。
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Backspace",
      isComposing: false,
      modifiers: { ctrl: true, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  it("justCommitted + Delete + Meta → passthrough + idle", () => {
    // Cmd+Delete = deleteHardLineForward,不属于简单 structural key
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Delete",
      isComposing: false,
      modifiers: { ctrl: false, meta: true, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  it("justCommitted + Delete + Alt → passthrough + idle", () => {
    // Alt+Delete = "backward-kill-word" 等 emacs 风格,不属于简单 structural
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Delete",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: true },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  it("justCommitted + Backspace + isComposing=true → 仍走 fast path(WKWebView isComposing 卡 true 兜底)", () => {
    // WKWebView 在 IME commit 后 isComposing 偶尔短暂为 true。如果
    // 用 isComposing 守卫,1 次按键会假死。Fast path 只看 state,不信
    // isComposing,跟 Enter fast path 一致。
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "keydown",
      key: "Backspace",
      isComposing: true,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("\x7f");
  });

  it("idle + keydown(任意)→ passthrough,nextState=idle(状态不变)", () => {
    const r = decide(initialState(), enterEvt);
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });

  it("composing + Backspace → swallow(让 IME 编辑拼音)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const r = decide(state, {
      type: "keydown",
      key: "Backspace",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("swallow");
  });
});

// ─── beforeinput ─────────────────────────────────────────────────────────

describe("imeState — beforeinput", () => {
  it("composing + insertText('h', isComposing=false) → write 'h',转 justCommitted(WKWebView commit 路径)", () => {
    // 2026-07-02 修复:WKWebView Chinese IME commit 走
    // beforeinput(insertText, isComposing=false) **不 fire compositionend**。
    // 必须在这里转 justCommitted,否则 state 永远卡 composing,后续 Delete
    // fast path 不生效(用户报告"中文 delete 需要按 3 次")。lastWrite 记
    // 录刚写的数据,Chrome 等会 fire compositionend 的浏览器用 lastWrite
    // dedupe(见 onCompositionEnd)。
    //
    // 行为跟其他 terminal(iTerm2 / WezTerm / VSCode terminal)一致:
    //   - IME 转换模式:fire insertText with Chinese → 写 Chinese
    //   - IME pass-through 模式(用户偏好):fire insertText with pinyin → 写 pinyin
    // 不区分两种模式,IME 给什么写什么,跟其他 terminal 行为对齐。
    const state: ImState = {
      kind: "composing",
      lastData: "n",
      beforeinputWrote: false,
    };
    const r = decide(state, {
      type: "beforeinput",
      inputType: "insertText",
      data: "h",
      isComposing: false,
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("h");
    expect(r.nextState.kind).toBe("justCommitted");
    if (r.nextState.kind === "justCommitted") {
      expect(r.nextState.lastWrite).toBe("h");
      expect(r.nextState.lastData).toBe("");
    }
  });

  it("composing + insertText('nihao', isComposing=false) → write 'nihao' + justCommitted(IME pass-through 模式,pinyin 写 PTY 跟其他 terminal 一致)", () => {
    // 2026-07-02 真实机回归:某些 Chinese IME 在 "submit pinyin" 模式下,
    // Enter 触发 insertText(isComposing=false) with pinyin(如 "nihao")。
    // 之前加 ASCII 守卫把 pinyin noop 掉(用户偏好:不让 pinyin 漏到 PTY),
    // 但用户反馈这跟其他 terminal(iTerm2 / WezTerm)行为不一致,要求
    // 恢复标准行为:IME 给什么写什么。其他 terminal 都会把 pinyin 写到
    // PTY,我们的 app 也要一致。
    const state: ImState = {
      kind: "composing",
      lastData: "nihao",
      beforeinputWrote: false,
    };
    const r = decide(state, {
      type: "beforeinput",
      inputType: "insertText",
      data: "nihao",
      isComposing: false,
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("nihao");
    expect(r.nextState.kind).toBe("justCommitted");
    if (r.nextState.kind === "justCommitted") {
      expect(r.nextState.lastWrite).toBe("nihao");
    }
  });

  it("composing + insertText('n', isComposing=true) → noop(IME 预编辑片段,不写 PTY)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "n",
      beforeinputWrote: false,
    };
    const r = decide(state, {
      type: "beforeinput",
      inputType: "insertText",
      data: "n",
      isComposing: true,
    });
    expect(r.action).toBe("noop");
  });

  it("justCommitted + insertText('你', isComposing=false) → write '你', nextState=idle", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "beforeinput",
      inputType: "insertText",
      data: "你",
      isComposing: false,
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("你");
    expect(r.nextState.kind).toBe("idle");
  });

  it("justCommitted + insertText(isComposing=true) → noop(IME 预编辑片段)", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "beforeinput",
      inputType: "insertText",
      data: "n",
      isComposing: true,
    });
    expect(r.action).toBe("noop");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("justCommitted + insertText + isComposing=true → 保持 justCommitted(post-commit guard 不被打断)", () => {
    // 用户在中文 IME commit 后,某些 IME 会再 fire 一个 isComposing=true 的
    // beforeinput(预编辑片段),应当被吞掉不破坏 post-commit guard。
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "beforeinput",
      inputType: "insertText",
      data: "x",
      isComposing: true,
    });
    expect(r.action).toBe("noop");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("idle + insertText('a') → write 'a'(普通英文输入)", () => {
    const r = decide(initialState(), {
      type: "beforeinput",
      inputType: "insertText",
      data: "a",
      isComposing: false,
    });
    expect(r.action).toBe("write");
    expect(r.data).toBe("a");
  });

  it("composing + deleteContentBackward → noop(让 IME 处理 Backspace)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const r = decide(state, {
      type: "beforeinput",
      inputType: "deleteContentBackward",
      data: "",
      isComposing: false,
    });
    expect(r.action).toBe("noop");
  });

  it("justCommitted + deleteContentBackward → noop(保持 post-commit guard)", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, {
      type: "beforeinput",
      inputType: "deleteContentBackward",
      data: "",
      isComposing: false,
    });
    expect(r.action).toBe("noop");
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("idle + deleteContentBackward → passthrough", () => {
    const r = decide(initialState(), {
      type: "beforeinput",
      inputType: "deleteContentBackward",
      data: "",
      isComposing: false,
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });
});

// ─── blur ────────────────────────────────────────────────────────────────

describe("imeState — blur", () => {
  it("任何 state + blur → idle(强制 reset,清 lastData)", () => {
    const composingState: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    expect(decide(composingState, { type: "blur" }).nextState).toEqual({
      kind: "idle",
      lastData: "",
      hasUserActivity: false,
    });
    expect(
      decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, { type: "blur" })
        .nextState,
    ).toEqual({ kind: "idle", lastData: "", hasUserActivity: false });
    expect(decide(initialState(), { type: "blur" }).nextState).toEqual({
      kind: "idle",
      lastData: "",
      hasUserActivity: false,
    });
  });
});

// ─── full lifecycle scenarios(锁定 Terminal.test.tsx 行为)─────────────────

describe("imeState — 中文拼音 2 次 Enter 流程(跟其他 terminal 对齐)", () => {
  it("1st Enter in composing → swallow(IME 消费来 commit)+ 1st Enter in justCommitted → swallow(IME 同步 keydown)+ 保持 justCommitted", () => {
    // 2026-07-02 跟 iTerm2 / WezTerm / VSCode terminal 行为对齐:
    //   - 1st Enter(IME 消费来 commit,在 composing)→ 守卫吞
    //   - compositionend → justCommitted
    //   - 1st Enter in justCommitted(IME 同步 fire 的 keydown,isFirstEnter=true)
    //     → swallow + isFirstEnter=false,保持 justCommitted(让 compositionend
    //     还能 dedupe lastWrite,避免"clear"双写)
    //   - 2nd Enter(用户主动按,isFirstEnter=false)→ 写 \r,保持 justCommitted
    // 不依赖 timestamp:用 isFirstEnter flag 二段式(1st swallow,2nd+ write)
    // 区分 IME 同步 keydown vs 用户主动 Enter。最简方案,测试无需模拟时间推进。
    let state = initialState();

    state = decide(state, {
      type: "keydown",
      key: "n",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    }).nextState;
    expect(state.kind).toBe("idle");

    // 1. compositionstart → composing
    state = decide(state, { type: "compositionstart" }).nextState;
    expect(state.kind).toBe("composing");

    // 2. compositionupdate("ni") → 缓存
    state = decide(state, { type: "compositionupdate", data: "ni" }).nextState;
    if (state.kind !== "composing") throw new Error("expected composing");
    expect(state.lastData).toBe("ni");

    // 3. 1st Enter(IME 消费来 commit)→ composing 守卫吞
    const r1 = decide(state, {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r1.action).toBe("swallow");
    expect(r1.nextState.kind).toBe("composing");
    state = r1.nextState;

    // 4. compositionend("你") → 写 "你" + justCommitted(isFirstEnter=true)
    const r2 = decide(state, { type: "compositionend", data: "你" });
    expect(r2.action).toBe("write");
    expect(r2.data).toBe("你");
    expect(r2.nextState.kind).toBe("justCommitted");
    if (r2.nextState.kind === "justCommitted") {
      expect(r2.nextState.isFirstEnter).toBe(true);
    }
    state = r2.nextState;

    // 5. 1st Enter in justCommitted(IME 同步 fire)→ swallow + isFirstEnter=false
    //    + 保持 justCommitted(让 compositionend 还能 dedupe)。2nd Enter 由
    //    用户主动按下,写 \r。
    const r3 = decide(state, {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r3.action).toBe("swallow");
    expect(r3.nextState.kind).toBe("justCommitted");
    if (r3.nextState.kind === "justCommitted") {
      expect(r3.nextState.isFirstEnter).toBe(false);
    }
  });

  it("justCommitted + Enter 完整流程:1st swallow,2nd 写 \\r(都保持 justCommitted)", () => {
    // 完整场景模拟:
    //   - IME commit → justCommitted(isFirstEnter=true)
    //   - 1st Enter in justCommitted → swallow,isFirstEnter=false,保持 justCommitted
    //   - 2nd Enter(用户主动按)→ 写 \r,保持 justCommitted(rapid Enter 支持)
    let state: ImState = {
      kind: "justCommitted",
      lastData: "",
      lastWrite: "你",
      isFirstEnter: true,
    };
    // 1st Enter in justCommitted → swallow,isFirstEnter=false,保持 justCommitted
    const r1 = decide(state, {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r1.action).toBe("swallow");
    expect(r1.nextState.kind).toBe("justCommitted");
    if (r1.nextState.kind === "justCommitted") {
      expect(r1.nextState.isFirstEnter).toBe(false);
    }
    state = r1.nextState;

    // 2nd Enter(用户主动)→ 写 \r,保持 justCommitted
    const r2 = decide(state, {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r2.action).toBe("write");
    expect(r2.data).toBe("\r");
    expect(r2.nextState.kind).toBe("justCommitted"); // stay

    // 3rd Enter(用户继续按)→ 还是写 \r(rapid Enter 持续,isFirstEnter 不重置)
    const r3 = decide(state, {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r3.action).toBe("write");
    expect(r3.data).toBe("\r");
    expect(r3.nextState.kind).toBe("justCommitted"); // stay
  });
});

describe("imeState — 英文输入流程(不进 composing)", () => {
  it("keydown('a') → beforeinput('a') → idle", () => {
    let state = initialState();

    const r1 = decide(state, {
      type: "keydown",
      key: "a",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r1.action).toBe("passthrough");
    state = r1.nextState;

    const r2 = decide(state, {
      type: "beforeinput",
      inputType: "insertText",
      data: "a",
      isComposing: false,
    });
    expect(r2.action).toBe("write");
    expect(r2.data).toBe("a");
    expect(r2.nextState.kind).toBe("idle");
  });

  it("idle + Enter → passthrough(caller encodeKey 写 \\r)", () => {
    const r = decide(initialState(), {
      type: "keydown",
      key: "Enter",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState.kind).toBe("idle");
  });
});

describe("imeState — IME pass-through 防 double-fire", () => {
  it("compositionstart → beforeinput('h') → compositionend('h') → 只 1 次 write", () => {
    let state = initialState();
    const writes: string[] = [];

    // 用户先 keydown 设 hasUserActivity=true,这样 compositionstart
    // 不会被当成 IME auto-fire 吞掉
    state = decide(state, {
      type: "keydown",
      key: "n",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    }).nextState;

    state = decide(state, { type: "compositionstart" }).nextState;

    const r1 = decide(state, {
      type: "beforeinput",
      inputType: "insertText",
      data: "h",
      isComposing: false,
    });
    if (r1.action === "write" && r1.data) writes.push(r1.data);
    state = r1.nextState;
    expect(writes).toEqual(["h"]);

    const r2 = decide(state, { type: "compositionend", data: "h" });
    expect(r2.action).toBe("passthrough");
    state = r2.nextState;
    expect(writes).toEqual(["h"]);
  });
});

describe("imeState — post-commit IME auto-fire compositionstart 防御", () => {
  it("justCommitted + compositionstart(IME 自动)→ noop,保持 justCommitted", () => {
    const state: ImState = { kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true };
    const r = decide(state, { type: "compositionstart" });
    expect(r.action).toBe("noop");
    expect(r.nextState).toEqual({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true });
  });
});

describe("imeState — rapid 10 cycles(连续 composition 周期,每个都写)", () => {
  it("10 × (start → update → end) with different data → 10 次 write(不同 char 走完整写路径)", () => {
    // 2026-07-02 修复:同 data 走 lastWrite dedupe 不再重复写(防止
    // beforeinput 路径 + compositionend 双写)。不同 data 走 write 路径。
    // 真实使用中用户连打不同字,这个测试模拟这种场景。
    let state = initialState();
    const writes: string[] = [];

    for (let i = 0; i < 10; i++) {
      state = decide(state, { type: "compositionstart" }).nextState;
      state = decide(state, {
        type: "compositionupdate",
        data: "ni",
      }).nextState;
      const r = decide(state, { type: "compositionend", data: `${i}` });
      if (r.action === "write" && r.data) writes.push(r.data);
      state = r.nextState;
    }

    expect(writes).toEqual(["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"]);
  });

  it("10 × (start → update → end) with same data → 1 次 write(同 data 被 lastWrite dedupe)", () => {
    // 验证 lastWrite dedupe:同 data 的 rapid repeat 只写 1 次,符合
    // WKWebView IME commit 不双写的预期。
    let state = initialState();
    const writes: string[] = [];

    for (let i = 0; i < 10; i++) {
      state = decide(state, { type: "compositionstart" }).nextState;
      state = decide(state, {
        type: "compositionupdate",
        data: "ni",
      }).nextState;
      const r = decide(state, { type: "compositionend", data: "你" });
      if (r.action === "write" && r.data) writes.push(r.data);
      state = r.nextState;
    }

    expect(writes).toEqual(["你"]);
  });
});

describe("imeState — blur 强制 reset(防 stuck-true)", () => {
  it("composing + blur → idle (让后续 Enter 走正常路径写 \\r)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const r = decide(state, { type: "blur" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState).toEqual({ kind: "idle", lastData: "", hasUserActivity: false });
  });

  it("justCommitted + blur → idle", () => {
    const r = decide({ kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true }, { type: "blur" });
    expect(r.action).toBe("passthrough");
    expect(r.nextState).toEqual({ kind: "idle", lastData: "", hasUserActivity: false });
  });

  it("blur 后 compositionupdate → 缓存 lastData(为 compositionend 服务)", () => {
    let state = initialState();
    state = decide(state, { type: "compositionstart" }).nextState;
    state = decide(state, { type: "blur" }).nextState;
    expect(state.kind).toBe("idle");

    state = decide(state, { type: "compositionupdate", data: "h" }).nextState;
    if (state.kind !== "idle") throw new Error("expected idle");
    expect(state.lastData).toBe("h");
  });

  it("blur 后 compositionend 仍写 commit 文本(blur 不取消 IME lifecycle)", () => {
    let state = initialState();
    state = decide(state, { type: "compositionstart" }).nextState;
    state = decide(state, { type: "blur" }).nextState;
    state = decide(state, { type: "compositionupdate", data: "h" }).nextState;

    const r = decide(state, { type: "compositionend", data: "未提交" });
    expect(r.action).toBe("write");
    expect(r.data).toBe("未提交");
    expect(r.nextState.kind).toBe("justCommitted");
  });
});

// ─── invariant: 没有 timer / 没有 setTimeout 依赖 ─────────────────────────

describe("imeState — pure, no side effects", () => {
  it("decide() 不修改入参 state(nextState 是新对象)", () => {
    const state: ImState = {
      kind: "composing",
      lastData: "ni",
      beforeinputWrote: false,
    };
    const originalStateRef = state;
    const r = decide(state, { type: "compositionend", data: "你" });
    expect(state).toBe(originalStateRef);
    expect(state.kind).toBe("composing");
    expect(r.nextState).not.toBe(state);
  });

  it("decide() 总是返回 ImDecision(action + nextState)", () => {
    const r: ImDecision = decide(initialState(), { type: "blur" });
    expect(["swallow", "write", "passthrough", "noop"]).toContain(r.action);
    expect(r.nextState).toBeDefined();
  });
});

// ─── Windows(WebView2 / Chromium)形态(Windows 移植 Phase 3b)──────────
// 与 macOS 的唯一行为差异:justCommitted 的 1st Enter 不 swallow。
// Chromium 的 commit Enter keydown 在 composing 阶段已被吞,commit 后
// 没有 IME 同步 fire 的 keydown,swallow 会误吃用户第一次主动 Enter。

describe("imeState — Windows 形态(Phase 3b 平台门控)", () => {
  beforeEach(() => stubPlatform("win32"));

  const enterEvt: ImEvent = {
    type: "keydown",
    key: "Enter",
    isComposing: false,
    modifiers: { ctrl: false, meta: false, alt: false },
  };

  it("justCommitted + Enter(isFirstEnter=true)→ 直接 write \\r,不 swallow", () => {
    const r = decide(
      { kind: "justCommitted", lastData: "", lastWrite: "你好", isFirstEnter: true },
      enterEvt,
    );
    expect(r.action).toBe("write");
    expect(r.data).toBe("\r");
    // state 保持 justCommitted(同 macOS 的 2nd Enter:post-commit guard
    // + compositionend lastWrite dedupe 继续可用)
    expect(r.nextState.kind).toBe("justCommitted");
  });

  it("完整 commit 流:compositionend 提交后首个 Enter 立即执行", () => {
    // Chromium 事件序:keydown(字母)→ compositionstart → compositionupdate
    // → (commit Enter 的 keydown 在 composing 中被吞)→ compositionend
    // → 用户主动 Enter 应立即写 \r(macOS 上会先吞一次 IME 同步 keydown)。
    let state = initialState();
    state = decide(state, {
      type: "keydown",
      key: "n",
      isComposing: false,
      modifiers: { ctrl: false, meta: false, alt: false },
    }).nextState;
    state = decide(state, { type: "compositionstart" }).nextState;
    expect(state.kind).toBe("composing");
    state = decide(state, { type: "compositionupdate", data: "nihao" }).nextState;
    // commit Enter 的 keydown:composing 中吞掉(两平台一致)
    const commitEnter = decide(state, {
      type: "keydown",
      key: "Enter",
      isComposing: true,
      modifiers: { ctrl: false, meta: false, alt: false },
    });
    expect(commitEnter.action).toBe("swallow");
    state = commitEnter.nextState;
    // compositionend 提交文本
    const end = decide(state, { type: "compositionend", data: "你好" });
    expect(end.action).toBe("write");
    expect(end.data).toBe("你好");
    state = end.nextState;
    // 用户主动 Enter:Windows 上第一次就写 \r
    const r = decide(state, enterEvt);
    expect(r.action).toBe("write");
    expect(r.data).toBe("\r");
  });

  it("其余分支与 macOS 一致:compositionstart auto-fire 吞掉 / commit dedupe", () => {
    // idle + 无用户活动的 compositionstart 仍吞(保守保留分支)
    const r = decide(initialState(), { type: "compositionstart" });
    expect(r.action).toBe("noop");
    // justCommitted + compositionend 数据与 lastWrite 相同 → dedupe
    const dup = decide(
      { kind: "justCommitted", lastData: "", lastWrite: "你好", isFirstEnter: true },
      { type: "compositionend", data: "你好" },
    );
    expect(dup.action).toBe("passthrough");
  });
});

describe("imeState — composing 态下手动 Ctrl+C 逃逸", () => {
  const composing: ImState = {
    kind: "composing",
    lastData: "nihao",
    beforeinputWrote: false,
  };

  it.each([
    { label: "标准 Ctrl+c", key: "c", code: "KeyC" },
    { label: "IME Process + KeyC", key: "Process", code: "KeyC" },
    { label: "控制字符 \\x03 + KeyC", key: "\x03", code: "KeyC" },
  ])("composing + $label → passthrough 并回到 idle(允许手动 Ctrl+C 解除隔离)", ({ key, code }) => {
    const r = decide(composing, {
      type: "keydown",
      key,
      code,
      isComposing: true,
      modifiers: { ctrl: true, meta: false, alt: false },
    });
    expect(r.action).toBe("passthrough");
    expect(r.nextState).toEqual({
      kind: "idle",
      lastData: "",
      hasUserActivity: false,
    });
  });

  it("composing + 非 Ctrl+C(Ctrl+a / 无 Ctrl 的 Process / Dvorak Ctrl+j@KeyC)仍 swallow", () => {
    for (const evt of [
      { key: "a", code: "KeyA", modifiers: { ctrl: true, meta: false, alt: false } },
      { key: "Process", code: "KeyC", modifiers: { ctrl: false, meta: false, alt: false } },
      { key: "j", code: "KeyC", modifiers: { ctrl: true, meta: false, alt: false } },
      { key: "c", code: "KeyC", modifiers: { ctrl: true, meta: false, alt: true } },
    ]) {
      const r = decide(composing, {
        type: "keydown",
        isComposing: true,
        ...evt,
      });
      expect(r.action).toBe("swallow");
      expect(r.nextState).toEqual(composing);
    }
  });
});