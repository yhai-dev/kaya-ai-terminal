// src/lib/keyRepeat.ts — 软件 key repeat 合成器(WKWebView 兜底)
//
// 背景:Tauri 2 的 macOS WKWebView 不把 OS-level key repeat frames 转发到
// page —— 长按 j 只有第一个 keydown 落地,后续 repeat 帧丢失(调查记录见
// commit 012487e / caf94ef;同类问题:MicrosoftEdge/WebView2Feedback#4810)。
// vim 里 hjkl 长按光标只动一格,就是这个原因。
//
// 历史:第一次修复(caf94ef,xterm.js 输入时代)用 attachCustomKeyEventHandler
// 合成 repeat,因 modifier 键 + 中文 IME 的 edge case 被 revert(0103cc4)。
// 本实现适配 2026-06-30 之后的 overlay 输入管线(Terminal.tsx 的 overlay
// <textarea> + imeState 状态机),与 caf94ef 的差异:
//   1. 不再拦 xterm.js —— xterm 不参与输入,合成器挂在 overlay 事件链上
//   2. 只覆盖 printable 单字符(vim 移动键 hjkl / w / b / x 等都是 printable),
//      结构键(方向键 / Backspace / Enter)不在本 issue 范围内
//   3. modifier 介入(ctrl/meta/alt)时调用方停止合成,避免 caf94ef 的组合键
//      edge case;compositionstart 时调用方 stopAll,避免 IME edge case
//
// 节奏与 caf94ef 一致:500ms 初始延迟 + 33ms tick(30Hz),对齐 macOS 默认
// 键盘 repeat。关键不变量(caf94ef 的教训):
//   - setInterval 必须等 setTimeout 触发后才启动 —— 从 T=0 起 tick 会让
//     普通单击(< 300ms)漏出 5-10 个幽灵字符
//   - keyup / window blur 必须停 timer —— WKWebView 切窗时可能不发 keyup,
//     不停就会在后台持续写 PTY(runaway)
//   - 只 repeat 最后按下的键(OS 语义:按新键时旧键的 repeat 停止)
//   - held 标识用 e.code(物理键码)而非 e.key:v1.2.6 之前用 e.key,
//     用户先松 Shift 再松字母键时 keyup 的 e.key 从大写变小写
//     (Shift+1 甚至从 "!" 变回 "1"),stop 匹配不上 → runaway
//     (2026-08-13 用户报告:输入 CHANGE 到 A 后 30Hz 无限写 A)
//
// 平台门控(Windows 移植 Phase 3b,2026-08-24):本模块整个是 macOS
// WKWebView 的 workaround。Windows WebView2 是 Chromium,原生把 OS key
// repeat 转发成 keydown(repeat=true),再跑这套合成器会每个键双写
// (原生 repeat + 合成 repeat)。安装方(Terminal.tsx)必须用
// createKeyRepeatManager():macOS 返回真实 KeyRepeatManager(行为逐字节
// 不变),非 macOS 返回同 API 形状的 no-op(不建 timer、不写 PTY)。

import { isMacPlatform } from "./platform";

export interface KeyRepeatManagerOptions {
  /** 每个 repeat tick 要写一个字符时调用。调用方负责守卫(modal / IME 状态)。 */
  write: (key: string) => void;
  /** 初始延迟,默认 500ms(对齐 macOS 系统默认 Delay Until Repeat) */
  initialDelayMs?: number;
  /** repeat tick 间隔,默认 33ms(~30Hz,对齐 macOS 默认 Key Repeat) */
  tickMs?: number;
}

type RepeatHandle = {
  initialTimeoutId: ReturnType<typeof setTimeout>;
  /** -1 哨兵:initial timeout 还没触发,interval 未启动 */
  intervalId: ReturnType<typeof setTimeout> | -1;
  code?: string;
};

export class KeyRepeatManager {
  private held = new Map<string, RepeatHandle>();
  private write: (key: string) => void;
  private initialDelayMs: number;
  private tickMs: number;

  constructor(opts: KeyRepeatManagerOptions) {
    this.write = opts.write;
    this.initialDelayMs = opts.initialDelayMs ?? 500;
    this.tickMs = opts.tickMs ?? 33;
  }

  /**
   * held 集合的标识:e.code(物理键码)优先,不受 Shift 状态影响;
   * 调用方拿不到 code 时退化为 e.key。e.key 会随 Shift 是否按住变化
   * ("A"↔"a"、"!"↔"1"),直接做标识会出现 start/stop 键不匹配。
   */
  private static idOf(key: string, code?: string): string {
    return code ? `code:${code}` : `key:${key}`;
  }

