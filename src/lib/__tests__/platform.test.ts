// src/lib/platform.ts 单测(Windows 移植 Phase 3a,2026-08-24)。
//
// 平台形态用 stub process.platform 切换(idiom 同
// runShellPolicy.test.ts::detectOsFlavor):detectOsFlavor 优先读
// process.platform,每次调用现查,stub 即生效。
//
// 关键不变量:所有 helper 在 macOS 形态下的判定 = 改造前 App.tsx /
// TabStrip.tsx 里的字面条件(metaKey / !shiftKey / altKey+metaKey),
// macOS 零回归由这里的断言 + App.hotkeys.test.tsx 既有用例双重锁定。

import { describe, it, expect, afterEach } from "vitest";
import {
  isMacPlatform,
  appModifierPressed,
  appAltModifierPressed,
  appHotkeyNoShift,
  appHotkeyShiftVariant,
  appHotkeyDigit,
  windowsClipboardCombo,
  isWindowsAppChord,
  keychainTransientText,
} from "../platform";
import { setTestLocale } from "../../test/setup";

const origPlatform = Object.getOwnPropertyDescriptor(process, "platform")!;

function stubPlatform(value: string) {
  Object.defineProperty(process, "platform", { value, configurable: true });
}

afterEach(() => {
  Object.defineProperty(process, "platform", origPlatform);
});

/** 构造一个全 false modifier 的热键事件,按需覆盖。 */
function ev(over: Partial<{
  key: string;
  code: string;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  metaKey: boolean;
}> = {}) {
  return {
    key: "t",
    code: "KeyT",
    ctrlKey: false,
    altKey: false,
    shiftKey: false,
    metaKey: false,
    ...over,
  };
}

describe("isMacPlatform", () => {
  it("darwin → true", () => {
    stubPlatform("darwin");
    expect(isMacPlatform()).toBe(true);
  });
  it("win32 → false", () => {
    stubPlatform("win32");
    expect(isMacPlatform()).toBe(false);
  });
});

describe("appModifierPressed(应用热键主闸)", () => {
  it("macOS:等价于 e.metaKey", () => {
    stubPlatform("darwin");
    expect(appModifierPressed(ev({ metaKey: true }))).toBe(true);
    expect(appModifierPressed(ev())).toBe(false);
    // macOS 上 Ctrl / Ctrl+Shift 都不是应用热键(Ctrl 透传 PTY)
    expect(appModifierPressed(ev({ ctrlKey: true }))).toBe(false);
    expect(appModifierPressed(ev({ ctrlKey: true, shiftKey: true }))).toBe(false);
  });
  it("Windows:Ctrl+Shift 才是应用 chord", () => {
    stubPlatform("win32");
    expect(appModifierPressed(ev({ ctrlKey: true, shiftKey: true }))).toBe(true);
    // 裸 Ctrl 透传 PTY(readline / SIGINT),不是应用热键
    expect(appModifierPressed(ev({ ctrlKey: true }))).toBe(false);
    expect(appModifierPressed(ev({ shiftKey: true }))).toBe(false);
    // Windows 上 meta(Win 键)不参与
    expect(appModifierPressed(ev({ metaKey: true }))).toBe(false);
  });
});

describe("appAltModifierPressed(⌘⌥ 组合 / Windows Ctrl+Alt)", () => {
  it("macOS:等价于 metaKey && altKey", () => {
    stubPlatform("darwin");
    expect(appAltModifierPressed(ev({ metaKey: true, altKey: true }))).toBe(true);
    expect(appAltModifierPressed(ev({ altKey: true }))).toBe(false);
    expect(appAltModifierPressed(ev({ metaKey: true }))).toBe(false);
    expect(appAltModifierPressed(ev({ ctrlKey: true, altKey: true }))).toBe(false);
  });
  it("Windows:Ctrl+Alt", () => {
    stubPlatform("win32");
    expect(appAltModifierPressed(ev({ ctrlKey: true, altKey: true }))).toBe(true);
    expect(appAltModifierPressed(ev({ altKey: true }))).toBe(false);
    expect(appAltModifierPressed(ev({ metaKey: true, altKey: true }))).toBe(false);
  });
});

describe("appHotkeyNoShift(分支要求不带 Shift)", () => {
  it("macOS:等价于 !e.shiftKey", () => {
    stubPlatform("darwin");
    expect(appHotkeyNoShift(ev())).toBe(true);
    expect(appHotkeyNoShift(ev({ shiftKey: true }))).toBe(false);
  });
  it("Windows:chord 自带 Shift,恒 true", () => {
    stubPlatform("win32");
    expect(appHotkeyNoShift(ev({ shiftKey: true }))).toBe(true);
    expect(appHotkeyNoShift(ev())).toBe(true);
  });
});

