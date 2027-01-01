// src/lib/platform.ts
//
// Windows 移植 Phase 3a(2026-08-24):前端热键体系的统一平台层。
//
// 应用级热键 modifier 语义:
//   - macOS:⌘(metaKey)—— 历史行为,所有 helper 在 macOS 上的判定与
//     改造前的字面条件逐字节等价(macOS 零回归是硬约束)。
//   - Windows:Ctrl+Shift —— 裸 Ctrl+letter 必须照旧透传给 PTY
//     (readline 行编辑 / Ctrl+C SIGINT / vim,与 macOS 侧「Ctrl 透传」
//     的设计意图一致,见 App.tsx 热键 dispatcher 的 round-118 注释),
//     所以应用 chord 不能只占 Ctrl;Ctrl+Shift 是 Windows 终端 app 的
//     通行约定(VSCode / Windows Terminal 的 tab 管理都是 Ctrl+Shift+*)。
//
// 平台检测复用 runShellPolicy.ts::detectOsFlavor(process.platform →
// navigator.userAgent 两级),不新增依赖、不引入第二份检测逻辑。
// 每次调用时现查(非模块加载期缓存),测试可以 stub process.platform
// 切换平台形态。

import i18n from "i18next";
import { detectOsFlavor } from "./runShellPolicy";
import { isManualCtrlCEvent } from "./terminalKeys";

/** 当前是否 macOS。Windows 移植前全前端隐式假设 true。 */
export function isMacPlatform(): boolean {
  return detectOsFlavor() === "macos";
}

/** 当前是否 Windows 宿主(linux 宿主 —— CI test-ts —— 归 macOS 语义侧)。 */
export function isWindowsHost(): boolean {
  return detectOsFlavor() === "windows";
}

/** keychain/Credential Manager transient 故障的用户文案(W5,2026-08-25):
 *  macOS 是「系统弹窗允许」语义;Windows 的 Credential Manager 无此概念。
 *  2026-09-07(review round-2 E2):迁 chat:finishBanner.keychainTransient*
 *  i18n key —— 此前硬编码中文,en 用户也看到中文。 */
export function keychainTransientText(): string {
  return isWindowsHost()
    ? i18n.t("chat:finishBanner.keychainTransientWindows")
    : i18n.t("chat:finishBanner.keychainTransient");
}

/** 热键判定需要的 KeyboardEvent 最小字段子集(便于测试用纯对象构造)。 */
export interface HotkeyEventLike {
  key: string;
  code: string;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  metaKey: boolean;
}

/**
 * 应用级热键的「主 modifier」:macOS = ⌘(metaKey);Windows = Ctrl+Shift。
 * 等价于 App.tsx dispatcher 原来的 `if (!e.metaKey) return;` 主闸 ——
 * macOS 上判定与现状逐字节一致。
 */
export function appModifierPressed(
  e: Pick<HotkeyEventLike, "ctrlKey" | "shiftKey" | "metaKey">,
): boolean {
  return isMacPlatform() ? e.metaKey : e.ctrlKey && e.shiftKey;
}

/**
 * 「Alt 组合」应用热键(⌘⌥←/→ 这类)的 modifier:
 * macOS = ⌘⌥(meta+alt);Windows = Ctrl+Alt。
 * App.tsx 的 pane 焦点导航与 TabStrip 的 tab 重排共用;Windows 侧
 * 焦点在 tablist 时 App 的 pane 导航让位给 TabStrip 重排(既有的
 * target-closest 让位逻辑平台无关,两侧 chord 相同也不冲突)。
 */
export function appAltModifierPressed(
  e: Pick<HotkeyEventLike, "ctrlKey" | "altKey" | "metaKey">,
): boolean {
  return isMacPlatform() ? e.metaKey && e.altKey : e.ctrlKey && e.altKey;
}

/**
 * 分支要求「不带 Shift」时的判定(⌘T / ⌘W / ⌘1-9 / ⌘0 / ⌘-):
 * macOS 查物理 shiftKey(与现状一致);Windows 的基础 chord 已含 Shift,
 * 恒 true —— shift 是 chord 的一部分,不是 disqualifier。
 */
export function appHotkeyNoShift(
  e: Pick<HotkeyEventLike, "shiftKey">,
): boolean {
  return isMacPlatform() ? !e.shiftKey : true;
}

/**
 * 分支要求「Shift 变体」时的判定(⌘⇧[ / ⌘⇧] / ⌘⇧F):
 * macOS 查物理 shiftKey(与现状一致);Windows 的基础 chord 已含 Shift,
 * 恒 true —— Shift 变体与基础 chord 是同一按键,直接映射到变体动作。
 *
 * 注意:⌘⇧D 这类「基础 / 变体是两个不同动作」的场景不要用本 helper
 * (Windows 上无法区分,会永远落到变体)—— 用 `isMacPlatform() &&
 * e.shiftKey` 直接区分,Windows 侧回落到基础动作。
 */