  isHeld(key: string, code?: string): boolean {
    return this.held.has(KeyRepeatManager.idOf(key, code));
  }

  get heldCount(): number {
    return this.held.size;
  }

  /**
   * 首个 keydown 时启动 repeat。幂等:同键重复 start 不起双 timer。
   * 按新键时停掉其他键的 repeat(OS 只 repeat 最后按下的键,避免
   * 按住 j 再按 k 时 j/k 交替写入)。
   * @param code 物理键码(e.code)。缺省/为空时用 key 做标识(向后兼容)。
   *            传 code 才能避免"先松 Shift 再松字母键"时 keyup 的 key
   *            大小写变了 stop 匹配不上 → runaway。
   */
  start(key: string, code?: string): void {
    const id = KeyRepeatManager.idOf(key, code);
    if (this.held.has(id)) return;
    // OS 语义:repeat 只属于最后按下的键
    this.stopAll();

    const initialTimeoutId = setTimeout(() => {
      // timer 已被 stop/stopAll 清掉 → no-op
      if (this.held.get(id)?.initialTimeoutId !== initialTimeoutId) return;
      this.write(key);
      // write 回调可能同步调用 stop/stopAll:必须复验代次再建 interval,防止泄漏永驻定时器
      const h = this.held.get(id);
      if (!h || h.initialTimeoutId !== initialTimeoutId) return;
      const intervalId = setInterval(() => {
        if (this.held.get(id)?.intervalId === intervalId) {
          this.write(key);
        }
      }, this.tickMs);
      h.intervalId = intervalId;
    }, this.initialDelayMs);

    this.held.set(id, { initialTimeoutId, intervalId: -1, code });
  }

  /** keyup 时停止对应键。未 held 的键是 no-op;但若 keyup 或 held 键缺 e.code 且
   * 匹配 miss 时兜底 stopAll(见下方实现注释),不再是纯 no-op。
   *  @param code 物理键码(e.code)。缺省/为空时用 key 做标识(向后兼容)。 */
  stop(key: string, code?: string): void {
    const id = KeyRepeatManager.idOf(key, code);
    const handle = this.held.get(id);
    if (handle) {
      clearTimeout(handle.initialTimeoutId);
      if (handle.intervalId !== -1) {
        clearInterval(handle.intervalId);
      }
      this.held.delete(id);
      return;
    }
    // 兜底:primary 匹配 miss 且 keyup 或 held 任一侧缺 e.code(虚拟键盘 /
    // IME 路径 e.code 为空或单侧不对称缺失)→ 全清避免身份漂移引发 runaway。
    if (this.held.size > 0 && (!code || [...this.held.values()].some((h) => !h.code))) {
      this.stopAll();
    }
  }

  /** window blur / compositionstart / 组件卸载时全清。 */
  stopAll(): void {
    for (const handle of this.held.values()) {
      clearTimeout(handle.initialTimeoutId);
      if (handle.intervalId !== -1) {
        clearInterval(handle.intervalId);
      }
    }
    this.held.clear();
  }
}

// ─── 平台门控(Windows 移植 Phase 3b,2026-08-24)────────────────────────

/** KeyRepeatManager 的公开 API 形状(noop 实现与真实实现共用)。 */
export interface KeyRepeatLike {
  isHeld(key: string, code?: string): boolean;
  readonly heldCount: number;
  start(key: string, code?: string): void;
  stop(key: string, code?: string): void;
  stopAll(): void;
}

/**
 * 非 macOS 的 no-op 实现:WebView2(Chromium)原生转发 key repeat,
 * 软件合成器整个不装 —— 不建 timer、不写 PTY、isHeld 恒 false。
 * 保留同形 API 让 Terminal.tsx 的事件链调用点零分叉。
 */
class NoopKeyRepeatManager implements KeyRepeatLike {
  isHeld(_key: string, _code?: string): boolean {
    return false;
  }
  get heldCount(): number {
    return 0;
  }
  start(_key: string, _code?: string): void {}
  stop(_key: string, _code?: string): void {}
  stopAll(): void {}
}

/**
 * 安装入口(唯一推荐用法):macOS 返回真实 KeyRepeatManager(WKWebView
 * 不转发 OS key-repeat 的兜底,行为与 Phase 3b 前逐字节一致);非 macOS
 * 返回 NoopKeyRepeatManager(Chromium 原生 repeat,合成器禁用)。
 */
export function createKeyRepeatManager(
  opts: KeyRepeatManagerOptions,
): KeyRepeatLike {
  return isMacPlatform()
    ? new KeyRepeatManager(opts)
    : new NoopKeyRepeatManager();
}