describe("appHotkeyShiftVariant(分支要求 Shift 变体)", () => {
  it("macOS:等价于 e.shiftKey", () => {
    stubPlatform("darwin");
    expect(appHotkeyShiftVariant(ev({ shiftKey: true }))).toBe(true);
    expect(appHotkeyShiftVariant(ev())).toBe(false);
  });
  it("Windows:chord 自带 Shift,恒 true", () => {
    stubPlatform("win32");
    expect(appHotkeyShiftVariant(ev({ shiftKey: true }))).toBe(true);
  });
});

describe("appHotkeyDigit(数字热键取数)", () => {
  it("macOS:用 e.key(布局感知)", () => {
    stubPlatform("darwin");
    expect(appHotkeyDigit(ev({ key: "3", code: "Digit3" }))).toBe("3");
    expect(appHotkeyDigit(ev({ key: "0", code: "Digit0" }))).toBe("0");
    // shift+数字 / 非数字键 → null
    expect(appHotkeyDigit(ev({ key: "#", code: "Digit3", shiftKey: true }))).toBe(null);
    expect(appHotkeyDigit(ev({ key: "t", code: "KeyT" }))).toBe(null);
  });
  it("Windows:chord 自带 Shift,e.key 是符号,用 e.code", () => {
    stubPlatform("win32");
    // US 布局 Ctrl+Shift+3 → e.key "#",e.code "Digit3"
    expect(appHotkeyDigit(ev({ key: "#", code: "Digit3", ctrlKey: true, shiftKey: true }))).toBe("3");
    expect(appHotkeyDigit(ev({ key: ")", code: "Digit0", ctrlKey: true, shiftKey: true }))).toBe("0");
    expect(appHotkeyDigit(ev({ key: "T", code: "KeyT", ctrlKey: true, shiftKey: true }))).toBe(null);
  });
});

describe("windowsClipboardCombo(Ctrl+C/V 剪贴板组合)", () => {
  it("macOS:恒 null(⌘C/⌘V 走 metaKey passthrough,现状不动)", () => {
    stubPlatform("darwin");
    expect(windowsClipboardCombo(ev({ key: "c", metaKey: true }), true)).toBe(null);
    expect(windowsClipboardCombo(ev({ key: "c", ctrlKey: true }), true)).toBe(null);
    expect(windowsClipboardCombo(ev({ key: "v", ctrlKey: true }), false)).toBe(null);
  });
  it("Windows:Ctrl+C 有选区 → copy,无选区 → null(透传 \\x03)", () => {
    stubPlatform("win32");
    expect(windowsClipboardCombo(ev({ key: "c", ctrlKey: true }), true)).toBe("copy");
    expect(windowsClipboardCombo(ev({ key: "c", ctrlKey: true }), false)).toBe(null);
  });
  it("Windows:Ctrl+Shift+C 与 Ctrl+C 同义(e.key 大写)", () => {
    stubPlatform("win32");
    expect(
      windowsClipboardCombo(ev({ key: "C", ctrlKey: true, shiftKey: true }), true),
    ).toBe("copy");
  });
  it("Windows:Ctrl+V / Ctrl+Shift+V → paste", () => {
    stubPlatform("win32");
    expect(windowsClipboardCombo(ev({ key: "v", ctrlKey: true }), false)).toBe("paste");
    expect(
      windowsClipboardCombo(ev({ key: "V", ctrlKey: true, shiftKey: true }), false),
    ).toBe("paste");
  });
  it("Windows:其余 Ctrl+letter / 带 Alt / 带 Meta → null", () => {
    stubPlatform("win32");
    expect(windowsClipboardCombo(ev({ key: "x", ctrlKey: true }), true)).toBe(null);
    expect(windowsClipboardCombo(ev({ key: "c", ctrlKey: true, altKey: true }), true)).toBe(null);
    expect(windowsClipboardCombo(ev({ key: "c", ctrlKey: true, metaKey: true }), true)).toBe(null);
    // 无 Ctrl 的纯字母不拦
    expect(windowsClipboardCombo(ev({ key: "c" }), true)).toBe(null);
  });
  it("Windows:中文 IME 下 Process/\\x03 + KeyC 与 isManualCtrlCEvent 对齐(有选区 copy,无选区 null,Dvorak Ctrl+j 不误判)", () => {
    stubPlatform("win32");
    expect(
      windowsClipboardCombo(ev({ key: "Process", code: "KeyC", ctrlKey: true }), true),
    ).toBe("copy");
    expect(
      windowsClipboardCombo(ev({ key: "Process", code: "KeyC", ctrlKey: true }), false),
    ).toBe(null);
    expect(
      windowsClipboardCombo(ev({ key: "\x03", code: "KeyC", ctrlKey: true }), true),
    ).toBe("copy");
    expect(
      windowsClipboardCombo(ev({ key: "j", code: "KeyC", ctrlKey: true }), true),
    ).toBe(null);
  });
});