export function appHotkeyShiftVariant(
  e: Pick<HotkeyEventLike, "shiftKey">,
): boolean {
  return isMacPlatform() ? e.shiftKey : true;
}

/**
 * 数字热键(⌘1-9 / ⌘0 ↔ Ctrl+Shift+1-9 / 0)取数字字符:
 * macOS 用 e.key(布局感知,与现状一致);Windows 的 chord 自带 Shift,
 * US 布局下 Shift+数字的 e.key 是符号(!@#…)而非数字,改用物理键码
 * e.code(Digit1-9 / Digit0,布局无关)。非数字键返回 null。
 */
export function appHotkeyDigit(
  e: Pick<HotkeyEventLike, "key" | "code">,
): string | null {
  if (isMacPlatform()) {
    return /^[0-9]$/.test(e.key) ? e.key : null;
  }
  const m = /^Digit([0-9])$/.exec(e.code);
  return m ? m[1]! : null;
}

/**
 * Windows 终端剪贴板组合键判定(macOS 恒 null —— ⌘C/⌘V 由 metaKey
 * passthrough + 浏览器 copy/paste 事件处理,现状不动):
 *   - Ctrl+C:xterm 有选区 → "copy";无选区 → null(照旧由 encodeKey
 *     透传 \x03,SIGINT 语义 —— 与 macOS 的 Ctrl+C 行为一致)
 *   - Ctrl+V / Ctrl+Shift+V → "paste"
 *   - 其余 → null(其余 Ctrl+letter 透传 control byte)
 * Shift 不参与判定:Ctrl+Shift+C/V 与 Ctrl+C/V 同义(Windows 终端惯例)。
 */
export type WindowsClipboardCombo = "copy" | "paste";

export function windowsClipboardCombo(
  e: Pick<HotkeyEventLike, "key" | "ctrlKey" | "altKey" | "metaKey"> & {
    code?: string;
  },
  hasSelection: boolean,
): WindowsClipboardCombo | null {
  if (isMacPlatform()) return null;
  if (!e.ctrlKey || e.altKey || e.metaKey) return null;
  if (isManualCtrlCEvent(e)) return hasSelection ? "copy" : null;
  const k = e.key.length === 1 ? e.key.toLowerCase() : e.key;
  if (k === "v") return "paste";
  return null;
}

/**
 * Windows 应用级 Ctrl+Shift 热键的按键集合,与 `App.tsx` 主闸各分支
 * 一一对应(T/D/S/W/0-9/=/-/[/]/F)。2026-09-11(M6):Terminal 的 PTY
 * 守卫只吞这些键 + 方向键,其余 Ctrl+Shift+letter 照常透传为 control
 * byte —— 与 macOS 一致(Ctrl+Shift+A 在 mac 上就是 \x01),不再把整类
 * Ctrl+Shift 组合一刀切吞掉(旧行为导致 readline 的 Ctrl+Shift+A/E/K/U
 * 在 Windows 上失效)。**新增应用热键时同步这里**。
 */
const WINDOWS_APP_CHORD_KEYS: ReadonlySet<string> = new Set([
  "t",
  "d",
  "s",
  "w",
  "=",
  "+",
  "-",
  "_",
  "[",
  "{",
  "]",
  "}",
  "f",
]);

/**
 * 该事件是否是 Windows 的某个应用级 Ctrl+Shift 热键(应交给 App
 * dispatcher、不得落进 PTY)。数字用物理键码判定(与 `appHotkeyDigit`
 * 同口径,US 布局 Shift+数字的 e.key 是符号)。
 */
export function isWindowsAppChord(
  e: Pick<
    HotkeyEventLike,
    "key" | "code" | "ctrlKey" | "altKey" | "shiftKey"
  >,
): boolean {
  // 必须与 App.tsx 各分支的 `!e.altKey` 守卫一致:AltGr = Ctrl+Alt,若把
  // Ctrl+Alt+Shift+<chord> 也吞掉,App 因 altKey 不处理、Terminal 又拦截,
  // 按键就丢了(AltGr+Shift+字母在部分布局不可输入)。2026-09-11 review。
  if (!isWindowsHost() || !e.ctrlKey || !e.shiftKey || e.altKey) return false;
  if (/^Digit[0-9]$/.test(e.code)) return true;
  return WINDOWS_APP_CHORD_KEYS.has(e.key.toLowerCase());
}
