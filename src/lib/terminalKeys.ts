// src/lib/terminalKeys.ts
//
// 纯函数:把 KeyboardEvent 翻译成 PTY 字节序列。Terminal.tsx 的 overlay
// <textarea> 在 onKeyDown 里调它,根据返回决定:
//   - "send":writeToShell(data) + preventDefault
//   - "passthrough":什么都不做,让浏览器 / beforeinput 自己处理
//   - "preventDefault":不写 PTY,但 preventDefault 阻止浏览器默认行为
//
// 设计原则:
//   1. 跟 xterm.js 内部的 evaluateKeyboardEvent 表基本对齐,覆盖日常
//      95% 场景(普通字符 / 方向键 / F1-F12 / Home/End/PgUp/PgDn / Enter
//      / Backspace / Tab / Esc / Ctrl+A-Z / Alt+char)
//   2. 不实现 Kitty kbd protocol / modifyOtherKeys (round-N+1 的事)
//   3. Cmd (Meta) 组合键不拦截,让浏览器处理(Cmd+C / Cmd+V / Cmd+W
//      / Cmd+Tab 切窗 / Cmd+Q 退出)
//   4. IME composition 进行中 (isComposing=true) 不拦截,等 compositionend
//   5. Dead key (Option+` 之类) 不发,等下一次 keypress
//   6. 不可识别的 key,passthrough 给浏览器
//
// 历史:之前的实现是 xterm.js 自己处理 keydown 路径,WKWebView + macOS
// 中文 IME 下会有 IME pass-through 字符(Shift+@ 等)被丢弃的 bug
// (xtermjs/xterm.js#5887)。本文件是替代 xterm.js 输入管道的 spec 实现。

export type KeyEncodingResult =
  | { kind: "send"; data: string }
  | { kind: "passthrough" };

/**
 * KeyboardEvent 字段的最小子集,方便测试用纯对象构造。
 * 实际 React 事件是 KeyboardEvent 实例,字段名一致。
 */
export interface KeyboardEventLike {
  key: string;
  code: string;
  keyCode: number;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  metaKey: boolean;
  isComposing: boolean;
}

/**
 * 识别独立手动 Ctrl+C(无 Alt / Meta),包含中文 IME 下 key 退化为
 * "Process" / "Dead" / "Unidentified" / "\x03" 或非 ASCII 字符的场景。
 * 若 key 本身是另一 ASCII 字母(如 Dvorak 布局物理 KeyC 对应 j),返回 false,
 * 避免破坏非 QWERTY 键位映射。
 */
export function isManualCtrlCEvent(e: {
  key: string;
  code?: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
}): boolean {
  if (!e.ctrlKey || e.altKey || e.metaKey) return false;
  if (e.key === "c" || e.key === "C" || e.key === "\x03") return true;
  return e.code === "KeyC" && !/^[a-zA-Z]$/.test(e.key);
}

/**
 * 把一个键盘事件翻译成 PTY 字节序列 / 默认行为指示。
 *
 * 优先级(从上到下):
 *   1. isComposing === true → passthrough(IME compositionend 会处理)
 *   2. metaKey === true → passthrough(Cmd 组合键,让浏览器处理)
 *   3. key === "Dead" → passthrough(死键,等下一次 keypress)
 *   4. key === "Process" → passthrough(IME 处理中)
 *   5. 已知特殊键(Enter / Backspace / Tab / Esc / 方向键 / F1-F12 /
 *      Home / End / PgUp / PgDn / Ins / Del) → send 对应转义
 *   6. Ctrl + 单字符(Ctrl 优先,即使带 Alt 修饰键) → send Ctrl 字节
 *   7. Alt + 单字符(无 Ctrl) → send ESC + 字符
 *   8. 单字符(无 Ctrl / Alt) → passthrough(让 beforeinput 处理)
 *   9. 其他 → passthrough(浏览器可能想自己处理,例如导航键)
 *
 * @example
 *   encodeKey({ key: "Enter", ... }) // { kind: "send", data: "\r" }
 *   encodeKey({ key: "ArrowUp", ... }) // { kind: "send", data: "\x1b[A" }
 *   encodeKey({ key: "a", ... }) // { kind: "passthrough" } → beforeinput 处理
 *   encodeKey({ key: "c", metaKey: true, ... }) // { kind: "passthrough" } → Cmd+C
 *   encodeKey({ key: "A", ctrlKey: true, ... }) // { kind: "send", data: "\x01" }
 */
