// src/lib/reloadBlocker.ts
//
// Round-133: 拦截 WebView 内置 context menu 和 reload 快捷键
// (Cmd+R / Shift+Cmd+R / F5),堵住右键 Reload 触发的 PTY
// 资源泄漏路径(老 zsh / master FD / ZDOTDIR / scrollback log
// 全部不清理)。详细设计见
// docs/superpowers/specs/2026-07-22-disable-reload-entry-design.md。
//
// 注意:故意不拦 Ctrl+R — zsh/bash/fish 的 Ctrl+R 是 reverse-i-search
// (src/lib/terminalKeys.ts:154-159 把 Ctrl+R 映射成 0x12),round-118
// 显式打开 Ctrl+letter 到 PTY 的 pass-through。本模块是 capture phase
// 拦截,会抢先于 PTY encoder 吃掉 Ctrl+R → 用户最常用的 shell history
// search binding 就废了。Ctrl+R 绝不能进 blocklist。
//
// 单一 owner:本模块是 reload 拦截的唯一 source of truth。要完全
// 恢复 reload 入口:删本文件 + 删 App.tsx 的 useEffect 引用 + 删
// 相关测试。blocklist 留空 + install 仍 noop,作为"显式标记无
// reload 入口"的 idiom。

let installed = false;
let cleanup: (() => void) | null = null;

const RELOAD_KEY_BLOCKLIST: ReadonlyArray<{
  key: string; // ALWAYS lowercase; uppercase is normalized in isReloadKey
  metaKey?: boolean;
  ctrlKey?: boolean;
  shiftKey?: boolean;
  altKey?: boolean;
}> = [
  { key: "r", metaKey: true }, // Cmd+R — matches lowercase "r"
  { key: "r", metaKey: true, shiftKey: true }, // Shift+Cmd+R — uppercase "R" → normalized
  // 无 Ctrl+R / Ctrl+F5 条目:WebView2(Windows 生产 WebView)不像
  // WKWebView dev 模式有默认 reload chord,Windows 侧暂无 reload
  // 快捷键需要拦截;若未来发现 WebView2 默认 bind 再补。
  { key: "F5" }, // F5 — already lowercase (canonical W3C form)
];

function isReloadKey(e: KeyboardEvent): boolean {
  // W3C DOM: e.key for letter keys reflects Shift/Caps Lock state
  // (Shift+r → "R", Caps Lock + r → "R"). Normalize single-char
  // ASCII letters to lowercase so the blocklist can be written in
  // canonical lowercase form. Special keys (F5, ArrowUp, etc.)
  // are NOT letters, so we only lowercase a-z.
  const key =
    e.key.length === 1 && /^[a-z]$/i.test(e.key)
      ? e.key.toLowerCase()
      : e.key;

  return RELOAD_KEY_BLOCKLIST.some((entry) => {
    if (key !== entry.key) return false;
    // Strict-exact modifier match: undefined modifier must mean
    // the event also has that modifier unset. Use ?? false to make
    // the contract explicit (matches the blocklist table verbatim).
    if (e.metaKey !== (entry.metaKey ?? false)) return false;
    if (e.ctrlKey !== (entry.ctrlKey ?? false)) return false;
    if (e.shiftKey !== (entry.shiftKey ?? false)) return false;
    if (e.altKey !== (entry.altKey ?? false)) return false;
    return true;
  });
}

export function installReloadBlocker(): () => void {
  if (installed) return cleanup!;

  const handleContextMenu = (e: MouseEvent) => {
    e.preventDefault();
    e.stopImmediatePropagation();
  };

  const handleKeyDown = (e: KeyboardEvent) => {
    if (isReloadKey(e)) {
      e.preventDefault();
      e.stopImmediatePropagation();
    }
  };

  document.addEventListener("contextmenu", handleContextMenu, { capture: true });
  window.addEventListener("keydown", handleKeyDown, { capture: true });

  installed = true;
  cleanup = () => {
    document.removeEventListener("contextmenu", handleContextMenu, { capture: true });
    window.removeEventListener("keydown", handleKeyDown, { capture: true });
    installed = false;
    cleanup = null;
  };

  return cleanup;
}

/**
 * @internal
 * Test-only: 强制清理模块级 state。生产代码不应调用。
 * 用于 `beforeEach` 清状态,避免测试间污染。
 */
export function __resetReloadBlockerForTests(): void {
  if (cleanup) cleanup();
}