describe("keychainTransientText(keychain/凭据管理器 transient 文案)", () => {
  // 2026-09-07(review round-2 E2):文案迁 chat:finishBanner.keychainTransient*
  // 前是硬编码中文,en 用户也看到中文。
  // 2026-09-07(review round-3 G-4):zh 全角逗号统一为目录主流半角;
  // en "system prompt" 与 LLM 系统提示词术语冲突 → "macOS permission
  // dialog";Windows "in the system" Chinglish → "in Control Panel"。
  it("macOS zh:系统弹窗允许语义", () => {
    stubPlatform("darwin");
    expect(keychainTransientText()).toBe("无法访问钥匙串，请在系统弹窗中允许访问后再试");
  });
  it("Windows zh:Credential Manager 语义(无「系统弹窗允许」)", () => {
    stubPlatform("win32");
    expect(keychainTransientText()).toBe(
      "无法访问 Windows 凭据管理器,请重试;若持续失败请检查系统「凭据管理器」",
    );
  });
  it("macOS en:英文 Keychain 文案,弹窗不称 system prompt(术语冲突)", () => {
    stubPlatform("darwin");
    setTestLocale("en");
    const text = keychainTransientText();
    expect(text).toContain("Keychain");
    expect(text).toContain("macOS permission dialog");
    expect(text).not.toContain("system prompt");
    expect(text).not.toContain("钥匙串");
  });
  it("Windows en:英文 Credential Manager 文案,指向 Control Panel", () => {
    stubPlatform("win32");
    setTestLocale("en");
    const text = keychainTransientText();
    expect(text).toContain("Credential Manager");
    expect(text).toContain("Control Panel");
    expect(text).not.toContain("凭据管理器");
  });
});

describe("isWindowsAppChord(2026-09-11 M6)", () => {
  it("Windows:应用级 Ctrl+Shift 键命中(T/D/S/W/数字/符号/F)", () => {
    stubPlatform("win32");
    const base = { ctrlKey: true, altKey: false, shiftKey: true };
    for (const key of ["t", "T", "d", "s", "w", "=", "-", "[", "]", "f", "F"]) {
      expect(isWindowsAppChord({ ...base, key, code: "" })).toBe(true);
    }
    // 数字用物理键码(Shift+数字的 e.key 是符号)。
    expect(isWindowsAppChord({ ...base, key: "!", code: "Digit1" })).toBe(true);
    expect(isWindowsAppChord({ ...base, key: ")", code: "Digit0" })).toBe(true);
  });

  it("Windows:非应用组合不命中(交回 PTY,与 macOS 一致)", () => {
    stubPlatform("win32");
    const base = { ctrlKey: true, altKey: false, shiftKey: true };
    for (const key of ["a", "e", "k", "u", "q", "z"]) {
      expect(isWindowsAppChord({ ...base, key, code: "" })).toBe(false);
    }
    // 缺 Ctrl / Shift 不算 chord。
    expect(
      isWindowsAppChord({
        key: "t",
        code: "",
        ctrlKey: true,
        altKey: false,
        shiftKey: false,
      }),
    ).toBe(false);
    expect(
      isWindowsAppChord({
        key: "t",
        code: "",
        ctrlKey: false,
        altKey: false,
        shiftKey: true,
      }),
    ).toBe(false);
    // AltGr = Ctrl+Alt:不得吞(App 各分支都带 !e.altKey,吞了就丢键)。
    expect(
      isWindowsAppChord({ ...base, altKey: true, key: "t", code: "KeyT" }),
    ).toBe(false);
    expect(
      isWindowsAppChord({ ...base, altKey: true, key: "!", code: "Digit1" }),
    ).toBe(false);
  });

  it("macOS:恒 false(chord 是 ⌘ 系,不走本判定)", () => {
    stubPlatform("darwin");
    expect(
      isWindowsAppChord({
        key: "t",
        code: "KeyT",
        ctrlKey: true,
        altKey: false,
        shiftKey: true,
      }),
    ).toBe(false);
  });
});