export function encodeKey(e: KeyboardEventLike): KeyEncodingResult {
  // 注:历史上 encoder 在开头有 `if (e.isComposing) return passthrough`。
  // WKWebView + macOS 在中文 IME 输入后,isComposing 状态偶尔会卡在
  // true 不清零,导致所有键(尤其 Enter/Delete/Backspace)被 passthrough,
  // 但 beforeinput 不响应结构键 → Enter/Delete 永久失效。
  // 修复:encoder 不再做 isComposing 早 return。结构键(Enter / Delete /
  // Backspace / Escape / 方向键 / Home / End / PgUp / PgDn / Insert /
  // Tab / F1-F12)在 isComposing=true 时仍走 encode 路径(见下方
  // switch)。纯字符的 IME 候选处理交给 beforeinput handler 配合
  // compositionend(WKWebView 上 compositionend 会 fire,纯字符的 IME
  // 状态不影响结构键)。

  // 1. Cmd (Meta) 组合键 — 浏览器处理(Cmd+C / Cmd+V / Cmd+W / Cmd+Tab)
  if (e.metaKey) return { kind: "passthrough" };

  // 1b. 手动 Ctrl+C(含中文 IME 下 key="Process"/"\x03" + code="KeyC")必须
  // 优先透传为 \x03,确保被隔离终端可随时通过手动 Ctrl+C 解除隔离。
  if (isManualCtrlCEvent(e)) return { kind: "send", data: "\x03" };

  // 2. 死键 — 等下一次 keypress
  if (e.key === "Dead" || e.key === "Process") {
    return { kind: "passthrough" };
  }

  // 3. 已知特殊键
  switch (e.key) {
    case "Enter":
      return { kind: "send", data: "\r" };
    case "Backspace":
      return { kind: "send", data: "\x7f" };
    case "Tab":
      // Shift+Tab = back-tab
      return { kind: "send", data: e.shiftKey ? "\x1b[Z" : "\t" };
    case "Escape":
      return { kind: "send", data: "\x1b" };
    case " ":
      // 空格在 Ctrl 状态下走 Ctrl 路径,无 Ctrl 时走字符路径
      // 这里 e.key === " " 但 e.code 可能是 "Space"
      if (e.ctrlKey) return { kind: "send", data: "\x00" };
      return { kind: "passthrough" };

    // 方向键
    case "ArrowUp":
      return { kind: "send", data: "\x1b[A" };
    case "ArrowDown":
      return { kind: "send", data: "\x1b[B" };
    case "ArrowRight":
      return { kind: "send", data: "\x1b[C" };
    case "ArrowLeft":
      return { kind: "send", data: "\x1b[D" };

    // Home / End / Ins / Del / PgUp / PgDn
    case "Home":
      return { kind: "send", data: "\x1b[H" };
    case "End":
      return { kind: "send", data: "\x1b[F" };
    case "Insert":
      return { kind: "send", data: "\x1b[2~" };
    case "Delete":
      return { kind: "send", data: "\x1b[3~" };
    case "PageUp":
      return { kind: "send", data: "\x1b[5~" };
    case "PageDown":
      return { kind: "send", data: "\x1b[6~" };

    // F1-F4:SS3 序列 (\x1bOP / \x1bOQ / \x1bOR / \x1bOS)
    case "F1":
      return { kind: "send", data: "\x1bOP" };
    case "F2":
      return { kind: "send", data: "\x1bOQ" };
    case "F3":
      return { kind: "send", data: "\x1bOR" };
    case "F4":
      return { kind: "send", data: "\x1bOS" };
    // F5-F12:CSS 序列
    case "F5":
      return { kind: "send", data: "\x1b[15~" };
    case "F6":
      return { kind: "send", data: "\x1b[17~" };
    case "F7":
      return { kind: "send", data: "\x1b[18~" };
    case "F8":
      return { kind: "send", data: "\x1b[19~" };
    case "F9":
      return { kind: "send", data: "\x1b[20~" };
    case "F10":
      return { kind: "send", data: "\x1b[21~" };
    case "F11":
      return { kind: "send", data: "\x1b[23~" };
    case "F12":
      return { kind: "send", data: "\x1b[24~" };
  }

  // 5. Ctrl + 单字符 → control byte(Ctrl 优先,即使带 Alt 修饰键)
  // 跟 xterm.js / iTerm2 / gnome-terminal 行为一致:Ctrl+Alt+letter 走 Ctrl 路径
  if (e.ctrlKey && e.key.length === 1) {
    const code = controlChar(e.key);
    if (code !== null) return { kind: "send", data: code };
  }

  // 6. Alt + 单字符 → ESC + 字符
  if (e.altKey && e.key.length === 1) {
    return { kind: "send", data: "\x1b" + e.key };
  }

  // 7. 普通可打印字符(无 Ctrl / Alt) → 让 beforeinput 处理
  // 即使 composing=true 也 passthrough — IME 会自己处理 composition,
  // 我们的 beforeinput handler 已经会忽略 insertCompositionText 类型的
  // 中间 fragments,只等 compositionend 拿到最终结果。
  if (e.key.length === 1) {
    return { kind: "passthrough" };
  }

  // 8. 不可识别的键(例如某些媒体键 / 浏览器键)
  return { kind: "passthrough" };
}

