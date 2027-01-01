// src/lib/__tests__/terminalKeys.test.ts
//
// terminalKeys 是纯函数,目标覆盖率 > 95%。每个分支都有针对性 case。
//
// 用 KeyboardEventLike 纯对象构造,不需要 jsdom 的 KeyboardEvent。

import { describe, it, expect } from "vitest";
import { encodeKey, controlChar, isManualCtrlCEvent } from "../terminalKeys";
import type { KeyboardEventLike } from "../terminalKeys";

/** 构造一个最小的 KeyboardEventLike,默认值覆盖 95% 场景 */
function ev(overrides: Partial<KeyboardEventLike>): KeyboardEventLike {
  return {
    key: "",
    code: "",
    keyCode: 0,
    ctrlKey: false,
    altKey: false,
    shiftKey: false,
    metaKey: false,
    isComposing: false,
    ...overrides,
  };
}

describe("encodeKey — IME composition passthrough", () => {
  it("isComposing=true + 纯字符 → passthrough (let compositionend handle)", () => {
    expect(encodeKey(ev({ key: "a", isComposing: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("isComposing=true with keyCode=229 (Linux IME) → passthrough", () => {
    expect(
      encodeKey(ev({ key: "Process", isComposing: true, keyCode: 229 })),
    ).toEqual({ kind: "passthrough" });
  });

  // ─── WKWebView 真机回归 ───
  // 历史 bug:WKWebView 在中文 IME 输入后,isComposing 状态偶尔卡在
  // true 不清零。旧 encoder 在 line 67 有 `if (e.isComposing) return
  // passthrough`,导致所有 Enter/Delete/Backspace/Escape/方向键都
  // 静默失效(因为 beforeinput 也不响应这些结构键)。修复后,结构键
  // 在 isComposing=true 时仍然 send — 锁住这条不变量。
  it.each([
    ["Enter", "\r"],
    ["Backspace", "\x7f"],
    ["Delete", "\x1b[3~"],
    ["Escape", "\x1b"],
    ["Tab", "\t"],
    ["ArrowUp", "\x1b[A"],
    ["ArrowDown", "\x1b[B"],
    ["ArrowRight", "\x1b[C"],
    ["ArrowLeft", "\x1b[D"],
    ["Home", "\x1b[H"],
    ["End", "\x1b[F"],
    ["Insert", "\x1b[2~"],
    ["PageUp", "\x1b[5~"],
    ["PageDown", "\x1b[6~"],
    ["F1", "\x1bOP"],
    ["F5", "\x1b[15~"],
    ["F12", "\x1b[24~"],
  ])(
    "isComposing=true + 结构键 %s 仍然 send %j(WKWebView 残留状态回归)",
    (key, expected) => {
      expect(encodeKey(ev({ key, isComposing: true }))).toEqual({
        kind: "send",
        data: expected,
      });
    },
  );
});

describe("encodeKey — Cmd (Meta) passthrough", () => {
  it("Cmd+C → passthrough (browser copy)", () => {
    expect(encodeKey(ev({ key: "c", metaKey: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("Cmd+V → passthrough (browser paste)", () => {
    expect(encodeKey(ev({ key: "v", metaKey: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("Cmd+Q → passthrough (quit, even though no encode)", () => {
    expect(encodeKey(ev({ key: "q", metaKey: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("Cmd+Shift+4 → passthrough (macOS screenshot)", () => {
    expect(encodeKey(ev({ key: "4", metaKey: true, shiftKey: true }))).toEqual({
      kind: "passthrough",
    });
  });
});

describe("encodeKey — Dead / Process keys", () => {
  it("Dead key (macOS Option+` start) → passthrough", () => {
    expect(encodeKey(ev({ key: "Dead" }))).toEqual({ kind: "passthrough" });
  });

  it("Process key (IME) → passthrough", () => {
    expect(encodeKey(ev({ key: "Process" }))).toEqual({ kind: "passthrough" });
  });
});

describe("encodeKey — Enter / Backspace / Tab / Escape", () => {
  it("Enter → send \\r", () => {
    expect(encodeKey(ev({ key: "Enter" }))).toEqual({
      kind: "send",
      data: "\r",
    });
  });

  it("Backspace → send \\x7f", () => {
    expect(encodeKey(ev({ key: "Backspace" }))).toEqual({
      kind: "send",
      data: "\x7f",
    });
  });

  it("Tab → send \\t", () => {
    expect(encodeKey(ev({ key: "Tab" }))).toEqual({ kind: "send", data: "\t" });
  });

  it("Shift+Tab → send \\x1b[Z (back-tab)", () => {
    expect(encodeKey(ev({ key: "Tab", shiftKey: true }))).toEqual({
      kind: "send",
      data: "\x1b[Z",
    });
  });

  it("Escape → send \\x1b", () => {
    expect(encodeKey(ev({ key: "Escape" }))).toEqual({
      kind: "send",
      data: "\x1b",
    });
  });

  it("Ctrl+Enter → send \\r (Enter is a special key, not a control char)", () => {
    // Enter 优先匹配第一段 switch,不被 Ctrl 路径拦截
    expect(encodeKey(ev({ key: "Enter", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\r",
    });
  });
});

describe("encodeKey — Space", () => {
  it("Space alone → passthrough (let beforeinput handle the ' ')", () => {
    expect(encodeKey(ev({ key: " " }))).toEqual({ kind: "passthrough" });
  });

  it("Ctrl+Space → send \\x00 (Ctrl+@, legacy null byte)", () => {
    expect(encodeKey(ev({ key: " ", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x00",
    });
  });

  it("Shift+Space → passthrough (it's a regular space)", () => {
    expect(encodeKey(ev({ key: " ", shiftKey: true }))).toEqual({
      kind: "passthrough",
    });
  });
});

describe("encodeKey — Arrow keys", () => {
  it("ArrowUp → send \\x1b[A", () => {
    expect(encodeKey(ev({ key: "ArrowUp" }))).toEqual({
      kind: "send",
      data: "\x1b[A",
    });
  });

  it("ArrowDown → send \\x1b[B", () => {
    expect(encodeKey(ev({ key: "ArrowDown" }))).toEqual({
      kind: "send",
      data: "\x1b[B",
    });
  });

  it("ArrowRight → send \\x1b[C", () => {
    expect(encodeKey(ev({ key: "ArrowRight" }))).toEqual({
      kind: "send",
      data: "\x1b[C",
    });
  });

  it("ArrowLeft → send \\x1b[D", () => {
    expect(encodeKey(ev({ key: "ArrowLeft" }))).toEqual({
      kind: "send",
      data: "\x1b[D",
    });
  });
});

describe("encodeKey — Home / End / Ins / Del / PgUp / PgDn", () => {
  it("Home → \\x1b[H", () => {
    expect(encodeKey(ev({ key: "Home" }))).toEqual({
      kind: "send",
      data: "\x1b[H",
    });
  });

  it("End → \\x1b[F", () => {
    expect(encodeKey(ev({ key: "End" }))).toEqual({
      kind: "send",
      data: "\x1b[F",
    });
  });

  it("Insert → \\x1b[2~", () => {
    expect(encodeKey(ev({ key: "Insert" }))).toEqual({
      kind: "send",
      data: "\x1b[2~",
    });
  });

  it("Delete → \\x1b[3~", () => {
    expect(encodeKey(ev({ key: "Delete" }))).toEqual({
      kind: "send",
      data: "\x1b[3~",
    });
  });

  it("PageUp → \\x1b[5~", () => {
    expect(encodeKey(ev({ key: "PageUp" }))).toEqual({
      kind: "send",
      data: "\x1b[5~",
    });
  });

  it("PageDown → \\x1b[6~", () => {
    expect(encodeKey(ev({ key: "PageDown" }))).toEqual({
      kind: "send",
      data: "\x1b[6~",
    });
  });
});

describe("encodeKey — F1-F12", () => {
  it.each([
    ["F1", "\x1bOP"],
    ["F2", "\x1bOQ"],
    ["F3", "\x1bOR"],
    ["F4", "\x1bOS"],
    ["F5", "\x1b[15~"],
    ["F6", "\x1b[17~"],
    ["F7", "\x1b[18~"],
    ["F8", "\x1b[19~"],
    ["F9", "\x1b[20~"],
    ["F10", "\x1b[21~"],
    ["F11", "\x1b[23~"],
    ["F12", "\x1b[24~"],
  ])("F-key %s → %j", (key, expected) => {
    expect(encodeKey(ev({ key }))).toEqual({ kind: "send", data: expected });
  });
});

describe("encodeKey — Ctrl + letter", () => {
  it.each([
    ["a", "\x01"],
    ["b", "\x02"],
    ["c", "\x03"],
    ["d", "\x04"],
    ["e", "\x05"],
    ["f", "\x06"],
    ["g", "\x07"],
    ["h", "\x08"],
    ["i", "\x09"],
    ["j", "\x0a"],
    ["k", "\x0b"],
    ["l", "\x0c"],
    ["m", "\x0d"],
    ["n", "\x0e"],
    ["o", "\x0f"],
    ["p", "\x10"],
    ["q", "\x11"],
    ["r", "\x12"],
    ["s", "\x13"],
    ["t", "\x14"],
    ["u", "\x15"],
    ["v", "\x16"],
    ["w", "\x17"],
    ["x", "\x18"],
    ["y", "\x19"],
    ["z", "\x1a"],
  ])("Ctrl+%s (lowercase) → %j", (key, expected) => {
    expect(encodeKey(ev({ key, ctrlKey: true }))).toEqual({
      kind: "send",
      data: expected,
    });
  });

  it.each([
    ["A", "\x01"],
    ["B", "\x02"],
    ["Z", "\x1a"],
  ])("Ctrl+%s (uppercase) → %j", (key, expected) => {
    expect(encodeKey(ev({ key, ctrlKey: true }))).toEqual({
      kind: "send",
      data: expected,
    });
  });
});

describe("encodeKey — Ctrl + symbol", () => {
  it("Ctrl+@ → \\x00", () => {
    expect(encodeKey(ev({ key: "@", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x00",
    });
  });

  it("Ctrl+[ → \\x1b (ESC)", () => {
    expect(encodeKey(ev({ key: "[", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x1b",
    });
  });

  it("Ctrl+\\ → \\x1c", () => {
    expect(encodeKey(ev({ key: "\\", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x1c",
    });
  });

  it("Ctrl+] → \\x1d", () => {
    expect(encodeKey(ev({ key: "]", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x1d",
    });
  });

  it("Ctrl+^ → \\x1e", () => {
    expect(encodeKey(ev({ key: "^", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x1e",
    });
  });

  it("Ctrl+_ → \\x1f", () => {
    expect(encodeKey(ev({ key: "_", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x1f",
    });
  });

  it("Ctrl+? → \\x7f (DEL)", () => {
    expect(encodeKey(ev({ key: "?", ctrlKey: true }))).toEqual({
      kind: "send",
      data: "\x7f",
    });
  });

  it("Ctrl+1 (数字键,非 control char) → passthrough (let beforeinput handle)", () => {
    // Ctrl+1 不在 control char 表里,走字符路径,beforeinput 会处理 "1"
    expect(encodeKey(ev({ key: "1", ctrlKey: true }))).toEqual({
      kind: "passthrough",
    });
  });
});

describe("encodeKey — Alt + letter", () => {
  it("Alt+a → \\x1b a", () => {
    expect(encodeKey(ev({ key: "a", altKey: true }))).toEqual({
      kind: "send",
      data: "\x1ba",
    });
  });

  it("Alt+A (Shift) → \\x1b A", () => {
    expect(encodeKey(ev({ key: "A", altKey: true, shiftKey: true }))).toEqual({
      kind: "send",
      data: "\x1bA",
    });
  });

  it("Alt+数字 (Alt+1) → \\x1b1", () => {
    expect(encodeKey(ev({ key: "1", altKey: true }))).toEqual({
      kind: "send",
      data: "\x1b1",
    });
  });

  it("Ctrl+Alt+a (multi-modifier) → 走 Ctrl 路径", () => {
    // Ctrl+Alt+a 不在 Alt-only 路径,也不在 control char(因为有 altKey)
    // 落到字符路径,beforeinput 会发 'a'
    // 实际规则:Ctrl+Alt 组合由 Ctrl 决定(control char 路径)
    // 这里 controlChar("a") 返 "\x01",即使 altKey=true 也走 Ctrl 路径
    expect(encodeKey(ev({ key: "a", ctrlKey: true, altKey: true }))).toEqual({
      kind: "send",
      data: "\x01",
    });
  });
});

describe("encodeKey — Plain printable", () => {
  it("普通小写字母 → passthrough (beforeinput handles)", () => {
    expect(encodeKey(ev({ key: "a" }))).toEqual({ kind: "passthrough" });
  });

  it("普通大写字母(Shift) → passthrough", () => {
    expect(encodeKey(ev({ key: "A", shiftKey: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("数字 → passthrough", () => {
    expect(encodeKey(ev({ key: "1" }))).toEqual({ kind: "passthrough" });
    expect(encodeKey(ev({ key: "9" }))).toEqual({ kind: "passthrough" });
  });

  it("Shift+@ (IME pass-through case) → passthrough (beforeinput sends @)", () => {
    // 这是 round-3 修不好的 case:key="@", shiftKey=true, ctrlKey=false
    // 走字符路径,beforeinput 的 ev.data = "@" 直接发 PTY
    expect(encodeKey(ev({ key: "@", shiftKey: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("Shift+5 (Shift+%) → passthrough (beforeinput sends %)", () => {
    expect(encodeKey(ev({ key: "%", shiftKey: true }))).toEqual({
      kind: "passthrough",
    });
  });

  it("逗号 / 句号 / 斜杠 → passthrough", () => {
    expect(encodeKey(ev({ key: "," }))).toEqual({ kind: "passthrough" });
    expect(encodeKey(ev({ key: "." }))).toEqual({ kind: "passthrough" });
    expect(encodeKey(ev({ key: "/" }))).toEqual({ kind: "passthrough" });
  });

  it("中文输入法下输入的拼音(pass-through 的字母)→ passthrough", () => {
    // 比如拼音 "ni" 第一个 'n',key="n", beforeinput 拿 'n'
    expect(encodeKey(ev({ key: "n" }))).toEqual({ kind: "passthrough" });
  });
});

describe("encodeKey — Unknown / Edge", () => {
  it("空 key 字符串 → passthrough", () => {
    expect(encodeKey(ev({ key: "" }))).toEqual({ kind: "passthrough" });
  });

  it("多字符 key (e.g. 'Tab') 但 code 是 'Tab' 也能识别", () => {
    expect(encodeKey(ev({ key: "Tab" }))).toEqual({ kind: "send", data: "\t" });
  });

  it("未识别的长 key name → passthrough", () => {
    expect(encodeKey(ev({ key: "MediaPlayPause" }))).toEqual({
      kind: "passthrough",
    });
  });

  it("CapsLock → passthrough (modifier key)", () => {
    expect(encodeKey(ev({ key: "CapsLock" }))).toEqual({ kind: "passthrough" });
  });

  it("NumLock → passthrough (modifier key)", () => {
    expect(encodeKey(ev({ key: "NumLock" }))).toEqual({ kind: "passthrough" });
  });

  it("Shift (modifier alone) → passthrough", () => {
    expect(encodeKey(ev({ key: "Shift" }))).toEqual({ kind: "passthrough" });
  });

  it("Control (modifier alone) → passthrough", () => {
    expect(encodeKey(ev({ key: "Control" }))).toEqual({ kind: "passthrough" });
  });

  it("Alt (modifier alone) → passthrough", () => {
    expect(encodeKey(ev({ key: "Alt" }))).toEqual({ kind: "passthrough" });
  });

  it("Meta (modifier alone) → passthrough", () => {
    expect(encodeKey(ev({ key: "Meta" }))).toEqual({ kind: "passthrough" });
  });
});

describe("controlChar — direct unit tests", () => {
  it("lowercase letters a-z → 0x01-0x1a", () => {
    expect(controlChar("a")).toBe("\x01");
    expect(controlChar("c")).toBe("\x03");
    expect(controlChar("z")).toBe("\x1a");
  });

  it("uppercase letters A-Z → 0x01-0x1a (case-insensitive)", () => {
    expect(controlChar("A")).toBe("\x01");
    expect(controlChar("C")).toBe("\x03");
    expect(controlChar("Z")).toBe("\x1a");
  });

  it("@ / space → 0x00", () => {
    expect(controlChar("@")).toBe("\x00");
    expect(controlChar(" ")).toBe("\x00");
  });

  it("special symbols → ESC/FS/GS/RS/US/DEL", () => {
    expect(controlChar("[")).toBe("\x1b");
    expect(controlChar("\\")).toBe("\x1c");
    expect(controlChar("]")).toBe("\x1d");
    expect(controlChar("^")).toBe("\x1e");
    expect(controlChar("_")).toBe("\x1f");
    expect(controlChar("?")).toBe("\x7f");
  });

  it("数字 / 标点 → null (not a control char)", () => {
    expect(controlChar("1")).toBeNull();
    expect(controlChar("9")).toBeNull();
    expect(controlChar(",")).toBeNull();
    expect(controlChar(".")).toBeNull();
    expect(controlChar("/")).toBeNull();
  });

  it("空字符串 / 多字符 → null", () => {
    expect(controlChar("")).toBeNull();
    expect(controlChar("ab")).toBeNull();
  });
});

describe("isManualCtrlCEvent & encodeKey — IME 态 Ctrl+C 解除隔离逃逸", () => {
  it.each([
    { label: "标准 Ctrl+c", key: "c", code: "KeyC", keyCode: 67, isComposing: false },
    { label: "Ctrl+C 大写", key: "C", code: "KeyC", keyCode: 67, isComposing: false },
    { label: "中文 IME Process + KeyC", key: "Process", code: "KeyC", keyCode: 229, isComposing: true },
    { label: "控制字符 \\x03 + KeyC", key: "\x03", code: "KeyC", keyCode: 67, isComposing: false },
    { label: "IME Unidentified + KeyC", key: "Unidentified", code: "KeyC", keyCode: 229, isComposing: false },
  ])("$label → isManualCtrlCEvent=true 且 encodeKey 发送 \\x03", (overrides) => {
    const e = ev({ ctrlKey: true, ...overrides });
    expect(isManualCtrlCEvent(e)).toBe(true);
    expect(encodeKey(e)).toEqual({ kind: "send", data: "\x03" });
  });

  it("非 QWERTY 布局(如 Dvorak Ctrl+j 落在物理 KeyC)不得误判为 Ctrl+C", () => {
    const e = ev({ ctrlKey: true, key: "j", code: "KeyC" });
    expect(isManualCtrlCEvent(e)).toBe(false);
    expect(encodeKey(e)).toEqual({ kind: "send", data: "\x0a" });
  });

  it("无 Ctrl 的 Process / 带 Alt 或 Meta 修饰的 Ctrl+C 均不视为手动 Ctrl+C", () => {
    expect(isManualCtrlCEvent(ev({ key: "Process", code: "KeyC", ctrlKey: false }))).toBe(false);
    expect(encodeKey(ev({ key: "Process", code: "KeyC", ctrlKey: false }))).toEqual({
      kind: "passthrough",
    });
    expect(isManualCtrlCEvent(ev({ key: "c", code: "KeyC", ctrlKey: true, altKey: true }))).toBe(
      false,
    );
    expect(isManualCtrlCEvent(ev({ key: "c", code: "KeyC", ctrlKey: true, metaKey: true }))).toBe(
      false,
    );
  });
});