/**
 * Ctrl + 字母 / 符号 → 对应的 control byte(0x00-0x1f)。
 * - Ctrl+A..Ctrl+Z → 0x01..0x1a
 * - Ctrl+@ → 0x00
 * - Ctrl+[ → 0x1b(ESC)
 * - Ctrl+\ → 0x1c
 * - Ctrl+] → 0x1d
 * - Ctrl+^ → 0x1e
 * - Ctrl+_ → 0x1f
 * - Ctrl+? → 0x7f(DEL)
 * - Ctrl+ 空格 → 0x00
 * 返回 null 表示这不是一个有效的 Ctrl 组合(例如 Ctrl+1 应该走其他路径)
 *
 * 注意:`encodeKey` 的 special-key switch 已经拦截了空格、Enter、Tab 等,
 * 实际 `encodeKey` 不会让 `Ctrl+Space` 走到这里;只有直接调用
 * `controlChar(" ")` 的代码才会命中此处的 `case " "` 分支。这个函数
 * 主要是为 encodeKey 提供 a-z 字母的转换。@ 和 ` ` 同时映射到 \x00 是
 * 故意行为(Ctrl+@ 和 Ctrl+Space 都发 NUL 字节,跟 xterm.js / iTerm2 一致)。
 */
export function controlChar(key: string): string | null {
  if (key.length !== 1) return null;

  const code = key.charCodeAt(0);

  // Ctrl+A..Ctrl+Z(a-z 字母,不区分大小写)
  if (code >= 0x61 && code <= 0x7a) {
    return String.fromCharCode(code - 0x60);
  }
  // Ctrl+A..Ctrl+Z 大写形式
  if (code >= 0x41 && code <= 0x5a) {
    return String.fromCharCode(code - 0x40);
  }

  switch (key) {
    case "@":
    case " ":
      return "\x00";
    case "[":
      return "\x1b";
    case "\\":
      return "\x1c";
    case "]":
      return "\x1d";
    case "^":
      return "\x1e";
    case "_":
      return "\x1f";
    case "?":
      return "\x7f";
  }

  return null;
}
