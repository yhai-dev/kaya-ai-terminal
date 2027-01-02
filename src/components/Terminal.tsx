import { cancelInitialAgentLaunch, claimInitialAgentLaunch, deliverInitialAgentLaunch, launchWire, useAgentLaunchPhase } from "../lib/agentLaunch";
// 真正的双向 terminal —— xterm.js 渲染 PTY 输出,用户输入回写到 PTY stdin
// v22: 共享 active tab 的 sessionId(terminal.tabs[activeTabId].sessionId),
// 旧版本 v21 通过 store.shell.sessionId 共享单数 PTY —— 现在不再适用。
//
// 用户在 terminal 里的操作不设限制——用户对自己的 shell 行为负责;
// AI 侧的危险命令拦截由 chat 中的 safety.ts 负责。
//
// 输入路径(2026-06-30 round-3 后):
//   用户按键 → 透明 <textarea> overlay(terminal-body 内)→ 我们的事件链
//   → encodeKey() 编码 → writeToShell() 写 PTY stdin
//   xterm.js 的 textarea 仍然存在(留给 OS 快捷键 / mouse selection)但
//   pointer-events: none + tabIndex: -1,不参与键盘输入。
//
// 这一改动的根因是 xterm.js 6.0.0 在 WKWebView + macOS 中文 IME 下
// 会丢弃 IME pass-through 字符(Shift+@ 等),upstream issue #5887。
// 我们用 overlay 完全旁路 xterm.js 的输入管道,让浏览器原生
// composition / beforeinput / keydown 事件直接对接我们的 PTY。
// 详见 docs/superpowers/specs/2026-06-30-ime-input-overlay.md。
//
// Windows 移植 Phase 3b 排查结论(2026-08-24):overlay 输入管线是
// 全平台唯一输入路径,不是 WKWebView 专属 workaround —— WebView2
// (Chromium) 下同样走这里,不做平台分叉(分叉=两套输入路径维护
// 成本 + 行为漂移风险)。WKWebView 特有的 quirk 兜底(key repeat
// 合成 / IME isFirstEnter 等)在各自模块内按 isMacPlatform() 门控。
import { memo, useCallback, useEffect, useRef, useState } from "react";
import { OverviewTaskDraft } from "./OverviewTaskDraft";
import { registerViewport } from "../lib/terminalThumbnail";
import { useTranslation } from "react-i18next";
import { Terminal as XTerm } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { createTerminalResizeCoordinator, normalizeTerminalSize } from "../lib/terminalResize";
import { WebglAddon } from "@xterm/addon-webgl";
import "@xterm/xterm/css/xterm.css";
import {
  type TerminalInputIntent,
  writeToShell,
  writeTerminalInput,
  writeTerminalReply,
  resizeShell,
  createShellSession,
  readScrollbackChunk,
  discardScrollbackReplay,
  closeShellSession,
  detachShellUi,
  readLiveAttachSnapshot,
  discardLiveAttachSnapshot,
  appendAppLog,
  openExternalUrl,
} from "../lib/tauri";
import { useStore, findPaneById } from "../lib/store";
import {
  clearHostedSession,
  confirmPaneHostedAfterCreate,
  decodeLiveAttachBase64,
  markPaneHostedSession,
  removeLivePaneId,
  trackPaneDetach,
} from "../lib/ptyHostState";
import { encodeKey, isManualCtrlCEvent } from "../lib/terminalKeys";
import {
  windowsClipboardCombo,
  isWindowsHost,
  isWindowsAppChord,
} from "../lib/platform";
import { createKeyRepeatManager } from "../lib/keyRepeat";
import {
  registerWebglTerminal,
  scheduleSharedAtlasSweep,
} from "../lib/webglAtlasMaintenance";
import {
  attachRenderer,
  detachRenderer,
  notifyRendererHidden,
  notifyRendererVisible,
} from "../lib/webglRendererLifecycle";
import { detectForegroundProcess } from "../lib/foregroundDetect";
import { sanitizeTerminalTitle } from "../lib/text";
import {
  initialState,
  decide,
  type ImState,
  type ImEvent,
} from "../lib/imeState";
import {
  setActiveXtermRef,
  markScrollbackBuffering,
  streamScrollbackThenLive,
  waitForStaticHistoryDrain,
  recordFittedPtySize,
  getLastFittedPtySize,
  resetScrollbackState,
  registerTabD1,
  unregisterTabD1,
  createScrollbackEraseFilter,
  reportParserWriteFailure,
  type XtermRegistrationCleanup,
} from "../lib/terminalTabs";
import {
  beginHistoryPreparation,
  type HistoryPreparation,
  type PreparedHistory,
} from "../lib/terminalRecovery";
import { awaitBounded, waitAnimationFrames } from "../lib/boundedWait";
import type { TerminalPane, TerminalTab } from "../lib/store";
import {
  isWriteDomainBusy,
  noteWriteToShellFailure,
  noteWriteToShellSettled,
  notifyWriteDomainBusy,
  writeDomainBusyMessageKey,
  writeDomainBusyRecovery,
} from "../lib/writeFailureLog";
import { reconnectShell } from "../lib/reconnect";
import { scheduleRunningAgentStatusRefresh } from "../lib/runningAgents";
import { toast } from "../lib/toast";
import { TerminalRecoveryBar } from "./TerminalRecoveryBar";

// 2026-10-30:测量与应用分离。live resize 的节流/确认/重试由
// terminalResize.ts 统一管理；resize/font 不再向活 PTY 流注入 ED2/H。

// E11(2026-09-18,黑盒缺陷:「+」/⌘T 新建 tab 标题停在 "shell"、终端
// 永久空白):D1 的「条件未就绪」bail 此前是裸 return —— pane 状态不变、
// trigger effect 不重跑,pane 永久卡 pending。现改为有界退避重试,耗尽后
// 翻 dead(露出既有重连入口)+ app_log;隐藏 pane 不占此预算(纯事件驱动
// 恢复,见 doCreateRef effect 内的 E11 注释)。默认总窗口 ~9.25s。
// 单测用 __setD1RetryDelaysForTests 缩短,避免付出真实墙钟。
const D1_RETRY_DELAYS_DEFAULT: readonly number[] = [150, 400, 1000, 2500, 5000];
const D1_GATEWAY_NOT_READY_DELAYS_DEFAULT: readonly number[] = [250, 500, 1000, 2000, 3000, 4000];
let d1RetryDelaysMs: readonly number[] = D1_RETRY_DELAYS_DEFAULT;

/** Test-only: 覆写 / 恢复 D1 退避序列(传 null 恢复默认)。 @internal */
export function __setD1RetryDelaysForTests(
  delays: readonly number[] | null,
): void {
  d1RetryDelaysMs = delays ?? D1_RETRY_DELAYS_DEFAULT;
}

// E11 看门狗:单次 D1 落地前尝试的硬超时。fonts.ready / rAF /
// createShellSession 楔死时,inFlightD1 占位永不释放,后续 trigger effect /
// RO 补踢全部被 dedupe 吞掉 —— pane 永久卡 pending。超时后:解除占位 +
// app_log;隐藏 pane 保持 pending 等激活补踢,可见 pane 主动补踢重试、连续
// D1_TIMEOUT_GIVE_UP_STREAK 次超时才翻 dead(露重连入口)。迟到的 body
// 由 attemptStale 检查点拦下,已建出但未落地的会话走孤儿清理,绝不落进
// store。setPaneSessionId 读回确认后立即撤表;历史恢复有自己的逐块超时。
// 30s 与 prewarmPendingTabs 的 perTabTimeoutMs 对齐。
const D1_ATTEMPT_TIMEOUT_MS = 30_000;
let d1AttemptTimeoutMs = D1_ATTEMPT_TIMEOUT_MS;

// 可见 pane 的看门狗连续超时容忍次数。单次超时区分不了「机器睡眠把在途
// 尝试整体冻结」与「真挂死」—— 2026-10-02 实例(app-2026-10-02.jsonl
// 01:08:28):整页 reload 后全部 pane 并发 D1,睡眠 ~12 分钟,唤醒瞬间
// 5 个 pane 的看门狗同毫秒触发;4 个隐藏 pane released 后全部自愈,唯一
// 可见 pane 被旧逻辑一击翻 dead,「dead stays dead」持久化后重启显示
// 「已断开」。连续 N 次才翻 dead:睡眠场景补踢一轮即恢复(bail / 成功
// 会打断计数),真挂死场景 N×30s 后仍落到既有重连入口。
const D1_TIMEOUT_GIVE_UP_STREAK = 3;

/** Test-only: 覆写 / 恢复 D1 看门狗超时(传 null 恢复默认)。 @internal */
export function __setD1AttemptTimeoutForTests(ms: number | null): void {
  d1AttemptTimeoutMs = ms ?? D1_ATTEMPT_TIMEOUT_MS;
}

// D1-6D(2026-11-11):D1 链上「不可信异步等待」的有界预算。
//
// 真机缺陷:后台 WKWebView(窗口不在前台 / 被遮挡 / 机器睡眠)不派发
// requestAnimationFrame,document.fonts.ready 也可能永不 settle ——
// D1 裸 await 时整条 attempt 永久 pending:30s 看门狗只释放本轮占位,
// 永远不会产生 PTY(真机证据:新 tab 可见但 session 未注册,app_log 记
// `d1-timeout released-visible`)。窗口激活不是可靠解法。
//
// 下面三个预算各自给一个等待封顶,超时走**既有**的安全回退,不绕过
// Seatbelt / session 注册 / 授权 / 隐私闸,也不把失败伪装成成功:
//   - fonts:超时 → 继续(字体只影响测量精度;mount-fit effect 在
//     fonts.ready 真正落定后会再 fit 一次,尺寸自愈);
//   - frames:超时 → 标记「尺寸不可信」→ 不 fit,走安全尺寸回退;
//   - history:静态历史准备的**可用性由顺序决定,不由超时决定** —— 在
//     调用 createShellSession **之前**记录 prepare 是否已落定:落定 =
//     Rust 侧快照已经拍好且早于新会话输出 → lease 可用(静态回放照旧);
//     没落定 = 快照可能晚于新会话输出 → 一律 abandon/discard,走
//     history-degraded。**不为等它阻塞 PTY**(round 2,review N1)。
// 正常前台路径(等待都在预算内 settle)的行为逐字不变。
export interface D1WaitBounds {
  fontsMs: number;
  framesMs: number;
}
const D1_WAIT_BOUNDS_DEFAULT: D1WaitBounds = {
  fontsMs: 1_500,
  framesMs: 3_000,
};
let d1WaitBounds: D1WaitBounds = { ...D1_WAIT_BOUNDS_DEFAULT };

/** Test-only: 覆写 / 恢复 D1 不可信等待的预算(传 null 恢复默认)。 @internal */
export function __setD1WaitBoundsForTests(
  bounds: Partial<D1WaitBounds> | null,
): void {
  d1WaitBounds = bounds
    ? { ...D1_WAIT_BOUNDS_DEFAULT, ...bounds }
    : { ...D1_WAIT_BOUNDS_DEFAULT };
}

// 诊断日志前缀。import.meta.env.DEV 把 prod 构建剥掉。
const DBG = import.meta.env.DEV
  ? (msg: string, ...rest: unknown[]) =>
      console.log(`[YH-TERM] ${msg}`, ...rest)
  : () => {};

// Round-126 (2026-07-18): cursor-not-visible diagnostic. v1.1.7 /
// round-116 / round-120 都没彻底关闭"个别 tab 没 cursor"的间歇性 bug
// —— jsdom 不能验证真实 canvas paint + Chromium/WKWebView
// dispatchEvent 行为,真机复现路径只能是 dev build + [YH-CURSOR] 日志。
//
// 假设 4 个独立失败模式(逐一查):
//   H1: CSS gate —— `.xterm-rows` 没 `xterm-focus` class →
//       `.xterm:not(.focus) .xterm-cursor { display: none }` 命中,cursor 不显示。
//   H2: canvas gate —— xterm.js 内部 `isCursorInitialized=false` →
//       `_showCursor()` 没跑过,cursor 元素从未被 paint。probe: cursor
//       元素存在但 `transform: none` / `opacity: 0` / 不存在。
//   H3: DEC 25 off —— xterm `isCursorHidden=true`。probe: cursorEl
//       computed `visibility: hidden` (CSS 不直接对应 DEC 25,但是 proxy)。
//   H4: cursor 在 viewport 外 —— `buffer.active.cursorX/Y` 越界。probe:
//       `bufCursor` 跟 viewport 大小比。
//
// 6 个 checkpoint:
//   A) term.open 后 —— baseline("xterm 存在但没发生任何事")
//   B) safeFocusOverlay 后 —— "focus 拿到了吗?"
//   C) onOverlayFocus —— "overlay 真的 focus 了,class 同步了吗?"
//   D) onOverlayBlur —— "blur 时 class 清掉了吗?"
//   E) term.onCursorMove 首次 fire —— "xterm 至少渲染过 cursor 一次"
//   F) term.write 首次调用 —— "xterm 收到第一字节,buffer active"
// 每个 checkpoint 调用一次 snapshot。热路径用 useRef dedupe,只 log
// 第一次(避免 60Hz 刷新刷屏)。
// round-139 diagnostics: module-level monotonic counter for the
// writeToPty input-diag log (see writeToPty). Module scope so all
// Terminal instances/tabs share one sequence — cross-tab ordering
// stays meaningful in the app log.
let inputDiagSeq = 0;

function snapshotCursor(
  stage: string,
  term: { element?: unknown; buffer?: { active?: unknown } } | null | undefined,
  overlay: HTMLTextAreaElement | null | undefined,
  extra?: Record<string, unknown>,
): void {  // Round-126 v2 (2026-07-18, after user feedback): dev-only WebView
  // output is invisible to production `.dmg` users. The original v1
  // gate (`if (!import.meta.env.DEV) return;`) left release builds
  // with zero diagnostic surface for the next cursor bug recurrence.
  // Now we write to a persistent cross-session JSONL file at
  // `~/.kaya/logs/app-YYYY-MM-DD.jsonl` via the `appendAppLog` Tauri
  // command (see `crates/kaya-core/src/app_log/io.rs` +
  // `app_log_tauri.rs`). Fire-and-forget — the Rust side dispatches
  // fs I/O to `tokio::task::spawn_blocking` so the IPC main thread
  // doesn't block. The .catch silently swallows rejections (disk
  // full / permission denied) so a log failure can never break the
  // boot path or the focus class sync.
  const root = term?.element as HTMLElement | null | undefined;
  const rowsEl = root?.querySelector<HTMLElement>(".xterm-rows");
  const cursorEl = root?.querySelector<HTMLElement>(".xterm-cursor");
  const cursorStyle = cursorEl ? window.getComputedStyle(cursorEl) : null;
  let bufCursor: { x: number; y: number } | null = null;
  try {
    const active = term?.buffer?.active as
      | { cursorX?: number; cursorY?: number }
      | undefined;
    if (active && typeof active.cursorX === "number") {
      bufCursor = { x: active.cursorX, y: active.cursorY ?? -1 };
    }
  } catch {
    /* buffer may be uninitialized in jsdom */
  }
  const ae = document.activeElement as HTMLElement | null;
  const payload = {
    stage,
    activeClass: ae?.className ?? null,
    activeIsOverlay: ae === overlay,
    rowsHasFocus: rowsEl?.classList.contains("xterm-focus") ?? null,
    rootHasFocus: root?.classList.contains("focus") ?? null,
    cursorElExists: !!cursorEl,
    cursorTransform: cursorStyle?.transform ?? null,
    cursorOpacity: cursorStyle?.opacity ?? null,
    cursorVisibility: cursorStyle?.visibility ?? null,
    bufCursor,
    ...extra,
  };
  // Also keep dev WebView output so `npm run tauri:dev` continues to
  // surface the snapshot in the dev console (no behavior change for
  // dev users). Release builds drop this branch entirely. The
  // `guard-rail-allow: dev-only-cursor-snapshot` marker opts the
  // call below out of `rebrand-guardrails.test.ts::Terminal.tsx has
  // no raw output outside DBG wrapper` — see that test for context.
  if (import.meta.env.DEV) {
    console.log(`[YH-CURSOR] ${stage}`, payload); // guard-rail-allow: dev-only-cursor-snapshot
  }
  // Persistent log — fires in BOTH dev and prod. Round-126 v2 fix:
  // release `.dmg` users need this to exist on disk for the next
  // cursor bug recurrence to be diagnosable.
  void appendAppLog("cursor", "info", payload).catch(() => {
    /* swallow — log failure must never block the boot path */
  });
}

// round-126 review F-4 (2026-07-20): diagnostics must NEVER block PTY
// rendering or input. EVERY snapshotCursor call site is wrapped in
// this — a throwing probe (DOM access on a detached node, future
// un-defended additions inside snapshotCursor) is swallowed instead
// of skipping the `term.write(data)` that follows checkpoint F on the
// writer data path, or escaping the B/C/D focus listeners. The only
// thing worse than a missing diagnostic is a diagnostic that blacks
// out a tab. Locked by Terminal.test.tsx (F-4 / C-2 tests).
function safeDiag(fn: () => void): void {
  try {
    fn();
  } catch {
    /* diagnostics must never block PTY render / input */
  }
}

// Round-97 (2026-07-09): single source of truth for the panel-
// container selector. Pre-round-97 the same 7-class selector was
// duplicated verbatim at two sites (safeFocusOverlay around
// line 254 + the focusin handler's panel-container skip branch
// around line 1630). The round-96 fix that added
// [data-testid='confirm-dialog'] + [role='alertdialog'] had to
// remember both sites — easy to miss when adding future panels
// (search palette, command palette, sub-modal). Constants
// centralize the contract.
const PANEL_CONTAINER_SELECTOR = [
  ".composer",
  ".chat",
  ".chat-root",
  ".settings",
  '[data-app-surface="workspace"]:focus',
  '[data-app-surface="settings"]',
  '[data-app-surface="tool"]',
  ".toast",
  "[data-testid='confirm-dialog']",
  "[role='dialog']",
  "[role='alertdialog']",
].join(", ");

/**
 * Round-65 export:把 source 鼠标事件的 button/buttons/detail 安全提取出来。
 *
 * v8 之前把这些 `?? 0` / `"x" in e ? e.x : 0` 分支算 uncovered,即使
 * 真实 MouseEvent 总是带这些属性(因为 forwardMouseEvent 接收的是
 * MouseEvent | WheelEvent)。把 fallback 提取出来单测能:
 *   - 把"unreachable in jsdom"的 dead branch 变成"testable pure function"
 *   - 锁住 invariant:button/buttons 缺失时 fallback 0(避免 synthetic event
 *     漏字段导致 e.button = NaN 这种 NaN 透传 bug)
 */
export function safeReadMouseProperty(
  source: Partial<MouseEvent> | null | undefined,
  prop: "button" | "buttons" | "detail",
): number {
  if (!source) return 0;
  if (prop === "detail") {
    return source.detail ?? 0;
  }
  if (prop === "button") {
    return "button" in source ? (source.button as number) : 0;
  }
  return "buttons" in source ? (source.buttons as number) : 0;
}

/**
 * Round-65 export:把 xterm selection 长度安全提取。
 *
 * 真实 `term.getSelection()` 永远返回 string,但 cast 时可能 null/undefined;
 * 把 `text?.length ?? 0` 提取出来单测能覆盖 ?? fallback 分支。
 */
export function safeSelectionLength(text: string | null | undefined): number {
  return text?.length ?? 0;
}

/**
 * Round-65 export:统一判断 xterm 是否处于"有选区可复制/剪切"状态。
 *
 * 把 `term && term.hasSelection()` 这种 short-circuit AND 拆成 pure function,
 * 让 v8 能追踪两个 branch:
 *   - term 是 null/undefined(没初始化或被销毁)
 *   - term 没有选区(hasSelection() = false)
 * 否则 live 路径永远两个 true,else branch 不可达。
 */
export function hasXtermSelection(
  term: { hasSelection?: () => boolean } | null | undefined,
): boolean {
  if (!term || typeof term.hasSelection !== "function") return false;
  return term.hasSelection();
}

function terminalModalOpen(input: Element): boolean {
  return input.closest("[inert]") !== null ||
    document.querySelector(".modal-mask, .confirm-dialog-overlay, dialog[open]") !== null;
}

// 与 PaneWriteDomain 的 USER_QUEUE_MAX_BYTES 同步。预检整次粘贴，避免
// 明知超出 FIFO 预算仍发出开头，后续拒绝还会使终端进入输入隔离。
const PASTE_QUEUE_BYTES = 256 * 1024;

/**
 * overlay 绕过 xterm 的 paste()，自行按当前 DEC 2004 模式编码。
 * 仅开启时给整段正文加一对标记，供 shell / TUI 折叠多行粘贴。
 * SSH 等密码提示会把多余的标记当作密码正文。
 */
export function buildPasteWrites(text: string, bracketed: boolean): {
  writes: string[];
  bytes: number;
} {
  // Rust 的单次 write_to_shell 上限是 64 KiB，短文本预留一对标记的余量。
  const MAX_PASTE_BYTES = 60 * 1024;
  const PASTE_BEGIN = "\x1b[200~";
  const PASTE_END = "\x1b[201~";
  const allBytes = new TextEncoder().encode(text);
  const framing = bracketed ? PASTE_BEGIN.length + PASTE_END.length : 0;
  if (allBytes.length + framing > PASTE_QUEUE_BYTES) {
    return { writes: [], bytes: allBytes.length };
  }
  if (allBytes.length <= MAX_PASTE_BYTES) {
    return { writes: [bracketed ? PASTE_BEGIN + text + PASTE_END : text], bytes: allBytes.length };
  }

  const writes: string[] = bracketed ? [PASTE_BEGIN] : [];
  // 分块不是独立文件，块首的 U+FEFF 也属于正文，不能当作 BOM 丢弃。
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  let start = 0;
  while (start < allBytes.length) {
    let end = Math.min(start + MAX_PASTE_BYTES, allBytes.length);
    // 下块首字节若是 UTF-8 续字节，回退到整个字符的起点。
    while (end < allBytes.length && (allBytes[end]! & 0xc0) === 0x80) {
      end--;
    }
    writes.push(decoder.decode(allBytes.subarray(start, end)));
    start = end;
  }
  if (bracketed) writes.push(PASTE_END);
  return { writes, bytes: allBytes.length };
}

/**
 * Round-65 export:从 xterm 取 .xterm-screen 元素,带多层 null 守卫。
 *
 * 提取出来覆盖 `if (!term) / if (!root) / if (!screenEl)` 三个守卫的
 * false 分支 —— live 路径上 term 和 root 总是有值(false 分支 unreachable),
 * v8 报 missing-if-branch。把这些守卫挪进 pure function 单元测。
 */
export function safeGetXtermScreen(
  term: { element?: unknown } | null | undefined,
): HTMLElement | null {
  if (!term) return null;
  const root = term.element as HTMLElement | undefined | null;
  if (!root) return null;
  const screen = root.querySelector?.(".xterm-screen") as HTMLElement | null;
  return screen ?? null;
}

/**
 * Round-65 export:resize PTY to current xterm cols/rows (or skip if no term)。
 * 提取出来覆盖 `if (term)` 的 false 分支(live 路径 term 总是存在,
 * 但 termRef.current = null 的边缘 case 在 unmount 期间会触发)。
 */
export function maybeResizeShell(
  term: { cols?: number; rows?: number } | null | undefined,
  sessionId: string,
  resizeFn: (sid: string, cols: number, rows: number) => Promise<unknown>,
): void {
  if (!term) return;
  resizeFn(sessionId, term.cols ?? 0, term.rows ?? 0).catch(() => {});
}

/**
 * Round-65 export:把 MutationObserver 挂到 body(SSR / pre-paint 时 body 不可用)。
 *
 * jsdom 永远有 document.body,所以 live 测试覆盖不到 else 分支。
 * 拆出来让单测 mock body 为 null 验证 early-return 路径。
 */
export function observeBodyChildList(
  body: ParentNode | null | undefined,
  mo: MutationObserver,
): boolean {
  if (!body) return false;
  mo.observe(body, { childList: true, subtree: false });
  return true;
}

/**
 * 审查修复 Task 5(性能):OSC 0/2 title 更新的 no-op 去重。
 *
 * xterm 对相同 title 也会 fire onTitleChange(zsh preexec/precmd 每条命令
 * ≥2 次 OSC),无条件 setTerminalTabs 会产生新 tabs 数组引用 → 全终端树
 * 重渲 + zustand persist 全量跑。参照 store.ts setPaneCwdById 的 no-op
 * 守卫:title 与 hasForeground 都和现状一致时返回 null,调用方直接
 * return,不动 store。pane 不存在也返回 null。
 * 抽出纯函数便于单测(同上方 safeGetXtermScreen 的提取模式)。
 *
 * v31 / Task 4: 按 paneId 寻址(title/hasForeground 已下沉到 pane)。
 *
 * 2026-09-06(飞书渠道标题泄露修复):入 store 前经 sanitizeTerminalTitle
 * 清洗(剥控制字符/OSC 残渣、折叠空白、60 字符上限)——coding agent 会把
 * 会话摘要写进标题,脏标题经 paneLabel → host 回合文本会原样进 LLM
 * 上下文并镜像到 IM。清洗后的等值判定也参与 no-op 去重(脏 raw 清洗后
 * 与现状一致 → 返回 null)。
 */
export function oscTitleTabsUpdate(
  tabs: TerminalTab[],
  paneId: string,
  rawTitle: string,
): TerminalTab[] | null {
  // 清洗(2026-09-06):trim 之外再剥控制字符/OSC 残渣、折叠连续空白、
  // 60 字符截断 —— 详见 text.ts::sanitizeTerminalTitle 头注释。
  // Empty title falls back to "shell" so the tab strip never shows blank
  // labels.
  const cleaned = sanitizeTerminalTitle(rawTitle);
  const finalTitle = cleaned.length > 0 ? cleaned : "shell";
  const hasFg = detectForegroundProcess(finalTitle);
  const current = findPaneById(tabs, paneId)?.pane;
  if (!current) return null;
  if (current.title === finalTitle && current.hasForeground === hasFg) {
    return null;
  }
  return tabs.map((t) =>
    t.panes[paneId]
      ? {
          ...t,
          panes: {
            ...t.panes,
            [paneId]: { ...t.panes[paneId]!, title: finalTitle, hasForeground: hasFg },
          },
        }
      : t,
  );
}

// 审查修复 Task 5(性能):React.memo 包住 Terminal —— pane prop
// 在所有 setTerminalTabs 路径里都是"未变的 pane 保持原引用"(map 只替换
// 目标 pane),所以默认浅比较即可阻断"pane A 的 title/cwd 更新连带重渲
// pane B/C/D"。组件内部的 store 订阅(fontSize / isThisTabActive /
// shellAlive 等)不受 memo 影响,行为不变;focus/resize 等副作用全部走
// effect/ref,memo 只拦截父级无效重渲,不拦截订阅更新。
//
// v31 / Task 4: props 从 { tab } 换成 { tabId, pane } —— 一个 tab 内
// 可挂多个 pane(分屏),每个 <Terminal> 只服务自己的 pane;tab 级信息
// (是否 active tab)由 tabId + store 订阅得出。
export const Terminal = memo(function Terminal({
  tabId,
  pane,
}: {
  /** v31: the tab this pane belongs to (for active-tab checks). */
  tabId?: string;
  /** v31: the terminal pane to display (owns the PTY session). */
  pane?: TerminalPane;
}) {
  // v22: Terminal no longer reads sessionId/shellAlive from the store directly.
  // It receives the active tab's sessionId via the tab store subscription in the parent.
  // The shell:output routing is handled by installShellOutputRouter (App.tsx boot).
  // 重连入口:dead pane 内就地渲染重连按钮(2026-10-11 v3.0.9 起;
  // 此前只在 Settings「立即重连」,用户对着卡死 tab 没有可见出口),
  // Settings 入口保留;TabStrip 仍只渲染 per-pane dead badge。
  const { t } = useTranslation("terminal");
  const launchPhase = useAgentLaunchPhase(pane?.id);
  const containerRef = useRef<HTMLDivElement>(null);
  // 2026-10-12:xterm 的实际挂载点(.terminal-body 内无 padding 的
  // 包裹层)。FitAddon.proposeDimensions 量的是 xterm 元素**父级**的
  // computed height(border-box,含父级 padding)却只减 xterm 元素
  // 自己的 padding —— 直接挂在带 6px/8px 垂直 padding 的
  // .terminal-body 上时可用高度被高估 14px,rows 多算一行,末行被
  // overflow:hidden 裁掉大半(「tab 最底部只显示一半」实报;回归:
  // tests/e2e/terminal-fit-viewport.spec.ts)。
  const fitContainerRef = useRef<HTMLDivElement>(null);
  const overlayRef = useRef<HTMLTextAreaElement>(null);
  const termRef = useRef<XTerm | null>(null);
  const xtermRegistrationRef = useRef<{
    term: XTerm | null;
    cleanup: XtermRegistrationCleanup;
  } | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const resizeCoordinatorRef = useRef<ReturnType<typeof createTerminalResizeCoordinator> | null>(null);
  // T5 (mem-leak): webgl renderer 生命周期状态。kind 状态机:
  //   active     —— 持有 WebglAddon(在役);
  //   recycled   —— 被隐藏预算/grace 回收(dispose 过),重新可见时
  //                  经既有激活路径重建 + 全量 refresh;
  //   dom-fallback —— loadAddon 失败或 context-loss 的终态(既有语义,
  //                  永留 DOM renderer,不走回收重建);
  //   null       —— 尚未尝试(E2E 强制 DOM 等)。
  const webglStateRef = useRef<
    | { kind: "active"; addon: WebglAddon }
    | { kind: "recycled" }
    | { kind: "dom-fallback" }
    | null
  >(null);
  // 重新可见时的重建入口,由 mount effect 填入(需要 mount 闭包里的
  // term / fit / activateWebgl)。
  const reattachWebglRef = useRef<(() => void) | null>(null);
  // Round-100 (2026-07-09): doCreateRef holds the D1 closure so a
  // separate status-change effect can invoke it on reconnect (when
  // status flips to "pending"). See the long comment on the D1
  // effect below for the full rationale.
  const doCreateRef = useRef<(() => Promise<void>) | null>(null);
  const [historyState, setHistoryState] = useState<"loading" | "ready" | "degraded">("ready");
  const [hasHistory, setHasHistory] = useState(false);
  const setLastActivePane = useStore((s) => s.setLastActivePane);
  // v22: buffer-clear on reconnect 不再订阅全局 shellAlive —— 2026-08-20
  // review(C2)改为按本 pane 的 sessionId 前后对比判定会话替换,见下方
  // wipe effect 注释。
  // round-98 (review): subscribe to fontSize so inactive tabs refit
  // when the user changes font size from a different tab. Pre-review
  // the store was the source of truth but had no listener to push the
  // value back into inactive xterms.
  const fontSize = useStore((s) => s.fontSize);
  // round-112 (2026-07-12): subscribe to activeTabId-vs-this-tab so the
  // D1 trigger effect below can retry when an INACTIVE OLD tab becomes
  // active. pre-round-112 the trigger effect's deps were `[pane?.status]`
  // only, which left inactive tabs (restored from localStorage, container
  // `display:none` at boot → D1 bails → stuck "pending" forever) without
  // a retry path. We compare activeTabId to `tabId` so a single
  // boolean drives the dep array (no need to subscribe to the whole
  // activeTabId string).
  const isThisTabActive = useStore(
    (s) => s.terminal.activeTabId === tabId,
  );
  // v31 / Task 7: 同 tab 内多个 pane 各有自己的 <Terminal>,round-116
  // 的 isThisTabActive 守卫在多 pane 下不够 —— 同 tab 所有 pane 的
  // Terminal 都判定「本 tab active」,于是非 active pane 的
  // safeFocusOverlay / refocus 会从 active pane 的 overlay 抢焦
  // (round-120 把 terminal-overlay 排除出 TEXTAREA 守卫后,「另一个
  // overlay」一律可抢;那个前提是「另一个 overlay = 别的 tab 的、已
  // 隐藏」,多 pane 下同 tab 另一个 pane 的 overlay 是**合法焦点
  // 目标**:用户点击 / ⌘⌥方向键导航的结果)。补 pane 维度:只有本
  // pane 是 tab 的 activePaneId 时,程序化抢焦路径才生效。
  const isThisPaneActive = useStore((s) => {
    const tab = s.terminal.tabs.find((t) => t.id === tabId);
    return tab !== undefined && tab.activePaneId === pane?.id;
  });
  // T5 (mem-leak): 渲染可见性 = 本 tab active 且终端容器未被 chat-focused
  // 隐藏(App.tsx 对 pane-terminal 置 hidden)。isThisPaneActive 是焦点
  // 不是可见性 —— split 下非 active pane 仍可见,renderer 永不回收。
  const viewMode = useStore((s) => s.viewMode);

  // 合并同一帧的测量，不在测量时重排 xterm。只有协调器提交时才改变格数。
  const fitTimerRef = useRef<number | null>(null);
  const cancelPendingFit = useCallback(() => {
    if (fitTimerRef.current !== null) cancelAnimationFrame(fitTimerRef.current);
    fitTimerRef.current = null;
  }, []);
  const scheduleFit = useCallback(() => {
    if (fitTimerRef.current !== null) return;
    fitTimerRef.current = window.requestAnimationFrame(() => {
      fitTimerRef.current = null;
      if (containerRef.current?.closest("[hidden]")) return;
      const fit = fitRef.current;
      if (!fit) return;
      try {
        const measured = fit.proposeDimensions();
        const size = measured && normalizeTerminalSize(measured);
        if (!size) return;
        if (containerRef.current && containerRef.current.clientWidth > 0) {
          recordFittedPtySize(tabId ?? "", size.cols, size.rows);
        }
        resizeCoordinatorRef.current?.request(size);
      } catch { /* 不完整布局等待下一次 RO / 激活 */ }
    });
  }, [tabId]);

  // —— 写 PTY 助手 ——
  // v22: pane?.sessionId replaces store.shell.sessionId. shellAlive check removed
  // (router handles EOF → dead; reconnect handled via onReconnect prop).
  //
  // opts.scroll(默认 true):写用户输入前把 viewport 滚到底部 —— 等价
  // xterm.js 的 scrollOnUserInput(默认开)与 iTerm2 的「敲键回最新」。
  // kaya 用自研 overlay + encodeKey 替代了 xterm 输入管道,xterm 内部
  // keydown/triggerDataEvent 里的 scrollOnUserInput 逻辑永远不再执行,
  // 必须在这里补回(2026-09-05 用户报告:ps aux 后上滚一点再敲命令,
  // viewport 停在 scrollback 不回底部)。唯一例外是 round-140 的
  // term.onData 应答回路(DECRPM/DA 等终端自动应答,非用户输入),
  // 显式传 scroll:false,避免应用在用户翻看 scrollback 时抢视图。
  const writeToPty = useCallback((data: string, opts?: {
    scroll?: boolean;
    intent?: TerminalInputIntent;
    source?: "direct_ui" | "xterm_reply" | "unknown";
    onError?: () => void;
  }) => {
    if (!data) return;
    const sid = pane?.sessionId;
    if (!sid) return;
    if (opts?.scroll !== false) termRef.current?.scrollToBottom();
    // input-diag 记录 WebView 发起写入的顺序，按序号与 input-settled 对照。
    // 诊断不阻塞输入。app_log 在 trusted-read 根下，击键和粘贴正文均不得写入。
    let diagSeq: number | undefined;
    if (import.meta.env.DEV) {
      inputDiagSeq += 1;
      diagSeq = inputDiagSeq;
      void appendAppLog("input-diag", "info", {
        seq: diagSeq,
        tMs: Math.round(performance.now()),
        chars: data.length,
      }).catch(() => {});
    }
    setLastActivePane("terminal");
    // 2026-10-11(v3.0.9):写入失败不再静默吞掉 —— 按 pane 节流落
    // warn 级 app_log(实现与隐私契约见 writeFailureLog.ts)。
    // 2026-10-30(review I2):「写域被占」这一类失败额外给**可见**提示
    // —— 这一拍按键没送达,而终端里字符只有 PTY 回显才出现,静默丢弃
    // 会让用户看到「敲了键完全没反应」(与终端卡死无法区分)。
    // 2026-11-17(review C1):**结算成功**才记 `input-settled`(DEV-only,
    // metadata only)—— `input-diag` 在调用 writeToShell 之前就落了,
    // 只证明「走到发送路径」,不能当写完成证据(验收工具依赖这一点)。
    // 同一 busy code 覆盖两种恢复路径,文案按 wire 的可选 `quarantine`
    // 位选(可直接重试 / 必须独立 Ctrl+C / 旧端保守)。
    const source = opts?.source ?? "direct_ui";
    let delivery: Promise<void>;
    switch (source) {
      case "direct_ui":
        delivery = writeTerminalInput(sid, data, opts?.intent);
        break;
      case "xterm_reply":
        delivery = writeTerminalReply(sid, data);
        break;
      case "unknown":
        delivery = writeToShell(sid, data);
        break;
    }
    void delivery
      .then(() => noteWriteToShellSettled(pane.id, data.length, source, diagSeq))
      .catch((e) => {
        opts?.onError?.();
        noteWriteToShellFailure(pane.id, data.length, e);
        if (!isWriteDomainBusy(e)) return;
        const retry = writeDomainBusyRecovery(e) === "retry";
        if (source === "xterm_reply" && retry) return;
        // 干净拒绝只证明本票没写，不能告诉用户整次粘贴都没送达。
        const chunkedPaste = typeof opts?.intent === "object" && opts.intent.pasteChunk;
        notifyWriteDomainBusy(t(chunkedPaste && retry ? "writeDomainBusy" : writeDomainBusyMessageKey(e)));
      });
  }, [pane?.sessionId, pane?.id, t]);

  // round-140: 最新 writeToPty 的 ref,供 mount effect(依赖只有
  // pane?.id)里的 term.onData 订阅使用 —— sessionId 变化(reconnect)
  // 时 mount effect 不重跑,直接闭包引用会拿到过期 sid。
  const writeToPtyRef = useRef(writeToPty);
  useEffect(() => {
    writeToPtyRef.current = writeToPty;
  }, [writeToPty]);

  // —— 安全的 overlay.focus() ——
  // 跟 refocus effect 一样的 guard:焦点在 form input / button /
  // contenteditable / panel 容器时不抢,避免破坏 Settings 输入等 UX。
  // Panel-container selector is PANEL_CONTAINER_SELECTOR (module
  // scope) — single source of truth shared with focusin handler.
  //
  // Round-116 (2026-07-13): multi-tab boot focus race guard. 第一个
  // <Terminal> mount 的 RAF 抢到焦点后,后续 Terminal 的
  // safeFocusOverlay 看到 activeElement 是 TEXTAREA 直接 return,
  // 但**第一个**抢到的往往不是 active tab —— user reorder tab
  // 顺序后 active tab 可能不是 tabs[0]。如果 inactive tab 抢到焦点,
  // active tab 的 overlay 永远拿不到 focus event → onOverlayFocus
  // (line 682) 不跑 → .xterm-rows 没 xterm-focus class → cursor
  // 不可见(输入走 writeToShell 通路独立,所以"能输入、能执行")。
  //
  // 修:inactive tab 在 safeFocusOverlay 入口直接 return。hidden
  // (display:none) tab 即便抢到焦点也看不到 cursor,不需要参与 race。
  // 让 active tab 一定赢。
  //
  // Round-120 (2026-07-16, code review Finding #6): the original
  // comment claimed "single chokepoint guard covers all 5 callsites"
  // — but the refocus effect (line 2484 + 2508) calls `overlay.focus()`
  // DIRECTLY in its xterm-helper-textarea and terminal-overlay branches,
  // BYPASSING safeFocusOverlay entirely. Those bypasses are intentional
  // (safeFocusOverlay's form-element guard would refuse the steal —
  // "can't grab from a textarea" — but we DO want to grab from
  // terminal-overlay or from a textarea that xterm.js stole). The
  // invariant is actually: safeFocusOverlay is the COOPERATIVE focus
  // path (respects panels + non-terminal textareas + form elements);
  // the refocus effect is the DEFENSIVE path (yanks focus back from
  // xterm-helper-textarea or another tab's overlay). The 5 callsites
  // listed above all go through the cooperative path.
  //
  // Round-120 (2026-07-16, code review Finding #2): the original guard
  // said "any TEXTAREA" → would refuse to steal focus from another
  // tab's overlay (`tag === "TEXTAREA" && ae !== overlay` is true
  // for any terminal-overlay except this one). But the refocus effect
  // (line 2506-2510) explicitly steals from another tab's overlay via
  // `if (ae.classList.contains("terminal-overlay")) overlay.focus()`.
  // The two paths disagreed. The fix: exclude `.terminal-overlay` from
  // the TEXTAREA form-element check, matching refocus behavior. Now
  // safeFocusOverlay can grab focus from any other tab's overlay (which
  // is now hidden if the user just clicked this tab), giving this tab's
  // sessionId doFit / shellAlive effect / refocus fallback a coherent
  // focus-grab path.
  // round-126 review C-2 (2026-07-20): B/C/D focus diagnostics are
  // gated on actual composite focus-state FLIPS. `overlay.focus()` in
  // safeFocusOverlay is a no-op when the overlay is already focused,
  // yet checkpoint B used to write a line per call (5 mount-stage
  // effects × every Cmd+Tab back to the window). Key = overlay-focused
  // bit + rows xterm-focus class bit; unchanged-state writes are
  // skipped. Mismatch states (the anomaly these probes exist to catch:
  // activeElement says focused but rows lacks the class) get DISTINCT
  // keys, so they still log. Wrapped in safeDiag (review F-4).
  const lastFocusDiagKey = useRef<string | null>(null);
  const focusDiag = (
    stage: string,
    term: { element?: unknown; buffer?: { active?: unknown } } | null | undefined,
    overlay: HTMLTextAreaElement | null | undefined,
    extra?: Record<string, unknown>,
  ): void => {
    safeDiag(() => {
      const root =
        (term as { element?: HTMLElement | null } | null | undefined)
          ?.element ?? null;
      const rowsFocused =
        root?.querySelector(".xterm-rows")?.classList.contains("xterm-focus") ??
        false;
      const overlayFocused = !!overlay && document.activeElement === overlay;
      const key = `${overlayFocused ? 1 : 0}${rowsFocused ? 1 : 0}`;
      if (key === lastFocusDiagKey.current) return;
      lastFocusDiagKey.current = key;
      snapshotCursor(stage, term, overlay, extra);
    });
  };

  const safeFocusOverlay = useCallback(() => {
    // Round-116:multi-tab boot focus race guard — inactive tabs short-circuit
    if (!isThisTabActive) return;
    // v31 / Task 7:pane 维度 —— 同 tab 非 active pane 不得程序化抢焦。
    // activePaneId 的 focus 由三条用户路径负责:点击(overlay
    // onMouseDown 同步 focus)、⌘⌥方向键(App.tsx rAF focus)、切 tab
    // (terminalTabs.selectTab rAF focus)。
    if (!isThisPaneActive) return;
    const overlay = overlayRef.current;
    if (!overlay || overlay.closest("[inert]")) return;
    const ae = document.activeElement as HTMLElement | null;
    if (ae && ae !== overlay) {
      const tag = ae.tagName;
      // Round-120: another tab's overlay is a TEXTAREA but should be
      // stealable (refocus effect line 2506-2510 already does this).
      // Only treat it as a form element when it's NOT another
      // terminal-overlay.
      const isAnotherTerminalOverlay = ae.classList.contains("terminal-overlay");
      const inFormElement =
        !isAnotherTerminalOverlay &&
        (tag === "INPUT" ||
          tag === "TEXTAREA" ||
          tag === "SELECT" ||
          tag === "BUTTON" ||
          ae.isContentEditable);
      const inPanel = ae.closest(PANEL_CONTAINER_SELECTOR);
      if (inFormElement || inPanel) return;
    }
    overlay.focus();
    // Round-126 checkpoint B: safeFocusOverlay 调用完后 probe 一次。
    // 如果 activeIsOverlay=false → focus 被抢回走了(xterm.js 抢?
    // other tab overlay 抢?)。如果 rowsHasFocus=false → onOverlayFocus
    // 没 fire(re-entry 守卫吞了 / focus event 没派发)。每个 mount 阶段
    // 至少跑 5 次(mount RAF / shellAlive effect / tab.sessionId effect /
    // window focus effect / refocus fallback),通过 stage 字段区分。
    focusDiag("B:safeFocusOverlay", termRef.current, overlay, {
      caller: "safeFocusOverlay",
    });
  }, [isThisTabActive, isThisPaneActive]);

  // —— 初始化 xterm ——
  useEffect(() => {
    if (!containerRef.current) return;

    // round-98: read fontSize from the store at mount time so the
    // initial xterm options reflect the user's persisted preference
    // (Cmd+= / Cmd+- / Cmd+0 mutations land here on next reload).
    // Pre-round-98 this was hardcoded to 12.5, which meant a user
    // who set fontSize=18 saw their first tab render at 12.5, then
    // snap to 18 on the first Cmd+= press. The dynamic option below
    // removes the snap.
    const initialFontSize = useStore.getState().fontSize;

    const term = new XTerm({
      // xterm fontFamily chain(2026-07-01 重整为"系统默认优先" + 全平台 emoji 兜底):
      //   - ui-monospace 打头:CSS Fonts Level 4 系统关键字,macOS Big Sur+ 的
      //     WebKit/Safari 支持;**Chromium 从未实现 ui-* 关键字**(静默 fall
      //     through,无害但也不起作用),Firefox 92+ 支持
      //   - SFMono-Regular / "SF Mono" / Menlo:macOS 的兜底链(Tauri WKWebView
      //     下 SFMono-Regular 先命中)
      //   - "Cascadia Mono" / Consolas:Windows 等宽兜底(2026-08-24 Windows
      //     移植回到链上 —— 此前 Windows 上前 5 项全缺,ASCII 被 Segoe UI
      //     Emoji 截胡,字宽 ~0.95em,终端密度减半、box-drawing 错位)
      //   - "Apple Color Emoji":macOS emoji codepoint 兜底(没有它 emoji 画 tofu,
      //     45edb0d 修复的根因)
      //   - "Segoe UI Emoji" / "Noto Color Emoji":把 emoji 兜底扩展到 Windows /
      //     Linux / ChromeOS,系统没装时浏览器静默 fall through,无回归。
      //     注意 emoji 字体必须排在平台等宽字体之后:Segoe UI Emoji 含 basic
      //     Latin 字形,排到前面会抢走 ASCII(上面 2026-08-24 事故)。
      //   - monospace:浏览器关键字最后兜底,任何系统都有
      // (历史:曾含 "JetBrains Mono" / "Monaco" / "Apple Symbols"
      // —— 前两者 fallthrough 噪音/老字体,"Apple Symbols" 会让 box-drawing /
      // symbol 字符 cell 宽度漂移,正是用户报告的"看着奇怪"的元凶之一,已删。)
      // 注意:tests/e2e/helpers/charWidth.ts 持有本链的字面量拷贝(e2e
      // cols 探针复刻 xterm CharSizeService 测量口径用;.xterm 元素上
      // 没有此字体,无法页面内反查)—— 改本链必须同步那边。
      fontFamily:
        'ui-monospace, SFMono-Regular, "SF Mono", Menlo, "Cascadia Mono", Consolas, "Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", monospace',
      fontSize: initialFontSize,
      lineHeight: 1.25,
      cursorBlink: true,
      // v1.1.7: bar(竖线)—> block(竖块)。细竖线在编辑器语境(grep 输出 /
      // 长命令 / vim normal mode)上太瘦,跟旁边的 "|"" pipe 字符 / 字符
      // 边界混淆,辨识度太低;iTerm2 / WezTerm / VSCode 默认都是 block。
      // 颜色保留 #f8b400 暖黄(theme.cursor 已设),cursorAccent 深背景
      // 保证字符在黄块底里仍然可读。
      cursorStyle: "block",
      theme: {
        background: "#0b0d10",
        foreground: "#e6e9ee",
        cursor: "#f8b400",
        // v1.1.7 review fix:cursorAccent 不能等于 background —— block cursor
        // 覆盖字符时,xterm.js 用 cursorAccent 渲染 cell 内 glyph。如果 cursorAccent
        // 跟 background 同色(#0b0d10),字符"消失"。改用 theme.black(#1a1f25)
        // 一个深色但比 background 略亮的色,yellow block 上 dark char 高对比可读。
        // iTerm2 默认 block cursor 行为一致。
        cursorAccent: "#1a1f25",
        selectionBackground: "rgba(248, 180, 0, 0.35)",
        black: "#1a1f25",
        red: "#ff5d5d",
        green: "#2ecc71",
        yellow: "#f8b400",
        blue: "#5eb1ff",
        magenta: "#c792ea",
        cyan: "#82d4ff",
        white: "#e6e9ee",
        brightBlack: "#6b7480",
        brightRed: "#ff8585",
        brightGreen: "#5fd99c",
        brightYellow: "#ffc824",
        brightBlue: "#85c4ff",
        brightMagenta: "#d8b4f0",
        brightCyan: "#a8e1ff",
        brightWhite: "#ffffff",
      },
      allowProposedApi: true,
      scrollback: 5000,
      // round-136 note (2026-08-09, xterm 6.1.0-beta): 上游把 DECSET 12
      // 改成 quirks 门控 —— 默认忽略应用发的 `?12l/?12h`, 不再回写
      // options.cursorBlink(保护用户闪烁偏好)。kaya 需要 vim/tmux 的
      // blink-off 生效 + replay reset 的 `?12h` 恢复闪烁(round-136 锁),
      // 显式开启该 quirk 以保持与 6.0.0 语义一致。
      quirks: { allowSetCursorBlink: true },
      // round-144 (2026-08-05): `2J`(ED 2)默认只清可视区、内容不进
      // scrollback —— 应用输出中的 ED2 清屏可能影响用户在
      // viewport 里的输出(kimi code 场景实测:resize 后 viewport 的
      // 44 行输出永久消失)。开启后 `2J` 在 normal buffer 把被清行
      // 滚进 scrollback(与真终端 `clear` 一致:清屏但内容可回滚);
      // alt buffer 无 scrollback, 滚出去的内容被丢弃, 视觉与旧行为
      // 基本等价(review round-2 注:若 TUI 设了 DECSTBM 滚动区, 滚动
      // 区上方的行既不进 scrollback 也不被清 —— 残留 stale cells;
      // 配对 SIGWINCH 重绘会覆盖, 且 vim/htop/kimi 等不设滚动区, 无
      // 实害)。配合 terminalTabs 的 ED 3 剥离, 用户滚动历史在 TUI
      // resize 重绘后仍然完整。
      scrollOnEraseInDisplay: true,
      // round-141 (2026-08-03): convertEol 必须 false —— "光标左右乱跳"
      // 的真根因。true 时 xterm 把裸 \n 当 \r\n 解析(等效 LNM 模式),
      // Reasonix 这类 raw-mode TUI 的微帧用裸 \n\n 下移**保列**恢复光标,
      // 被踢到 col 0 → 每个微帧帧尾光标停在 (0,47) → 帧间 paint 就是
      // 左右乱跳;"思丢失/2638 重叠"同因。A/B 实证:同一 PTY log 重放,
      // convertEol:false 78/79 帧尾 (3,47),true 66/79 帧尾 (0,47)。
      // 安全依据:zsh 等普通输出经 PTY termios ONLCR 已是 \r\n;kaya
      // 自己的 term.write 只发转义序列、paste 走 PTY 不经 xterm。
      // 此值是 2026-06-10 MVP 提交从 xterm demo 抄来的,无业务依赖。
      convertEol: false,
      // round-102 (2026-07-09) TRIED to enable cursor-line reflow on
      // resize via `reflowCursorLine: true`. User-reported image #13
      // (2026-07-11) showed residual misalignment: `??` placeholder
      // chars, ghost `█` block cursor at top, broken Claude Code
      // input-border reflow. Root cause: xterm.js 6.0's cursor-line
      // reflow is **broken by upstream design** — see xterm.js issue
      // #5295 "Cursor is incorrectly positioned on reflow of cursor
      // line" (shipped in 6.0.0, PR #5234/#5522, "by design"). The
      // maintainer's note: cursor position is NOT updated after the
      // line wraps — only a doc comment was added. Result: enables
      // reflow but leaves stale cursor state, producing the
      // placeholder artifacts seen in image #13.
      //
      // Reverted to upstream default (false) — we DO NOT opt in.
      // Cell reflow on non-cursor rows still happens (BufferReflow
      // since xterm 3.11.0 / PR #1864) — that's the well-tested path.
      // Cursor-line + font-size reflow stays "shells usually handle
      // themselves" by upstream design. Claude Code / htop etc. are
      // responsible for their own prompt-line reflow.
      //
      // alt buffer (full-screen vim, less, htop) intentionally doesn't
      // reflow either way (issue #622 still open since 2017).
      // reflowCursorLine: true,  // round-102 attempt — reverted round-104
      // Round-69 (2026-07-05):tmux 内 mouse-drag 选区修复。
      //
      // 根因:tmux 启用 `set -g mouse on` 后 PTY 走 DECSET 1000/1002
      // (mouse tracking),xterm.js 的 SelectionService.handleMouseDown
      // 看到 mouse-mode flag 开启后,把 mousedown 直接转义序列喂给
      // PTY,根本不进 native selection 路径。结果是用户在 tmux 内
      // plain drag 完全选不到文本,Cmd+C 复制空白。
      //
      // macOptionClickForcesSelection: true 是 xterm.js 6.0.0 唯一
      // 提供的官方修复路径(注意:xterm.js 公开 API 里**没有**
      // mouseEventsRequireAlt —— deep-research 那条 finding 在
      // xterm.js 6.0.0 不成立,types / runtime 都没有)。
      //
      // macOS 行为:
      //   - 默认(无 modifier)→ tmux 接收 mouse events(pane 操作)
      //   - Alt/Opt + drag → xterm native selection 强胜出
      //
      // xterm.js docstring: "Whether holding a modifier key will
      // force normal selection behavior, regardless of whether the
      // terminal is in mouse events mode. For example, this allows
      // you to use xterm.js' regular selection inside tmux with
      // mouse mode enabled."
      //
      // 跟 iTerm2 / VSCode `terminal.integrated.macOptionClickForcesSelection`
      // 行为一致 —— 用户从这些工具迁过来不需要重新学 UX。
      //
      // 这条 option 是 tmux 场景的修复开关,不删 —— 删除后 tmux 内
      // 选区立即失效(Terminal.test.tsx::xterm options 含
      // macOptionClickForcesSelection: true 锁住这条 invariant)。
      macOptionClickForcesSelection: true,
      // 2026-10-04(security D1):OSC-8 / 链接点击收进 openExternalUrl
      // (scheme 白名单 http/https/mailto/tel + 系统默认浏览器打开)。
      // xterm 默认 handler 走 window.open —— WKWebView 下行为不受控
      // (可能在 webview 内导航);终端输出(含命令 / LLM 输出)里的
      // 链接一律按不可信内容处理,与 chat 消息链接同一道闸。
      linkHandler: {
        activate: (_event, text) => {
          void openExternalUrl(text);
        },
      },
    });

    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(fitContainerRef.current ?? containerRef.current);
    // 弹窗打开时 window 捕获监听会放行按键。只跳过 helper 的键盘编码，
    // 不阻止事件冒泡给弹窗，也不影响 onData 的自动协议应答。
    term.attachCustomKeyEventHandler(() => !!term.textarea && !terminalModalOpen(term.textarea));

    // round-139: WebGL renderer — 修 "光标左右闪烁" 的主修复。
    //
    // xterm.js 6.0.0 的**默认渲染器是 DomRenderer**(每个 cell 一个
    // DOM 元素,逐帧 DOM 突变)。Reasonix / kimi-code 这类 12fps+
    // 全屏重绘 TUI 在 DOM renderer 下每帧触发大量 layout/paint,
    // WKWebView 里一帧要十几 ms,paint 频繁落在 TUI 帧中间的瞬态
    // (光标在状态行 col 6 等位置),用户看到"光标左右闪烁"。
    // iTerm2 / WezTerm / Ghostty 全是 GPU 渲染,所以同一程序在它们
    // 里面不闪。Wave Terminal 在 xterm.js 上踩过同一个坑
    // (waveterm#2787:DOM renderer 下 TUI 动画撕裂)。
    //
    // WebGL renderer 把整个 viewport 画到一张 GPU 纹理上,每帧一次
    // draw call,跟 iTerm2 同量级。@xterm/addon-webgl 0.19.0 是与
    // xterm 6.0.0 同一天发布的配套版本(2025-12-22;现为
    // 0.20.0-beta.297, round-143 升级)。
    //
    // 降级路径:WebGL 不可用(jsdom 测试、远程桌面、GPU 被禁)时
    // loadAddon 抛错 → 留在 DomRenderer,功能不变只是慢;context
    // loss 时 dispose,xterm 自动回落到 DomRenderer。
    // 注:必须在 term.open() 之后 load(addon 要求 terminal 已 open)。
    // E2E 例外:Playwright shim 置 `__YH_FORCE_DOM_RENDERER__` ——
    // WebGL 下 `.xterm-rows` 不产 DOM 行(canvas 绘制),读 DOM 文本
    // 快照的 spec 全拿不到内容,且 canvas 字符测量宽度与 DOM 不同
    // (pty-cols 的 CHAR_WIDTH_PX=7.5 期望整体偏移)。E2E 验 wiring,
    // 渲染器差异留真机 WKWebView。
    const forceDomRenderer =
      (window as unknown as Record<string, unknown>).__YH_FORCE_DOM_RENDERER__ === true;
    // round-143: webgl 终端注册到共享 atlas 维护模块(tab 可见 / 30 分钟
    // 兜底清扫 + 溢出冻结降级,见 webglAtlasMaintenance.ts 头注释)。
    let unregisterAtlasMaintenance: (() => void) | null = null;
    // round-139 diagnostics:DEV cursor-paint 订阅句柄。
    // 声明必须早于下面 activateWebgl 的**定义**:它的 context-loss 闭包会
    // 读它(回落 DOM renderer 时同步 dispose),否则只能依赖
    // 「activateWebgl 更晚被调用」来避免 TDZ。recycleWebgl(预算/grace
    // 回收)不读它 —— 那条路径之后仍会 reattach,诊断订阅要保留。
    let cursorPaintDisposable: { dispose: () => void } | null = null;
    // T5 (mem-leak): renderer 生命周期。所有权链 —— Terminal 拥有 addon
    // 实例、atlas 维护注册与 context-loss 监听;隐藏预算 / grace 计时 /
    // LRU 由 webglRendererLifecycle 模块持有,回收决定由它经
    // disposeRenderer 回调驱动(先注销维护注册 → cancel grace → 公开
    // WebglAddon.dispose(),xterm 回落 DOM renderer)。不用私有 addon/GL
    // API,不用 WEBGL_lose_context;xterm / PTY / parser 输出消费不变。
    const recycleWebgl = (reason: string): void => {
      const st = webglStateRef.current;
      if (!st || st.kind !== "active") return;
      webglStateRef.current = { kind: "recycled" };
      unregisterAtlasMaintenance?.();
      unregisterAtlasMaintenance = null;
      try {
        st.addon.dispose();
      } catch {
        /* 已 dispose 的 addon 忽略(同 webglAtlasMaintenance freeze 路径) */
      }
      void appendAppLog("renderer", "info", {
        renderer: "webgl-recycled",
        reason,
        pane: pane?.id?.slice(0, 8),
      }).catch(() => {});
    };
    const activateWebgl = (): boolean => {
      try {
        const webglAddon = new WebglAddon();
        webglAddon.onContextLoss(() => {
          // 只响应当前在役实例:回收/重建后迟到的回调不得 double-dispose
          // 或 recreate。context loss 是既有终态语义(dispose → 永留 DOM),
          // 不走预算回收的重建路径。
          if (
            webglStateRef.current?.kind !== "active" ||
            webglStateRef.current.addon !== webglAddon
          ) {
            return;
          }
          const st = webglStateRef.current;
          webglStateRef.current = { kind: "dom-fallback" };
          unregisterAtlasMaintenance?.();
          unregisterAtlasMaintenance = null;
          try {
            st.addon.dispose();
          } catch {
            /* 同 recycleWebgl */
          }
          if (pane?.id) detachRenderer(pane.id);
          // 2026-11-15:DEV cursor-paint 诊断只解释 WebGL 渲染帧;回落 DOM
          // renderer 是终态(不走重建),继续记录 DOM paint 只是噪音。
          // 同步 dispose 并置空,保持「至多一个订阅」。
          cursorPaintDisposable?.dispose();
          cursorPaintDisposable = null;
          void appendAppLog("renderer", "warn", { renderer: "webgl-context-lost→dom" }).catch(() => {});
        });
        term.loadAddon(webglAddon);
        unregisterAtlasMaintenance = registerWebglTerminal(term, webglAddon);
        webglStateRef.current = { kind: "active", addon: webglAddon };
        // round-139 diagnostics: flicker 排查需要知道真机上到底跑的是
        // 哪个渲染器(loadAddon 抛错会静默回落 DOM)。写 app log,
        // release 也可见。
        void appendAppLog("renderer", "info", { renderer: "webgl" }).catch(() => {});
        return true;
      } catch (e) {
        void appendAppLog("renderer", "warn", {
          renderer: "dom-fallback",
          error: String(e),
        }).catch(() => {});
        if (import.meta.env.DEV) {
          console.warn("[YH-TERM] WebGL renderer unavailable, staying on DOM renderer", e);
        }
        return false;
      }
    };
    // 重新可见时的重建入口(visibility effect 调用):只有「被预算/grace
    // 回收」的状态才重建,走与首次激活完全相同的路径,然后用当前 buffer
    // 全量 refresh —— 不重放、不 reset xterm、不动 PTY/selection/模式。
    // 重建失败保留 DOM fallback + 既有错误日志,并移出预算注册表(等同
    // 首挂失败的 DOM 终端)。
    reattachWebglRef.current = () => {
      if (webglStateRef.current?.kind !== "recycled") return;
      webglStateRef.current = null;
      if (activateWebgl()) {
        try {
          term.refresh(0, term.rows - 1);
        } catch {
          /* 帧内 dispose,忽略 */
        }
      } else if (pane?.id) {
        detachRenderer(pane.id);
      }
    };
    if (forceDomRenderer) {
      void appendAppLog("renderer", "info", { renderer: "dom-forced-e2e" }).catch(() => {});
    } else if (activateWebgl()) {
      // round-139 diagnostics (dev-only): record the cursor state that
      // each PAINT actually presents (onRender = after a real render).
      // "光标左右闪烁" 的直接证据:如果 paint 稳定落在输入框光标位置,
      // 日志里是一条静止线;如果 paint 落在 TUI 帧中间态,日志会看到
      // 输入框位置 ↔ 瞬态位置(col 6 状态行 / hidden=true)来回交替。
      // 只在状态变化时写,交替频率即闪烁频率。订阅属于 xterm 而非 addon,
      // 只在首次激活成功时注册;recycle/show 不得重复注册。
      if (import.meta.env.DEV) {
        let lastPaintKey = "";
        try {
          cursorPaintDisposable = term.onRender(() => {
            try {
              const buf = term.buffer.active;
              const core = (
                term as unknown as { _core?: { coreService?: { isCursorHidden?: boolean; decPrivateModes?: { synchronizedOutput?: boolean } } } }
              )._core?.coreService;
              const hidden = core?.isCursorHidden;
              const sync = core?.decPrivateModes?.synchronizedOutput;
              const key = `${buf.cursorX},${buf.cursorY},${hidden},${sync}`;
              if (key !== lastPaintKey) {
                lastPaintKey = key;
                void appendAppLog("cursor-paint", "debug", {
                  tabId: pane?.id?.slice(0, 8),
                  x: buf.cursorX,
                  y: buf.cursorY,
                  hidden,
                  sync,
                  tMs: Math.round(performance.now()),
                }).catch(() => {});
              }
            } catch {
              /* probe must never break rendering */
            }
          });
        } catch {
          /* 订阅本身也只是诊断,不得改变 renderer 激活结果 */
        }
      }
      // 注册到隐藏 renderer 预算:隐藏 pane 的 renderer 保留
      // RECYCLE_GRACE_MS,任意时刻隐藏热 renderer ≤ 预算,超出按
      // 最近可见 LRU 立即回收;grace 到期回收(见
      // webglRendererLifecycle.ts 头注释)。
      if (pane?.id) {
        attachRenderer(pane.id, {
          // 2026-11-15:回收原因由生命周期模块精确告知(grace 到期 /
          // 预算驱逐),只进零内容诊断日志,不再共用 "hidden-budget"。
          disposeRenderer: (reason) => recycleWebgl(reason),
        });
      }
    }

    // Round-126 checkpoint A: baseline 状态 —— xterm 已 open,buffer
    // 已建,但没写任何字节,也没 focus。此时 cursorElExists 应是 false
    // (cursor 元素首次出现要在 term.onCursorMove fire 后)。
    safeDiag(() => snapshotCursor("A:term.open", term, overlayRef.current));

    // —— 关键:xterm 的 textarea 仍然存在(OS 快捷键 / a11y 需要),
    // 但我们让 overlay 接管键盘输入,xterm 的 textarea 不接事件 —
    // pointer-events: none 让 mouse 透传到 canvas(选区 / 滚轮),
    // tabIndex: -1 让 Tab 焦点链跳过它,不让它抢焦点。
    // xterm.js 6.0 typings 已经导出 `readonly textarea: HTMLTextAreaElement | undefined`。
    const xtermTextarea = term.textarea;
    if (xtermTextarea) {
      xtermTextarea.style.pointerEvents = "none";
      xtermTextarea.tabIndex = -1;
      xtermTextarea.setAttribute("aria-hidden", "true");
    }

    // —— 关键:focus 类管理 ——
    // xterm 6.0.0 的 cursor blink 状态由 render service 的
    // `_renderService.handleFocus()` / `handleBlur()` 翻转,后者在
    // `.xterm-rows` 元素上 add/remove `xterm-focus` class(见
    // xterm.mjs `handleFocus(){this._rowContainer.classList.add(ki)}`,
    // ki === "xterm-focus")。**不是** `.xterm` 根上的 `.focus` 类
    // —— 那个只决定 `outline: none`,对 cursor 闪烁毫无影响。
    //
    // 我们 focus 的是 overlay 不是 xterm 的 hidden textarea,xterm 的
    // `_handleTextAreaFocus` 不会 fire,render service 收不到
    // handleFocus,cursor 永远保持"blur 状态"不闪烁。所以必须在
    // overlay focus/blur 时手动同步 `xterm-focus` class 到
    // `.xterm-rows` 元素,模拟 xterm 内部该有的状态翻转。
    //
    // 旧实现(只同步 `.focus` 到 `.xterm` 根)的 bug:切 tab 后
    // focus 转移到新 overlay,xterm 不知道,cursor 不可见,要鼠标
    // 点一下才出来(round-91 用户报告)。
    const xtermElement = term.element as HTMLElement | undefined;
    if (xtermElement) {
      const xtermRoot = xtermElement.classList.contains("xterm")
        ? xtermElement
        : xtermElement.querySelector(".xterm");
      if (xtermRoot) {
        // `.xterm-rows` 是 xterm 6.0.0 内部 row 容器,光标 canvas
        // 由它包着。`querySelector` 找不到时 xtermRows 是 undefined,
        // 下面 `?.classList.add` silent no-op(不影响键盘输入,只丢
        // 一次 cursor 闪烁同步)。跟 line 359 用 querySelector 找
        // `.xterm` 根保持风格一致。
        const xtermRows = xtermRoot.querySelector<HTMLElement>(
          ".xterm-rows",
        );
        const overlayEl = overlayRef.current;
        // 旧 `.focus` 类保留 —— xterm 公开 API 文档 / 部分外部
        // 脚本可能读它(无副作用,只决定 outline)。
        //
        // Round-92 follow-up(2026-07-08):xterm 6.0.0 的 render
        // service 在 RenderLayer 内部 hold 着当前 focus 状态
        // (isCursorInViewport / 闪烁定时器等),只在自己的
        // `handleFocus()` 被调用时才刷新光标。**只 toggle class
        // 不会触发 render**。需要手动派 focus 事件给 xterm 的
        // hidden textarea,触发它内部的 `_handleTextAreaFocus` →
        // `this._onFocus.fire` → render service `handleFocus`。
        //
        // Round-92 follow-up bug fix(2026-07-08 user 实测):user
        // 截图证实"光标显示但按键不工作"。根因是 dispatch
        // FocusEvent 之后,某些浏览器 (Chromium / WKWebView) 会
        // 实际把焦点移动到那个 focusable element —— 焦点从
        // overlay 跑到 xterm 的 textarea。xterm textarea 是
        // hidden(tabIndex=-1 + pointer-events:none),不接我们的
        // overlay keydown handler,按键失效。修:dispatch 完 focus
        // 立刻 .focus() 把焦点抢回 overlay。这跟 xterm.js 抢
        // 焦点的语义一致 —— 我们的 overlay 跟 xterm 的 textarea
        // 都在抢同一个 focus 池,只能有一方拿。
        //
        // Round-120 (2026-07-16, code review Finding #4): re-entry
        // guard. In quirk browsers, `dispatchEvent` moves focus to
        // xtermTextarea (sync); `overlayEl.focus()` moves it back,
        // firing focus on overlayEl → onOverlayFocus re-runs → loop.
        // jsdom reproduces the infinite recursion (locked-in at
        // Terminal.boot-race.test.tsx:134's `if (inFocusSpy) return`
        // guard). Production has no equivalent guard — depends on
        // Chromium's built-in focus-loop dedupe (which may or may not
        // apply). The closure-local flag breaks re-entry while the
        // synchronous focus path is still on the stack. Async focus
        // events (which DO fire in quirk browsers) are blocked too as
        // long as the flag is checked at the top of the listener.
        // Trade-off: legitimate focus changes (overlay → body → overlay)
        // are not affected because the listener runs once per actual
        // focus event and the flag is cleared in `finally`.
        let focusInFlight = false;
        const onOverlayFocus = () => {
          if (focusInFlight || overlayEl?.closest("[inert]")) return;
          focusInFlight = true;
          try {
            xtermRoot.classList.add("focus");
            // 触发 xterm 内部 focus handler,让 render service 真正
            // 重画光标(闪烁 + isCursorInitialized=true)。然后立刻
            // 把焦点抢回 overlay,保证 IME keydown 仍由 overlay 接。
            xtermTextarea?.dispatchEvent(new FocusEvent("focus"));
            xtermRows?.classList.add("xterm-focus");
            overlayEl?.focus();
            // Round-126 checkpoint C: overlay 拿到 focus 后,class
            // 应该都加上。如果 rowsHasFocus=false → onOverlayFocus
            // 没跑 / focusInFlight 反复 reentry 吞了 / 浏览器没 fire
            // focus 事件(Chromium quirk?)。如果 cursorElExists=false
            // → xterm 还没 paint cursor(H2)。
            focusDiag("C:onOverlayFocus", term, overlayEl ?? null);
          } finally {
            focusInFlight = false;
          }
        };
        const onOverlayBlur = () => {
          if (focusInFlight) return;
          focusInFlight = true;
          try {
            xtermRoot.classList.remove("focus");
            xtermTextarea?.dispatchEvent(new FocusEvent("blur"));
            xtermRows?.classList.remove("xterm-focus");
            // Round-126 checkpoint D: overlay blur 后,class 应该清掉。
            // 如果 rowsHasFocus=true 在这里 → blur 没真的发生或者
            // onOverlayFocus re-entry 干扰。
            focusDiag("D:onOverlayBlur", term, overlayEl ?? null);
          } finally {
            focusInFlight = false;
          }
        };
        overlayEl?.addEventListener("focus", onOverlayFocus);
        overlayEl?.addEventListener("blur", onOverlayBlur);
        // 初始 .focus 状态:RAF 内 overlay.focus() 会触发 focus 事件,
        // 上面 onOverlayFocus 自动加 class。这里不手动检查
        // document.activeElement(那是在 RAF 之前跑的,跟实际 focus
        // 状态不一致),直接走 focus 事件路径更可靠。
        // cleanup 在 component unmount 时跑
        (term as unknown as { __overlayFocusCleanup?: () => void }).__overlayFocusCleanup = () => {
          overlayEl?.removeEventListener("focus", onOverlayFocus);
          overlayEl?.removeEventListener("blur", onOverlayBlur);
          xtermRoot.classList.remove("focus");
          xtermRows?.classList.remove("xterm-focus");
        };
      }
    }

    termRef.current = term;
    fitRef.current = fit;
    const resizeCoordinator = createTerminalResizeCoordinator({
      apply: (size) => {
        if (term.cols !== size.cols || term.rows !== size.rows) term.resize(size.cols, size.rows);
      },
      send: (sid, size) => resizeShell(sid, size.cols, size.rows),
      canCommit: () => !containerRef.current?.closest("[hidden]"),
      onDiagnostic: (event) => {
        void appendAppLog("terminal-resize", event.action === "failed" || event.action === "exhausted" ? "warn" : "debug", {
          paneId: pane?.id, ...event,
        }).catch(() => {});
      },
    });
    resizeCoordinator.bindSession(pane?.sessionId ?? null);
    resizeCoordinatorRef.current = resizeCoordinator;


    // e2e/debug: 暴露每 pane 的 xterm 实例,供 spec 读 rows/ydisp/scrollable
    // 内部状态诊断滚动问题。DEV-only,与 main.tsx 的 __zustandStore__ 同模式。
    if (import.meta.env.DEV) {
      const w = window as unknown as {
        __YH_XTERMS__?: Map<string, XTerm>;
      };
      if (!w.__YH_XTERMS__) w.__YH_XTERMS__ = new Map();
      if (pane?.id) w.__YH_XTERMS__.set(pane.id, term);
    }

    // Round-126 checkpoint E: 注册 onCursorMove,首次 fire 时记一行。
    // onCursorMove 由 xterm 内部的 render service 触发,fire 说明 xterm
    // 至少调用了一次 `_showCursor()`(也意味着 `isCursorInitialized=true`)。
    // 如果用户报"没 cursor"而日志里没有这条 → xterm 从未 paint cursor,
    // 锁定 H2(canvas gate)。
    let firstCursorMoveLogged = false;
    const cursorMoveDisposable = (term as unknown as {
      onCursorMove?: (cb: () => void) => { dispose: () => void };
    }).onCursorMove?.(() => {
      if (firstCursorMoveLogged) return;
      firstCursorMoveLogged = true;
      safeDiag(() =>
        snapshotCursor("E:first onCursorMove", term, overlayRef.current, {
          firstMove: true,
        }),
      );
    });

    // ─── OSC 0/2 title capture (v22, spec §OSC 0/2 title capture) ───
    // zsh hooks (preexec / precmd) print OSC 0/2 escape sequences; xterm.js
    // fires `term.onTitleChange` whenever the title changes. We use this
    // signal to:
    //   1. Update tab.title (shown in TabStrip)
    //   2. Update tab.hasForeground — true ONLY for known foreground
    //      processes (vim, less, python REPL, tmux, ssh, etc.). The
    //      default zsh prompt titles (`zsh`, `user@host`, `~/path`)
    //      must NOT be flagged as foreground — round-90c regression:
    //      macOS default zsh sets title to `user@host` (via RPS1 `%n@%m`)
    //      and the previous `finalTitle !== "zsh"` heuristic incorrectly
    //      treated every fresh tab as having a foreground process,
    //      causing the close-confirm dialog to always show the
    //      "running process" wording even on idle shells.
    //
    // Empty title falls back to "shell" so the tab strip never shows blank
    // labels. The OS-level foreground signal is purely additive — it
    // doesn't replace a future "rename tab" feature.
    const titleDisposable = (term as unknown as {
      onTitleChange?: (cb: (title: string) => void) => { dispose: () => void };
    }).onTitleChange?.((title: string) => {
      const paneId = pane?.id;
      if (!paneId) return;
      const state = useStore.getState();
      // 审查修复 Task 5(性能):no-op 去重 —— title/hasForeground 都没变
      // 时 oscTitleTabsUpdate 返回 null,这里直接 return,不产生新 tabs
      // 数组引用(全终端树重渲 + persist 全量跑就此省掉)。
      const nextTabs = oscTitleTabsUpdate(state.terminal.tabs, paneId, title);
      if (!nextTabs) return;
      state.setTerminalTabs(nextTabs);
    });

    // ─── round-140: term.onData → writeToPty(终端应答回路)───
    // xterm.js 自己产生的字节 —— DECRPM 模式查询应答(`\x1b[?2026;2$y`)、
    // DA/kitty keyboard 应答、鼠标上报(1002/1006)等 —— 全部经
    // triggerDataEvent → onData 发出。kaya 的用户输入走自研 overlay →
    // writeToPty,历史上从没订阅 onData,这些应答全部丢进虚空(本文件
    // refocus 块的注释也记过这个洞:"triggerDataEvent 但我们没订阅
    // onData → 字节丢")。
    //
    // 实测后果(2026-08-03,"光标左右闪烁"根因):reasonix 启动时发
    // `\x1b[?2026$p` 询问终端是否支持同步输出(DECRQM mode 2026),
    // xterm 6.0 原生支持(mode + DECRPM 应答都有),但应答到不了 PTY
    // → reasonix 回退非同步渲染,spinner 帧把 cursor-visible 瞬态摊在
    // 16~33ms 的真实时间上,任何 60fps 渲染器都会 paint 到。iTerm2 会
    // 应答 DECRPM,所以同一程序在 iTerm2 里不闪。pty 直录实验验证:
    // 补回 `\x1b[?2026;2$y` 应答后 reasonix 立刻改用 `\x1b[?2026h/l`
    // 帧包裹,xterm 6.0 的 syncOutputHandler 会把帧内行缓冲到帧尾再
    // paint,闪烁消除。
    //
    // 不会和 overlay 输入路径重复:一个键事件只派发给当时持有焦点的
    // 那一个元素(overlay 或 xterm textarea),两条路径互斥;落在
    // xterm textarea 上的按键(被抢焦瞬间)经此订阅送达,顺带修了
    // "Enter/Delete 偶尔要按两次"的字节丢失。
    // xterm 回退键入、粘贴和鼠标输入会先同步发 onUserInput。只有这一
    // 正信号才能确认直接交互；缺少采样钩子时按未知来源处理。
    const coreService = (term as unknown as { _core?: { coreService?: {
      onUserInput?: (callback: () => void) => { dispose: () => void };
    } } })._core?.coreService;
    let userData = false;
    const userInputDisposable = coreService?.onUserInput?.(() => { userData = true; });
    const onDataDisposable = term.onData((data) => {
      const source = userData ? "direct_ui" : userInputDisposable ? "xterm_reply" : "unknown";
      userData = false;
      writeToPtyRef.current(data, { scroll: false, source });
    });

    requestAnimationFrame(() => {
      try {
        // 隐藏 pane 不 fit(2026-09-11,见 scheduleFit 同因守卫),否则本地
        // 屏幕被改成 ~2 列;可见时由 ResizeObserver→scheduleFit 正确 fit。
        if (!containerRef.current?.closest("[hidden]")) scheduleFit();
        // 把焦点让给 overlay(它才是真正的输入接收者)
        safeFocusOverlay();
      } catch {
        /* container 还没准备好,忽略 */
      }
    });

    return () => {
      // 先跑 overlay focus/blur 的 cleanup,移除 .focus class
      const t = term as unknown as { __overlayFocusCleanup?: () => void };
      t.__overlayFocusCleanup?.();
      // v22: dispose onTitleChange listener (added at mount above)
      titleDisposable?.dispose();
      // Round-126: dispose onCursorMove listener
      cursorMoveDisposable?.dispose();
      // round-140: dispose onData 应答回路
      userInputDisposable?.dispose();
      onDataDisposable.dispose();
      cancelPendingFit();
      resizeCoordinator.dispose();
      if (resizeCoordinatorRef.current === resizeCoordinator) resizeCoordinatorRef.current = null;
      // creation cleanup 先于 registration cleanup:dispose 前只标记本 term
      // 仍拥有的注册,使挂起 flush 走 buffer fallback;旧 Terminal 不标记新实例。
      const registration = xtermRegistrationRef.current;
      if (registration?.term === term) registration.cleanup.markDisposed();
      // 内存修复(2026-09-19):mount 时登记的 DEV-only 诊断 Map 条目随
      // unmount 摘除 —— 此前只 set 不 delete,term.dispose() 后死 xterm
      // 实例被 __YH_XTERMS__ 永久持有,开关 tab 一次泄漏一个。
      if (import.meta.env.DEV) {
        const w = window as unknown as {
          __YH_XTERMS__?: Map<string, XTerm>;
        };
        if (pane?.id && w.__YH_XTERMS__?.get(pane.id) === term) {
          w.__YH_XTERMS__.delete(pane.id);
        }
      }
      // T5 (mem-leak): 先摘出隐藏预算注册表(取消挂起 grace —— 迟到的
      // disposeRenderer 不得再驱动本实例),清掉重建入口,再注销 atlas
      // 维护。预算/registry 所有权随 unmount 恰好摘除一次。
      if (pane?.id) detachRenderer(pane.id);
      reattachWebglRef.current = null;
      webglStateRef.current = null;
      // round-143: 注销 atlas 维护(term.dispose 后 sweep 会抛,虽然
      // 模块里有 try/catch 兜底,但没必要留着死条目)。
      unregisterAtlasMaintenance?.();
      cursorPaintDisposable?.dispose();
      cursorPaintDisposable = null;
      term.dispose();
      termRef.current = null;
      fitRef.current = null;
    };
  }, [cancelPendingFit, pane?.id]);

  // 会话绑定独立于焦点；迟到的旧 IPC 由协调器 generation 丢弃。
  useEffect(() => {
    resizeCoordinatorRef.current?.bindSession(pane?.sessionId ?? null);
    if (pane?.sessionId) scheduleFit();
  }, [pane?.sessionId, scheduleFit]);

  // —— round-143: tab 变为可见时清扫共享 WebGL texture atlas ——
  //
  // xtermjs/xterm.js#6038:多 tab 共享一张 atlas,page merge 的失效信号
  // 是 consume-once —— 后台 tab 错过通知,切回来时拿着过期纹理页坐标
  // 画出乱码(buffer 完好,选中/强制重绘即恢复)。切 tab 是用户发现
  // 乱码的第一个时刻,也是重绘本来就要发生的时刻,在这里对**所有**
  // 终端做 clearTextureAtlas + refresh(#6014:只清当前 tab 会把乱码
  // 扩散到其他 tab)。代价是一次 glyph 重光栅化,用户基本无感;
  // 30 分钟兜底 interval 在 webglAtlasMaintenance 模块内。
  // 上游修复(#6042/#6043/#6055)已在 0.20.0-beta,v1.2.4 起升级到
  // 0.20.0-beta.297 + 6.1.0-beta.300,此 effect 与 webglAtlasMaintenance
  // 模块暂留作灰度兜底;0.20.0 stable 发布、灰度稳定后一并删除。
  useEffect(() => {
    // 审查修复 Task 5(性能):tab-visible 触发改走 200ms trailing 防抖
    // 入口(scheduleSharedAtlasSweep),快速连切 tab 合并成一次全量清扫。
    if (!isThisTabActive) return;
    scheduleSharedAtlasSweep("tab-visible");
    // 2026-09-13:WKWebView 会回收隐藏 tab 的 canvas/WebGL backing store,
    // 而 xterm 的 IntersectionObserver unpause 只在「隐藏期间有输出」
    // (_needsFullRefresh)时才全量重绘 —— 输出静默间隙切回时屏幕保持
    // 空白,直到用户滚动才触发 paint(buffer 一直完好)。激活后下一帧
    // 无条件全量 refresh 一次:若 IO 回调尚未落地(_isPaused 仍 true),
    // refreshRows 只是补置 _needsFullRefresh,unpause 时照样重绘;否则
    // 立即驱动 renderer 重画。renderer-only paint,不碰 buffer,成本低。
    const raf = window.requestAnimationFrame(() => {
      const term = termRef.current;
      if (!term) return;
      try {
        term.refresh(0, term.rows - 1);
      } catch {
        /* 帧内 dispose,忽略 */
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [isThisTabActive]);

  // —— T5 (mem-leak): 隐藏 renderer 预算与回收 ——
  //
  // 可见性 = isThisTabActive && viewMode !== "chat-focused"(TerminalPanelMulti
  // 的 per-tab hidden + App.tsx 的 chat-focused 容器 hidden 是唯一两个隐藏
  // 语义,都在这里兑现;不改变 mount-once/hidden 行为)。隐藏 pane 的
  // renderer 由 webglRendererLifecycle 按 10s grace + LRU 预算(2)回收;
  // 重新可见时 grace 内零成本取消,已回收的经既有激活路径重建 + 当前
  // buffer 全量 refresh。回收只 dispose webgl addon(xterm 回落 DOM
  // renderer)—— xterm 实例、PTY、parser 输出消费、selection/scrollback/
  // 模式全部不动,隐藏期间输出照旧写入 buffer。未激活 webgl 的 pane
  // (DOM fallback)不在注册表,通知是 no-op。
  const isThisPaneVisible = isThisTabActive && viewMode !== "chat-focused";
  useEffect(() => {
    const paneKey = pane?.id;
    if (!paneKey) return;
    if (isThisPaneVisible) {
      // 被回收过的先重建(reattachWebglRef 内部只对 recycled 状态生效),
      // 然后恢复注册表可见态。
      reattachWebglRef.current?.();
      notifyRendererVisible(paneKey);
    } else {
      notifyRendererHidden(paneKey);
    }
  }, [isThisPaneVisible, pane?.id]);

  // —— round-99/100: create the PTY with measured cols/rows + scrollback replay ——
  //
  // D1 (round-99): createTab stops calling createShellSession. New tabs
  // are added with `status: "pending" + sessionId=""` and this effect
  // takes over — measures the rendered pane and calls createShellSession
  // with the actual cols/rows (instead of the Rust fallback 120x40,
  // bumped to 200x50 in round-99).
  //
  // round-100 (2026-07-09): boot path also goes through D1 (v27 migrate
  // body flips `alive` → `pending` for persisted tabs; App.tsx::boot
  // no longer calls createShellSession). This closes the 200×50 fallback
  // window for BOOT — previously Claude Code reading
  // `process.stdout.columns` at startup got 200 cols before mount-fit
  // could resize, and the rendered-at-200 banner wrapped visibly when
  // the terminal resized to 185. User-reported 2026-07-09.
  //
  // Round-100 critical wiring: deps = [tab?.id, tab?.cwd] ONLY.
  // `tab.status` MUST NOT be a dep — setTabSessionId flips
  // pending → alive, which would re-fire this effect, run its
  // cleanup (cancelled = true), and abort the in-flight RAF /
  // readScrollbackChunk before they complete. Caught by the
  // scrollback-persistence.spec.ts "boot: read_scrollback_chunk is
  // invoked per persisted tab" test (round-100 lock — pre-fix the
  // read never happened). Status is checked once at effect entry
  // to skip already-alive tabs (e.g. reconnect-style refresh).
  //
  // Static history is prepared before PTY creation. After the new session lands,
  // bounded plain-text history writes first; early session live and pane-buffered
  // live then drain in FIFO order before later live output unlocks. If the writer
  // is not registered yet, a bounded deferred projection drains on registration.
  //
  // `cancelled` flag handles StrictMode double-mount / HMR.
  //
  // Round-100 (2026-07-09) critical wiring: TWO effects coordinate D1.
  //   1) doCreateRef effect (deps: [tab.id]) sets up the doCreate
  //      function in a ref. Doesn't auto-call it — only the trigger
  //      effect below does. Cleanup sets cancelled=true so in-flight
  //      D1 work bails (e.g. on component unmount / StrictMode
  //      double-mount / HMR).
  //   2) trigger effect (deps: [tab.status]) calls doCreateRef.current()
  //      whenever status flips to "pending". This is the FIX for the
  //      round-100 reconnect bug: reconnectShell flips status pending
  //      + clears sessionId; the trigger effect fires and starts a
  //      fresh D1 cycle (Terminal.tsx's createShellSession call sees
  //      the latest measured pane width). Without the trigger effect,
  //      reconnectShell's status flip would be a no-op for D1 (since
  //      the doCreateRef effect's deps don't include status, by design
  //      — see the comment in setTabSessionId's "Round-100 critical
  //      wiring" section).
  //
  // Round-120 (2026-07-16, code review Finding #1): the trigger effect's
  // deps include `isThisTabActive`, which flips every time the user
  // switches tabs. If the user switches AWAY from a pending tab and
  // BACK while D1 is still awaiting createShellSession (~50-300ms in
  // production), the trigger effect re-fires, calls doCreateRef.current()
  // again. The closure's `tab.status !== "pending"` check uses the
  // CAPTURED tab object (closure-captured at doCreateRef setup, since
  // deps=[tab.id] doesn't re-run when the tab object reference is
  // replaced). Status was "pending" at setup → check passes → doCreate
  // runs a SECOND time → markScrollbackBuffering + createShellSession
  // → **second PTY spawned for the same tab_id**. The inline comment
  // at the original line 1083-1086 called this check a "redundant
  // safety net" but it isn't — it's stale. The fix: closure-local
  // `inFlightD1` Promise dedupes concurrent callers. Second caller
  // gets the same in-flight Promise instead of starting a fresh D1.
  // Lock-in test: src/components/__tests__/Terminal.boot-path.test.tsx
  // "D1 trigger concurrent-call guard (Finding #1)" — slow IPC mock +
  // away/back race reproduces 3 IPCs pre-fix → 2 IPCs post-fix.
  useEffect(() => {
    if (!pane?.id) return;
    // v31: 本 Terminal 实例服务的 pane id(闭包内稳定 —— key={paneId}
    // 保证 pane 切换 = remount)。
    const paneId = pane.id;
    let cancelled = false;
    // Round-120: in-flight Promise dedupe for concurrent doCreate calls.
    // Closure-local (one instance per doCreateRef effect setup); cleared
    // when the in-flight D1 body finishes (success or failure).
    let inFlightD1: Promise<void> | null = null;
    let inFlightLandedSessionId: string | null = null;
    let reconnectDuringHandoff = false;
    // ── E11(2026-09-18):D1 静默 bail 的有界退避重试 ──────────────────
    // 缺陷背景:D1 在「条件未就绪」时(xterm 未挂载 / fit 抛异常 / 量到
    // 0 尺寸 / 隐藏且无代理尺寸)裸 return —— 不翻 dead、状态不变、
    // trigger effect 不重跑,pane 永久卡 pending(标题停 "shell"、终端
    // 区域空白,切走再切回也不恢复)。修复语义(自愈优先,翻 dead 兜底):
    //   - 可见但暂不就绪(xterm 未就绪 / fit 抛异常 / 0 尺寸):按
    //     d1RetryDelaysMs 退避重试;耗尽后翻 dead(露出既有重连入口)
    //     并写 app_log —— 不再有无声永久卡死。
    //   - 隐藏容器(chat-focused / 非 active tab)且无代理尺寸:不占
    //     定时器预算、绝不翻 dead(round-131 预热哲学:dead 是「用户
    //     看着它失败」的语义),恢复纯事件驱动 —— 激活(trigger effect
    //     的 isThisTabActive 依赖)或容器重新可见(ResizeObserver →
    //     doCreate 补踢,见下方 RO effect 的 E11 注释)时自然重试。
    let d1RetryTimer: ReturnType<typeof setTimeout> | null = null;
    let d1RetryAttempt = 0;
    let d1GatewayNotReadyAttempt = 0;
    // 连续看门狗超时计数(可见 pane):睡眠冻结与真挂死单次无法区分,
    // 连续 D1_TIMEOUT_GIVE_UP_STREAK 次才翻 dead。复位点:scheduleD1Retry
    // (bail = 本轮真实推进到了测量阶段,环境是活的)、doCreate 入口
    // (pane 离开 pending,生命周期换轮)、看门狗 give-up 分支。
    let d1TimeoutStreak = 0;
    // E11 看门狗状态:当前在途尝试的令牌与超时定时器。令牌防止「旧尝试
    // 的迟到 finally 清掉新尝试的 inFlightD1 占位」(超时解除占位后新
    // 一轮可能已在飞)。
    let inFlightToken: object | null = null;
    let d1Watchdog: ReturnType<typeof setTimeout> | null = null;
    const clearD1Retry = () => {
      if (d1RetryTimer !== null) {
        clearTimeout(d1RetryTimer);
        d1RetryTimer = null;
      }
    };
    // 重试预算在两条边界复位:pane 离开 pending(doCreate 入口,
    // 生命周期换轮)与一次尝试真正走到 createShellSession(条件已就绪,
    // 之后 IPC 成败走下方 catch 的既有 dead 翻转,与本机制无关)。
    const resetD1Retry = () => {
      d1RetryAttempt = 0;
      clearD1Retry();
    };
    const flipPendingPaneToDead = (reason: string, err?: unknown) => {
      if (cancelled) return;
      const st = useStore.getState();
      const live = findPaneById(st.terminal.tabs, paneId)?.pane;
      // 只接管仍是 pending 的 pane:已 alive / dead / 移除的由其它路径
      // 负责,不覆盖。
      if (!live || live.status !== "pending") return;
      void appendAppLog("d1-give-up", "warn", {
        paneId: paneId.slice(0, 8),
        reason,
        attempts: d1RetryAttempt,
        ...(d1TimeoutStreak > 0 ? { timeoutStreak: d1TimeoutStreak } : {}),
        ...(err !== undefined ? { err: String(err) } : {}),
      }).catch(() => {});
      // 与 catch 块既有的 dead 翻转同形:翻 dead 露出重连入口。
      st.setTerminalTabs(
        st.terminal.tabs.map((t) =>
          t.panes[paneId]
            ? {
                ...t,
                panes: {
                  ...t.panes,
                  [paneId]: {
                    ...t.panes[paneId]!,
                    status: "dead" as const,
                    sessionId: "",
                  },
                },
              }
            : t,
        ),
      );
    };
    const scheduleD1Retry = (reason: string) => {
      if (cancelled) return;
      // 一次 bail = 本轮尝试真实推进到了 fit/测量阶段(fonts / RAF 都回调
      // 了,环境是活的),打断连续看门狗超时计数 —— 睡眠冻结的尝试走不到
      // 这里。bail 预算有自己的耗尽翻 dead 路径,混循环不会因此逃逸。
      d1TimeoutStreak = 0;
      if (d1RetryAttempt >= d1RetryDelaysMs.length) {
        // 重试预算耗尽:翻 dead + app_log,用户走既有重连入口。
        flipPendingPaneToDead(reason);
        resetD1Retry();
        return;
      }
      if (d1RetryTimer !== null) return; // 已排一个,不叠加
      const delay = d1RetryDelaysMs[d1RetryAttempt]!;
      d1RetryAttempt += 1;
      void appendAppLog("d1-retry", "info", {
        paneId: paneId.slice(0, 8),
        reason,
        attempt: d1RetryAttempt,
        delayMs: delay,
      }).catch(() => {});
      d1RetryTimer = setTimeout(() => {
        d1RetryTimer = null;
        // 经 doCreateRef 走同一代码路径(与 registerTabD1 / trigger
        // effect 一致);入口的 fresh-read + inFlightD1 dedupe 保证不与
        // 在途尝试并发双跑。
        void doCreateRef.current?.();
      }, delay);
    };
    doCreateRef.current = () => {
      if (cancelled) return Promise.resolve();
      // Round-131 (2026-07-20, review F2): status 必须 fresh-read。
      // doCreateRef effect 的 deps 是 [pane?.id],闭包捕获的 `pane` 是
      // mount 时的对象 —— persisted dead pane 经 reconnectShell 翻
      // pending 后,捕获值仍是 "dead",入口检查会永久 no-op(master
      // 既有潜伏 bug:boot-persisted dead tab 的 reconnect 永远建不出
      // PTY);round-130 的 prewarm 串行循环还会反复命中同一个 pane
      // 空转。fresh-read 后入口检查永远准确。
      const liveStatus = findPaneById(
        useStore.getState().terminal.tabs,
        paneId,
      )?.pane.status;
      if (liveStatus !== "pending") {
        // E11:pane 不在 pending(alive / dead / 已移除)—— 上一轮生命
        // 周期已结束,重试预算随之复位;否则「重试耗尽翻 dead → 用户走
        // 重连翻回 pending → 首个 bail 立即再耗尽翻 dead」会永远建不出
        // PTY。连续超时计数同属上一轮生命周期,一并复位。注意:成功落
        // alive 的复位**不靠这里** —— trigger effect 有
        // pane?.status === "pending" 守卫,alive 翻转不会调本入口;
        // 成功路径的复位在落库点(setPaneSessionId 确认 landed 之后)
        // 显式进行,这里只兜 dead / 已移除后迟到入口与 RO 布局回调。
        resetD1Retry();
        d1GatewayNotReadyAttempt = 0;
        d1TimeoutStreak = 0;
        return Promise.resolve();
      }
      // Dedupe creation calls. A reconnect after the old PTY landed instead needs
      // one replacement after the stale history handoff releases this slot.
      if (inFlightD1) {
        if (inFlightLandedSessionId !== null) reconnectDuringHandoff = true;
        return inFlightD1;
      }
      // E11 看门狗(常量注释见 D1_ATTEMPT_TIMEOUT_MS):本轮尝试的令牌 +
      // 超时定时器。attemptStale 翻转后,body 内各 `cancelled` 检查点
      // 同样拦截迟到的恢复;已过 createShellSession 的检查点会把迟到的
      // 会话当孤儿关掉,不会 setPaneSessionId 落进 store。
      const myToken = {};
      inFlightToken = myToken;
      let attemptStale = false;
      let myWatchdog: ReturnType<typeof setTimeout> | null = null;
      const armD1AttemptWatchdog = () => {
        myWatchdog = setTimeout(() => {
        if (inFlightToken !== myToken) return; // 已正常收尾 / 已被替换
        if (d1Watchdog === myWatchdog) d1Watchdog = null;
        attemptStale = true;
        // 解除 inFlightD1 占位 —— 后续 trigger effect / RO 补踢才能起
        // 全新一轮(否则全部 dedupe 到这个永不 settle 的 Promise 上)。
        inFlightToken = null;
        inFlightD1 = null;
        if (containerRef.current?.closest("[hidden]")) {
          // 隐藏 pane(round-131 哲学:用户没看着它失败)—— 只解除占位
          // 并保持 pending,激活 trigger / RO 补踢会起全新一轮;不翻 dead。
          // v2.3.3 review R1:复位重试预算 —— 本轮尝试楔死在
          // createShellSession 之前(如 fonts.ready 不 resolve)时未经
          // 入口/推进两处复位点,残留预算会让新一轮生命周期缺额。
          resetD1Retry();
          void appendAppLog("d1-timeout", "warn", {
            paneId: paneId.slice(0, 8),
            outcome: "released-hidden",
          }).catch(() => {});
        } else {
          // 可见 pane(2026-10-02 睡眠误杀修复):不再一击翻 dead。整页
          // reload / boot 会让所有 pane 并发进入 D1,此后机器睡眠把在途
          // 尝试整体冻结,唤醒瞬间全部看门狗同毫秒超时 —— 单次超时区分
          // 不了「睡眠冻结」与「真挂死」(实例:~/.kaya/logs
          // app-2026-10-02.jsonl 01:08:28,5 个 pane 同毫秒 d1-timeout,
          // 隐藏 4 个 released 后全部自愈,唯一可见 pane 被旧逻辑翻 dead
          // 后「dead stays dead」持久化,重启显示「已断开」)。与隐藏
          // 分支同构「解除占位 + 复位预算」;可见 pane 等不到激活
          // trigger,主动 0ms 补踢起全新一轮。只有连续
          // D1_TIMEOUT_GIVE_UP_STREAK 次超时(中间无 bail / 成功等任何
          // 进展)才翻 dead —— 真挂死场景 N×30s 后仍落到既有重连入口。
          d1TimeoutStreak += 1;
          if (d1TimeoutStreak >= D1_TIMEOUT_GIVE_UP_STREAK) {
            flipPendingPaneToDead("d1-timeout");
            d1TimeoutStreak = 0;
            // v2.3.3 review R1:翻 dead 后同样复位(与耗尽分支
            // 「flip 后 reset」顺序对齐)—— 用户立即点重连时拿满额预算。
            resetD1Retry();
          } else {
            resetD1Retry();
            void appendAppLog("d1-timeout", "warn", {
              paneId: paneId.slice(0, 8),
              outcome: "released-visible",
              timeoutStreak: d1TimeoutStreak,
            }).catch(() => {});
            d1RetryTimer = setTimeout(() => {
              d1RetryTimer = null;
              // 经 doCreateRef 走同一代码路径(与 scheduleD1Retry 一致);
              // 入口的 fresh-read + inFlightD1 dedupe 保证不与在途尝试
              // 并发双跑。复用 d1RetryTimer 槽位:cleanup 的 clearD1Retry
              // 会一并清掉,且看门狗在飞与 bail 重试在排互斥(bail 只在
              // body 内排,而 body 过 attemptStale 检查点后不再排)。
              void doCreateRef.current?.();
            }, 0);
          }
        }
        }, d1AttemptTimeoutMs);
        d1Watchdog = myWatchdog;
      };
      const clearD1AttemptWatchdog = () => {
        if (myWatchdog !== null) clearTimeout(myWatchdog);
        if (d1Watchdog === myWatchdog) d1Watchdog = null;
      };
      const attempt = (async () => {
      let createdSessionId: string | null = null;
      let createdWasHosted = false;
      let activeLiveSnapshotId: string | null = null;
      let preparedHistory: PreparedHistory | null = null;
      const cleanupUnlandedSession = async (
        orphanId: string,
        hosted: boolean,
      ) => {
        const stillInStore = () =>
          Boolean(findPaneById(useStore.getState().terminal.tabs, paneId));
        let closedDirect = false;
        let detachedOk = false;
        try {
          if (hosted && stillInStore()) {
            await trackPaneDetach(paneId, detachShellUi(orphanId));
            detachedOk = true;
          } else {
            await closeShellSession(orphanId);
            closedDirect = true;
          }
        } catch {
          // swallow — best-effort cleanup
        }
        clearHostedSession(orphanId);
        resetScrollbackState(paneId, orphanId);
        if (!stillInStore()) {
          if (hosted && !closedDirect) {
            await closeShellSession(detachedOk ? paneId : orphanId).catch(() => {});
          }
          removeLivePaneId(paneId);
        }
      };
      // D1-6D:本轮触发的有界退化项(只记元数据,不记内容)。
      const degradedReasons: string[] = [];
      // D1-6D round 1:静态历史准备与 PTY 创建**解耦** —— 先发起(不等),
      // PTY 立刻建。lease 只有在「快照早于新会话输出」时才可用,即建 PTY
      // 之前已经落定;否则放弃(迟到 lease 由 terminalRecovery 丢弃)。
      const historyPrep: HistoryPreparation | null =
        useStore.getState().scrollbackPersistence
          ? beginHistoryPreparation(paneId)
          : null;
      setHistoryState("loading");
      setHasHistory(false);
      try {
        // D1-6D(2026-11-11):每个不可信等待都有界。
        // Prepare and cancellation-check before D1 owns the attempt clock.
        // The outer finally still discards a prepared replay on cancellation.
        if (cancelled || attemptStale) return;
        // 看门狗现在覆盖「字体 / 帧 / IPC」整段(历史准备不再挡在前面)。
        armD1AttemptWatchdog();
        // Wait for fonts so xterm's renderer can measure cell
        // dimensions with the actual loaded glyphs (not fallback
        // Helvetica). Same pattern as the mount-fit effect.
        // D1-6D:后台 WKWebView 的 document.fonts.ready 可能永不 settle
        // → 有界等待,超时继续(字体只影响测量精度;mount-fit effect 在
        // fonts.ready 真正落定后会再 fit 一次,尺寸自愈)。
        if (typeof document !== "undefined" && document.fonts?.ready) {
          const fonts = await awaitBounded(document.fonts.ready, d1WaitBounds.fontsMs);
          if (!fonts.settled) degradedReasons.push("fonts-timeout");
        } else {
          // jsdom / very old browsers — small delay as fallback.
          await new Promise((r) => setTimeout(r, 80));
        }
        // E11:各检查点同时看 attemptStale(看门狗超时后迟到的恢复直接
        // 打住,不再触碰 store / 容器)。
        if (cancelled || attemptStale) return;
        // Wait two RAFs: the xterm renderer measures cell
        // dimensions inside its own RAF callback after
        // `term.open()`. Calling fit.fit() before that paint throws
        // (or returns no-op for the 0x0 case). The mount-fit
        // effect (which runs in parallel) calls fit.fit() inside
        // its own RAF, so two RAFs here gives the renderer time
        // to populate `_renderService.dimensions.css.cell`.
        // D1-6D:后台 WKWebView 永不派发帧 → 有界等待,预算耗尽即
        // 「尺寸不可信」(measureUnavailable),下面改走安全尺寸回退。
        const frames = await waitAnimationFrames(2, d1WaitBounds.framesMs);
        const measureUnavailable = !frames.complete;
        if (measureUnavailable) degradedReasons.push("frames-timeout");
        if (cancelled || attemptStale) return;
        // Measure via fit.fit() — the same path the ResizeObserver
        // uses. fit.fit() calls proposeDimensions internally and
        // updates term.cols / term.rows. We read those after the
        // call returns. If the container is 0x0, fit.fit() is a
        // no-op and cols/rows stay at their previous value (or 0
        // for a fresh xterm).
        const term = termRef.current;
        const fit = fitRef.current;
        if (!term || !fit) {
          // E11:不再裸 return(旧代码此处静默 bail,pane 永久卡 pending)。
          // xterm 挂载晚于 D1 首跑属瞬态,退避重试;持续不就绪由耗尽分支
          // 翻 dead。
          scheduleD1Retry("xterm-not-ready");
          return;
        }
        // 2026-09-11(OpenCode 卡死同因):隐藏 pane 不 fit —— FitAddon 对
        // display:none 不 bail,会算出 ~2 列;这里若用该尺寸建会话,PTY 就
        // 以 2 列诞生。隐藏时改用代理尺寸 / 延迟到可见(见下方 isActiveNow)。
        const containerHidden = !!containerRef.current?.closest("[hidden]");
        // D1-6D:帧未送达(后台 WKWebView)→ 渲染器可能**没** paint(cell
        // 尺寸不可信,fit.fit() 只能 no-op 或算出无布局的 ~2 列),也可能
        // 只是**帧迟到**(度量其实已就绪)。这里不调 fit.fit(),改由下面的
        // proposeDimensions() 判定「有没有可用实测」,没有就走安全尺寸回退。
        if (!measureUnavailable) {
          try {
            if (!containerHidden) fit.fit();
          } catch {
            // container not ready — bail. The trigger effect below
            // (deps `[tab?.status, isThisTabActive]`) re-runs D1 when
            // this tab becomes active AND status is still "pending",
            // so an INACTIVE OLD tab on boot whose container is
            // `display:none` will retry D1 the moment the user
            // switches to it. (round-100 stale comment fix — pre-fix
            // this branch had a TODO reference to a "spec'd follow-up
            // path" that doesn't exist.)
            //
            // E11(2026-09-18):重试信号已补全为三条 —— ① 上面的激活
            // trigger;② ResizeObserver 补踢(容器从 display:none 变
            // 可见 / 几何首次就绪,见 RO effect 注释;E11 前这里明确
            // 「不靠 RO」,因为当时 RO 只发 resizeShell 不建会话);
            // ③ 下面的有界退避重试 —— 可见 tab 的 fit 瞬态抛异常
            // (渲染器尺寸未就绪等)此前没有任何重试,pane 永久卡
            // pending。耗尽翻 dead(见 doCreateRef effect 头部注释)。
            scheduleD1Retry("fit-threw");
            return;
          }
        }
        let cols = term.cols;
        let rows = term.rows;
        // Round-130 (2026-07-20) prewarm hidden-path: 本 tab 当前不是
        // active → 容器 display:none → 上面的 fit 是 no-op,cols/rows
        // 停在构造默认值(真实 xterm 80×24)。prewarmPendingTabs 后台
        // 预热的就是这种 tab —— 用全局代理尺寸(可见 tab 实测;所有
        // tab 共享同一 pane,尺寸必然一致)把 xterm 和 PTY 都建到正确
        // 尺寸,用户切过去时 RO fit 是 no-op,零闪烁。无代理尺寸 →
        // 保持 pending,退回激活时懒创建(pre-round-130 行为)。
        // activeTabId 必须 fresh-read:doCreate 闭包是 mount 时捕获的,
        // 预热期间用户可能已切到本 tab(此时 inFlightD1 dedupe 保证
        // 这仍是同一次 D1,用代理尺寸同样正确 —— 同一 pane)。
        // v31: 还要本 pane 是该 tab 的 activePane —— 只有非 active
        // **tab** 的 panel 才 display:none;同 tab 的非 active pane
        // 容器是可见的,但它此刻尚未 fit(fit 由 ResizeObserver 触发,
        // 首次布局前无记录),此处直接走代理尺寸(spec §8 风险 2 接受
        // 的近似:tab 粒度记录,各 pane 尺寸可能不同)。
        const d1State = useStore.getState();
        const isActiveNow =
          !containerHidden &&
          d1State.terminal.activeTabId === tabId &&
          d1State.terminal.tabs.find((t) => t.id === tabId)
            ?.activePaneId === paneId;
        // Task 8: 优先用本 tab 自己的 fit 记录(同 tab 分屏布局一致,
        // 比全局最近值更准);本 tab 没有记录过(首次预热)才回落全局
        // 最近值。已知近似(spec §8 风险 2):同 tab 多 pane 各 pane
        // 尺寸可能不同,记录是 tab 粒度,首帧可能 minor reflow。
        const proxy = getLastFittedPtySize(tabId) ?? getLastFittedPtySize();
        if (measureUnavailable) {
          // D1-6D 退化路径:帧预算耗尽(后台 WKWebView 不派发帧)。此时
          // 渲染器**可能**已经 paint(帧只是迟到),也可能没有 —— 用
          // proposeDimensions()(既有 FitAddon API,scheduleFit 同款)
          // 判定「有没有可用实测」:undefined = 没 paint / 容器没布局。
          // 尺寸来源(全部是项目既有机制,不是新造尺寸,也不是 Rust 的
          // 200×50 兜底):
          //   ① 实测尺寸 —— 渲染器有 cell 度量且容器已布局(clientWidth>0,
          //      同 scheduleFit 的守卫);
          //   ② 代理尺寸 —— 本 tab / 全局最近一次 fit 记录(隐藏 pane 同款);
          //   ③ 终端自身当前尺寸 —— 未 fit 过 = xterm 构造默认 80×24,
          //      下方 normalizeTerminalSize 夹进安全区间(≥10×5)。
          // 隐藏容器且无实测/无代理 → 保持既有 defer 语义(等可见 + RO
          // 补踢);可见容器 → 用 ①/②/③,PTY 照常创建。
          let measured: { cols: number; rows: number } | null = null;
          if (
            !containerHidden &&
            (containerRef.current?.clientWidth ?? 0) > 0
          ) {
            try {
              const proposed = fit.proposeDimensions();
              measured = proposed ? normalizeTerminalSize(proposed) : null;
            } catch {
              // 没 paint 时 proposeDimensions 可能抛(旧版本渲染服务尚无
              // dimensions)—— 视为「无实测」,落回既有回退。
              measured = null;
            }
          }
          if (measured) {
            cols = measured.cols;
            rows = measured.rows;
            if (term.cols !== cols || term.rows !== rows) {
              term.resize(cols, rows);
            }
          } else if (proxy) {
            term.resize(proxy.cols, proxy.rows);
            cols = proxy.cols;
            rows = proxy.rows;
          } else if (containerHidden) {
            // 隐藏容器且无实测/无代理:既有 defer 语义(等可见 + RO 补踢)。
            return;
          } else if (!isActiveNow) {
            // D1-6D round 1 (review I1):可见但**非 active** 的 split pane
            // 在退化分支里不得绕过 isActiveNow —— pre-fix 的语义是「没有
            // 代理尺寸就不建会话」(有界重试 → 耗尽翻 dead),而不是按
            // 终端默认尺寸建出一个错尺寸的 PTY。补回这条既有分支。
            scheduleD1Retry("no-proxy-size");
            return;
          }
          // 其余情况(可见 + 本 pane 就是 active + 无实测/无代理):用终端
          // 自身当前尺寸(xterm 构造默认 80×24),由 normalizeTerminalSize
          // 夹进安全区间 —— pre-fix 的 fit no-op 路径也是这个结果。
        } else if (!isActiveNow) {
          if (!proxy) {
            // E11(2026-09-18):无代理尺寸时的分流 ——
            //   - 容器隐藏(chat-focused / 非 active tab):不占重试预算,
            //     不翻 dead(round-131 哲学:用户没看着它失败),恢复靠
            //     事件驱动 —— 激活 trigger / RO un-hide 补踢。E11 前这里
            //     裸 return,而「容器重新可见」不在 trigger effect 的依赖
            //     里(viewMode chat-focused → split 时 isThisTabActive
            //     不变),pane 永久卡 pending —— E11 复现路径之一。
            //   - 容器可见的同 tab 非 active pane(分屏):有界重试。
            if (!containerHidden) scheduleD1Retry("no-proxy-size");
            return;
          }
          term.resize(proxy.cols, proxy.rows);
          cols = proxy.cols;
          rows = proxy.rows;
        }
        const normalized = normalizeTerminalSize({ cols, rows });
        if (normalized) {
          cols = normalized.cols; rows = normalized.rows;
          if (term.cols !== cols || term.rows !== rows) term.resize(cols, rows);
        }
        if (cols <= 0 || rows <= 0) {
          // E11:布局晚就绪(0 尺寸)同样退避重试,不再永久卡 pending。
          scheduleD1Retry("zero-size");
          return;
        }
        if (cancelled || attemptStale) return;
        const fresh = useStore.getState();
        const shell = fresh.shell.shell || undefined;
        // Round-120 (2026-07-16, code review Finding #9): read cwd
        // fresh from store instead of using the closure-captured `pane`.
        // setTerminalTabs replaces pane objects on every mutation (e.g.
        // markScrollbackBuffering / setTerminalTabs in closeTab /
        // createTab). The doCreate closure was set up at doCreateRef
        // effect mount (deps=[pane.id]), so its captured `pane` is the
        // first-mount pane object. If a new pane object with a different
        // cwd (e.g. from ⌘T inheriting active pane's cwd, then a
        // background setPaneCwdById) replaces it in the store while doCreate
        // is mid-pipeline, the old cwd would be used. Reading fresh
        // here is the same fresh-state pattern App.tsx boot IIFE uses
        // (line 117-119).
        const livePane = findPaneById(
          useStore.getState().terminal.tabs,
          paneId,
        )?.pane;
        const cwd = livePane?.cwd ?? pane.cwd;
        // E11:条件全部就绪、即将真正发起 createShellSession —— 重试
        // 预算复位并清掉未发的重试定时器(之后 IPC 成败走下方 catch 的
        // 既有 dead 翻转,与 bail 重试机制无关)。
        resetD1Retry();
        // Buffer new-session output before creation; static history completes first,
        // then streamScrollbackThenLive drains these chunks and unlocks later output.
        markScrollbackBuffering(paneId);
        // D1-6D round 2 (review N1):静态回放的可用性由**顺序**证明,不由
        // 超时决定。此刻记录 prepare 是否已落定:
        //   - 已落定 → Rust 侧快照早已拍好(响应在快照之后),且早于新会话
        //     的首批输出 → lease 可用,静态回放照旧;
        //   - 没落定 → 快照可能晚于新会话输出(新 PTY 往同一份 per-tab 日志
        //     追加)→ 回放会让那批输出出现两次 → 一律 abandon/discard,
        //     走 history-degraded。
        // 绝不为了等它而推迟建 PTY(PTY 先落地,历史是显示层的事)。
        const historyReadyBeforePty = historyPrep?.settled === true;
        const agentLaunch = tabId ? claimInitialAgentLaunch(tabId, paneId) : undefined;
        try {
        const {
          session_id,
          reattached = false,
          live_snapshot_id,
        } = await createShellSession({
          ...(agentLaunch ? { launch: launchWire(agentLaunch) } : {}),
          shell,
          cwd: cwd || undefined,
          cols,
          rows,
          tab_id: paneId,
          // Scrollback appends run on the Rust dispatcher thread —
          // pass the current persistence toggle as the session's
          // starting value (live toggles arrive via
          // syncScrollbackPersistence from Settings).
          scrollback_persistence: useStore.getState().scrollbackPersistence,
        });
        activeLiveSnapshotId = live_snapshot_id ?? null;
        // 读回落地前保留孤儿清理凭据;确认落地后立即解除,后续历史阶段
        // 不得再凭它关闭会话。
        createdSessionId = session_id;
        createdWasHosted = reattached
          ? true
          : await confirmPaneHostedAfterCreate(paneId, shell);
        if (createdWasHosted) {
          markPaneHostedSession(paneId, session_id);
        }
        // Round-131 (2026-07-20, review F1): 孤儿 PTY 兜底关闭。
        // prewarm 让后台 tab 的 D1 成为常态,"boot 后立刻 ⌘W 清理
        // tab" 是常见路径 —— tab 可能在 createShellSession IPC 期间
        // 被关闭。closeTab 对 pending tab(sessionId==="")跳过
        // close + 移除出 store + unmount,而下面的 `if (cancelled)
        // return` 不经过 catch 的孤儿清理 —— 没有这里的兜底,Rust
        // 侧 zsh 永久泄漏(sessionId 从未入 store,无人持有)。
        const closeOrphanedSession = async () => {
          if (!createdSessionId) return;
          const orphanId = createdSessionId;
          createdSessionId = null;
          await cleanupUnlandedSession(orphanId, createdWasHosted);
        };
        // 落地前取消或过期:本会话尚未由 store 接管,仍按孤儿清理。
        if (cancelled || attemptStale) {
          await closeOrphanedSession();
          return;
        }
        // Atomic flip pending → alive. setPaneSessionId is idempotent
        // so a second call (e.g. due to a re-run from a stale effect)
        // is a no-op. Also sets shellAlive=true.
        useStore.getState().setPaneSessionId(paneId, session_id);
        // Round-131 (review F1 variant b): setPaneSessionId 对已移出
        // store 的 pane 静默 no-op(store 移除先于 unmount
        // commit 时 cancelled 仍是 false)—— 复查 sessionId 真的落进
        // store;没落 = 本 PTY 已无人持有,立即关闭。与 closePane 的
        // lateSid 补关互为原子对:这里的 set+check 是同步块,closePane
        // 的 read+remove 也是同步块,JS 单线程保证谁后跑谁兜底,
        // 无残留窗口。
        const landed =
          findPaneById(useStore.getState().terminal.tabs, paneId)?.pane
            .sessionId === session_id;
        if (!landed) {
          await closeOrphanedSession();
          return;
        }
        // 读回确认即完成 D1:看门狗与连续超时计数只覆盖落地前;后续历史
        // 恢复不再拥有关闭这个 PTY 或经创建失败路径翻 dead 的权力。
        clearD1AttemptWatchdog();
        d1TimeoutStreak = 0;
        d1GatewayNotReadyAttempt = 0;
        createdSessionId = null;
        inFlightLandedSessionId = session_id;
        const landedSessionIsCurrent = () =>
          findPaneById(useStore.getState().terminal.tabs, paneId)?.pane
            .sessionId === session_id;
        // 托管热接回分支:丢弃磁盘静态历史 prep,直接按块流式恢复实时
        // `live_snapshot_id` (主屏尾部 + vt100 屏态)后再解锁 live 缓冲。
        if (reattached) {
          scheduleRunningAgentStatusRefresh();
          historyPrep?.abandon();
          preparedHistory = { replayId: null, degraded: false };
          setHasHistory(Boolean(activeLiveSnapshotId));
        } else if (historyPrep) {
          if (historyReadyBeforePty && historyPrep.settled && historyPrep.result) {
            preparedHistory = historyPrep.result;
          } else {
            historyPrep.abandon();
            preparedHistory = { replayId: null, degraded: true };
          }
          if (preparedHistory.degraded && preparedHistory.replayId === null) {
            degradedReasons.push("history-degraded");
          }
          setHasHistory(preparedHistory.replayId !== null);
        } else {
          preparedHistory = { replayId: null, degraded: false };
        }
        // 退化诊断:只记**元数据**(哪一项等待超时 / 降级),不记任何内容。
        // 真实运行报告据此区分「走了有界退化」与「看门狗超时」。
        if (degradedReasons.length > 0) {
          void appendAppLog("d1-degraded", "warn", {
            paneId: paneId.slice(0, 8),
            reasons: degradedReasons.join(","),
          }).catch(() => {});
        }
        const prepared = preparedHistory!;
        let degraded = prepared.degraded;
        try {
          // Let the session-id writer registration commit; a missing writer uses
          // the bounded deferred-history path instead.
          // D1-6D:帧有界 —— 后台 WKWebView 不派发 rAF 时不能把整条 D1
          // 挂在这里(writer 未注册时 streamScrollbackThenLive 走既有的
          // 有界 deferred 路径,静态历史仍会补投)。
          if (!reattached) {
            await waitAnimationFrames(1, d1WaitBounds.framesMs);
            if (cancelled || attemptStale) return;
          }
          let replayOffset = 0;
          let replayDone = false;
          const replayEncoder = new TextEncoder();
          if (reattached && activeLiveSnapshotId) {
            const snapId = activeLiveSnapshotId;
            let snapOffset = 0;
            let snapDone = false;
            const result = await streamScrollbackThenLive(
              paneId,
              session_id,
              async () => {
                if (snapDone || cancelled || attemptStale) return null;
                for (;;) {
                  if (cancelled || attemptStale) return null;
                  const prevOffset = snapOffset;
                  const chunk = await readLiveAttachSnapshot(snapId, snapOffset);
                  snapOffset = chunk.next_offset;
                  snapDone = chunk.done;
                  if (snapDone && activeLiveSnapshotId === snapId) {
                    activeLiveSnapshotId = null;
                  }
                  if (chunk.data.length > 0) {
                    return { bytes: decodeLiveAttachBase64(chunk.data), degraded: false };
                  }
                  if (snapDone || snapOffset <= prevOffset) {
                    snapDone = true;
                    return null;
                  }
                }
              },
              { rawReplay: true },
            );
            degraded ||= result.degraded;
          } else if (prepared.replayId) {
            const result = await streamScrollbackThenLive(paneId, session_id, async () => {
              if (replayDone || cancelled || attemptStale) return null;
              for (;;) {
                if (cancelled || attemptStale) return null;
                const chunk = await readScrollbackChunk(
                  prepared.replayId!, replayOffset, rows, cols,
                );
                replayOffset = chunk.next_offset;
                replayDone = chunk.done;
                degraded ||= chunk.degraded;
                if (chunk.data.length > 0) {
                  return { bytes: replayEncoder.encode(chunk.data), degraded };
                }
                if (replayDone) return null;
                // Empty non-done chunks keep polling inside this one timed read;
                // yielding avoids a tight loop and the 15s no-progress guard applies.
                await new Promise((resolve) => setTimeout(resolve, 10));
              }
            });
            degraded ||= result.degraded;
          } else {
            const result = await streamScrollbackThenLive(
              paneId, session_id, async () => null,
            );
            degraded ||= result.degraded;
          }
          if (!landedSessionIsCurrent()) return;
          if (cancelled || attemptStale) {
            resetScrollbackState(paneId, session_id);
            return;
          }
        } catch (e) {
          degraded = true;
          // History failure is display-only: never close or dead-mark the landed PTY.
          if (import.meta.env.DEV) {
            console.warn("[D1] scrollback restore failed for landed pane", paneId, e);
          }
        }
        if (!cancelled && !attemptStale && landedSessionIsCurrent()) {
          setHistoryState(degraded ? "degraded" : "ready");
        }
        if (agentLaunch && !reattached) {
          await waitForStaticHistoryDrain(paneId, session_id);
          if (cancelled || attemptStale || !landedSessionIsCurrent()) return;
          void deliverInitialAgentLaunch(agentLaunch, paneId, session_id);
        }
        // Agent Hub (M1): createTab({ initialCommand }) 产生的一次性
        // 命令（agent 安装/启动）。热接回存活终端时跳过，严禁重放命令。
        const initialCommand = reattached
          ? undefined
          : useStore.getState().terminal.tabs.find((t) => t.id === tabId)
              ?.initialCommand;
        if (initialCommand) {
          await waitForStaticHistoryDrain(paneId, session_id);
          if (cancelled || attemptStale || !landedSessionIsCurrent()) return;
          void writeToShell(session_id, `${initialCommand}\r`)
            .then(() => {
              const s = useStore.getState();
              s.setTerminalTabs(
                s.terminal.tabs.map((t) =>
                  t.id === tabId ? { ...t, initialCommand: undefined } : t,
                ),
              );
            })
            .catch((e) => {
              // app-log 契约(Privacy First):payload 只记诊断元数据,绝不
              // 记命令原文 —— agent 安装命令可能带 token(curl … | TOKEN=x sh),
              // 而 ~/.kaya/logs/ 在 LLM trusted-read 根下,落盘=可被读到。
              // 只记长度做诊断代理(与 write_to_shell dev-log 截断先例一致)。
              void appendAppLog("initial-command", "error", {
                tabId,
                paneId,
                cmdLen: initialCommand.length,
                err: String(e),
              }).catch(() => {});
            });
        }
        } finally {
          if (agentLaunch) cancelInitialAgentLaunch(agentLaunch);
        }
      } catch (e) {
        if (import.meta.env.DEV) {
          console.warn("[round-100 D1] createShellSession failed for pane", paneId, e);
        }
        // createdSessionId 非空表示读回落地尚未完成;此处的关闭只覆盖
        // setPaneSessionId 抛错等落地前失败,历史恢复由上方自行降级。
        if (createdSessionId) {
          const orphanId = createdSessionId;
          createdSessionId = null;
          await cleanupUnlandedSession(orphanId, createdWasHosted);
        }
        // 内存修复(2026-09-19):D1 失败必须清 scrollback 状态。上方
        // markScrollbackBuffering 已把本 pane 置为 buffering,失败路径
        // 此前不复位 —— 若孤儿 PTY 恰好没关掉(closeShellSession 也
        // 失败),它的持续输出会无界灌进 scrollbackBuffer。显式传已捕获
        // 的 createdSessionId(可能为 null → undefined,内部回查 store,
        // pending pane 的 sessionId 为 "" 由 if(sid) 守卫跳过),与
        // reconnect.ts 的既有用法同款;复位后 D1 重跑时 buffering / handoff
        // generation 重新生效。
        // 与孤儿清理同不受 attemptStale 影响,照常跑。
        resetScrollbackState(paneId, createdSessionId ?? undefined);
        // Mark dead so the user sees the reconnect button. The
        // existing closePane logic handles pending→dead gracefully.
        // E11(2026-09-18):走 flipPendingPaneToDead 统一出口 —— 语义不变
        // (仅接管仍是 pending 的 pane),顺带补一条 warn 级 app_log,
        // 让「IPC 失败翻 dead」不再只有 dev console 可见。
        // E11 看门狗:attemptStale 的迟到失败不再翻 dead(本轮终态已由
        // 看门狗处理;此时用户可能已重连翻回 pending,迟到的 catch 不得
        // 把新一轮生命周期误翻 dead)。上面的孤儿会话清理不受 stale
        // 影响,照常跑。
        // catch 到达这里说明 IPC 有响应(失败而非挂起)= 环境是活的,
        // 连续超时计数随本轮生命周期结束复位(发版 review R2:不复位会把
        // 残留 streak 带进用户重连后的新生命周期,少一次超时宽限)。
        d1TimeoutStreak = 0;
        const isGatewayNotReady = String(e).includes(
          "sandbox_unavailable: gateway_not_ready",
        );
        const gatewayRetryDelays =
          d1RetryDelaysMs !== D1_RETRY_DELAYS_DEFAULT
            ? d1RetryDelaysMs
            : D1_GATEWAY_NOT_READY_DELAYS_DEFAULT;
        const livePaneAfterErr = findPaneById(
          useStore.getState().terminal.tabs,
          paneId,
        )?.pane;
        if (
          !attemptStale &&
          !cancelled &&
          isGatewayNotReady &&
          livePaneAfterErr?.status === "pending" &&
          d1GatewayNotReadyAttempt < gatewayRetryDelays.length
        ) {
          const delay = gatewayRetryDelays[d1GatewayNotReadyAttempt]!;
          d1GatewayNotReadyAttempt += 1;
          void appendAppLog("d1-retry", "info", {
            paneId: paneId.slice(0, 8),
            reason: "gateway-not-ready",
            attempt: d1GatewayNotReadyAttempt,
            delayMs: delay,
          }).catch(() => {});
          if (d1RetryTimer === null) {
            d1RetryTimer = setTimeout(() => {
              d1RetryTimer = null;
              void doCreateRef.current?.();
            }, delay);
          }
        } else {
          d1GatewayNotReadyAttempt = 0;
          if (!attemptStale) flipPendingPaneToDead("create-failed", e);
        }
      } finally {
        if (activeLiveSnapshotId) {
          void discardLiveAttachSnapshot(activeLiveSnapshotId).catch(() => {});
          activeLiveSnapshotId = null;
        }
        // The replay lease covers every early return and creation failure too.
        if (preparedHistory?.replayId) {
          void discardScrollbackReplay(preparedHistory.replayId).catch(() => {});
        } else {
          // 本轮没有用上 lease(取消 / stale / 降级)→ 放弃:已落定的 lease
          // 立刻丢弃,仍在途的 lease 到达时也被丢弃(不得写进任何实例,
          // 尤其不得写进本轮之后新建的实例)。
          historyPrep?.abandon();
        }
        // 正常收尾与落地共用同一清理口;只清本轮定时器,不碰新 attempt。
        clearD1AttemptWatchdog();
      }
      })();
      // Round-120 (round-2 review): use the .finally()-returned Promise
      // (not the raw IIFE Promise) for both `inFlightD1` and the
      // function return value. This guarantees that a caller awaiting
      // `inFlightD1` sees the null-assignment run BEFORE the await
      // continuation resumes — so a brand-new caller arriving after
      // the await observes `inFlightD1 === null` and starts a fresh
      // D1 cycle (correct), instead of getting the already-resolved
      // Promise and silently no-op'ing (was the previous shape).
      // The current call site (`void doCreateRef.current?.()`) discards
      // the return value so the previous shape was benign in practice,
      // but the corrected shape is what a future caller would expect.
      //
      // E11 看门狗补丁:finally 里加令牌守卫 —— 看门狗超时已解除占位
      // 并允许新一轮尝试起飞时,本轮(迟到的)finally 不得清掉别人的
      // inFlightD1 / inFlightToken。
      inFlightD1 = attempt.finally(() => {
        if (inFlightToken === myToken) {
          inFlightToken = null;
          inFlightD1 = null;
          inFlightLandedSessionId = null;
          if (reconnectDuringHandoff) {
            reconnectDuringHandoff = false;
            const current = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane;
            if (!cancelled && current?.status === "pending" && current.sessionId === "") {
              void doCreateRef.current?.();
            }
          }
        }
      });
      return inFlightD1;
    };
    // Round-130: 把本 pane 的 D1 闭包注册到 terminalTabs 的预热注册表,
    // boot 完成后 prewarmPendingTabs 会在后台串行调用它(PTY 创建仍只
    // 走 D1 这一个入口,CLAUDE.md 不变量不破)。间接经 doCreateRef 调
    // 用而不是直接捕获闭包 —— 跟 trigger effect 保持同一代码路径。
    registerTabD1(paneId, () => doCreateRef.current?.() ?? Promise.resolve());
    return () => {
      cancelled = true;
      // E11:清掉未发的 bail 重试定时器与在途尝试的看门狗,避免 unmount
      // 后回调打已卸载组件(在途 body 由它自己的 cancelled 检查点拦下)。
      clearD1Retry();
      if (d1Watchdog !== null) {
        clearTimeout(d1Watchdog);
        d1Watchdog = null;
      }
      unregisterTabD1(paneId);
      // Round-120: cancel-aware in-flight cleanup. If D1 is mid-flight
      // when the effect cleans up (pane.id changed / Terminal unmount /
      // HMR), don't clear `inFlightD1` here — the body will hit its own
      // `if (cancelled) return` checks and the finally above will clear
      // the ref when it settles. Clearing it manually would race with
      // a concurrent caller still awaiting the existing Promise and
      // hide the leak we just fixed.
    };
  }, [pane?.id]);

  // Round-100 (2026-07-09) trigger + round-112 (2026-07-12) retry:
  // when status flips to "pending", start a fresh D1 cycle. This is
  // the reconnect path — when reconnectShell flips status to "pending"
  // + clears sessionId, this effect fires and runs the D1 closure
  // stored in doCreateRef above.
  //
  // round-112 fix: deps now include `isThisTabActive`. Pre-fix the
  // deps were `[tab?.status]` only — which left INACTIVE OLD tabs
  // (restored from localStorage with v27 migration flipping them to
  // "pending") stuck forever. Their container is `display:none` at
  // mount, so D1's fit.fit() returns 0×0 and bails at the
  // `cols <= 0 || rows <= 0` guard (line 902 below). tab
  // status stays "pending", trigger effect doesn't re-fire (status
  // didn't change), and when the user later switches to this tab
  // (`activeTabId` changes, but `tab.status` doesn't), D1 never
  // retries — PTY is never created, the tab shows nothing.
  //
  // The retry guard: only retry when status is "pending" AND this tab
  // is the currently active one. Without the `isThisTabActive` guard
  // we'd fire D1 for every tab on every activeTabId change (including
  // the tab the user just switched AWAY from — wasted work that
  // would also bail because the container just became display:none).
  // The status check inside doCreateRef.current is a FRESH store read
  // (round-131 review F2 — was a closure-captured `tab.status`, which
  // went stale for dead-mounted tabs after reconnectShell flipped them
  // pending; it is the load-bearing gate for the prewarm path, not a
  // redundant net).
  useEffect(() => {
    if (pane?.status === "pending" && isThisTabActive) {
      void doCreateRef.current?.();
    }
    // deps: [pane.status, isThisTabActive] — we want this to fire on
    // EVERY status change to "pending" AND on every transition
    // false→true of isThisTabActive (tab becoming active). NOT in
    // the doCreateRef effect's deps: that effect must NOT re-fire
    // when setPaneSessionId flips status pending→alive, or its
    // cleanup would cancel the in-flight D1 mid-pipeline.
    //
    // E11(2026-09-18):这两条依赖之外的重试信号已补齐 —— 容器可见性 /
    // 几何就绪由 ResizeObserver effect 的 doCreate 补踢覆盖(tab 保持
    // active 但 viewMode 翻转的场景,本 effect 的盲区);可见 tab 的
    // 瞬态未就绪由 doCreateRef effect 内的有界退避重试覆盖(耗尽翻
    // dead + app_log)。见 doCreateRef effect 头部的 E11 注释。
  }, [pane?.status, isThisTabActive]);

  // —— v22: shell:output routing moved to installShellOutputRouter (module-level singleton in terminalTabs.ts).
  // TerminalPanel no longer subscribes. Instead, setActiveXtermRef registers this panel's xterm write fn at mount/unmount time.

  // shell:output routing → register/unregister this panel's xterm on mount/unmount
  useEffect(() => {
    let registration: XtermRegistrationCleanup | undefined;
    const sid = pane?.sessionId;
    if (sid) {
      // round-98 (review): the original payload included a setFontSize
      // callback so App.tsx could call it from Cmd+= / Cmd+- / Cmd+0.
      // The reviewer pointed out this duplicates the store-fontSize
      // listener below — and worse, only updates the active tab, leaving
      // inactive tabs stuck at their mount-time fontSize. The fix
      // moves the font-size application into a useEffect that subscribes
      // to useStore.fontSize (below), and reverts setActiveXtermRef to
      // its pre-round-98 payload (just `write`).
      //
      // round-98 (re-review): the previous `termRef.current?.write.bind(...)`
      // threw a TypeError on the null case because `?.` only short-circuits
      // the .write access, not the .bind call. Capture termRef.current
      // into a local first so the null-check applies to .bind too.
      //
      // Round-105: bind to a writer that takes a `Uint8Array` (raw
      // PTY bytes) so a multi-byte UTF-8 sequence split across two
      // PTY reads reaches xterm's `Utf8ToUtf32` decoder intact.
      // xterm.write has overloads for `string | Uint8Array`; binding
      // `.write` here accepts both, but the router always passes
      // Uint8Array. The local wrapper exists only to make the
      // signature explicit at the call site.
      const term = termRef.current;
      // Round-126 checkpoint F: 首次 term.write fire 时记一行(热路径
      // 用 ref dedupe,只 log 一次)。如果用户报"没 cursor"但日志里没有
      // 这条 → xterm 从未收到字节(PTY 没 spawn / shell:output 没路由 /
      // writer 没注册)。如果日志有 + 没有 checkpoint E → xterm 收字节
      // 了但没 paint cursor(H2 canvas gate)。
      let firstWriteLogged = false;
      // round-144/145: ED 3 分流 filter —— 裸 `ESC[3J`(shell clear 等)
      // 剥离, 保护用户 scrollback;`?2026h` 同步帧内、本帧已见 `2J` 的
      // `3J`(kimi code 全量重绘 triplet)放行, 恢复真终端 replace 语义
      // —— 否则每次 SIGWINCH 重绘会把整段 transcript 追加到 scrollback
      // 末尾(2026-08-06 用户报告 "kimi 内容自动追加到上下文末尾")。
      // 2026-10-10 Windows 平台分支:ConPTY 吞 `?2026h/l`,帧判定不可
      // 用,Windows 上 ED3 一律放行(见 terminalTabs.ts 文件头同日期一节)。
      // Live output and plain static history share this writer; ED3 filtering
      // remains active for live output and filter state is per registration.
      // 滞留尾(≤7 字节的跟踪序列前缀)在卸载时丢弃 —— 它们本来就是半个
      // 控制序列, 无显示语义。
      const scrollbackEraseFilter = createScrollbackEraseFilter();
      registration = setActiveXtermRef(pane.id, {
        write: term
          ? (data: Uint8Array, onParsed?: () => void) => {
              // round-144/145: ED 3 分流(裸 3J 剥离 / 同步帧重绘 3J 放行)
              // 后再交给 xterm。
              const filtered = scrollbackEraseFilter(data);
              if (!firstWriteLogged) {
                firstWriteLogged = true;
                // F-4: the probe MUST NOT be able to skip term.write —
                // safeDiag swallows any throw before the data path runs.
                safeDiag(() =>
                  snapshotCursor("F:first term.write", term, overlayRef.current, {
                    // round-144: 记过滤后真正交给 xterm 的字节数 —— 首个
                    // chunk 若恰好整块是 3J, 原始 data.byteLength > 0 但
                    // xterm 实际收到 0, 旧值会误导 "xterm 收字节了" 的推断。
                    firstBytes: filtered.byteLength,
                  }),
                );
              }
              // Empty filtered writes still retain xterm's FIFO callback semantics.
              // Task 6: term.write 同步抛错(wedged parser 的同步路径)必须
              // 可见失败并精确关闭该 session(parser credit 失败关闭:
              // 不 ACK-and-continue,close 后 Rust 清台账、会话可重连)。
              // 吞掉异常 —— 失败已按会话归因上报,不再让它穿透合帧路径。
              try {
                term.write(filtered, onParsed);
              } catch (writeErr) {
                reportParserWriteFailure(sid);
                void writeErr;
              }
            }
          : () => {},
      });
      if (registration) xtermRegistrationRef.current = { term, cleanup: registration };
    }
    return () => {
      // 返回的 cleanup 捕获实际 writer;同 pane 的旧 effect 不能注销后来的注册。
      registration?.();
      if (xtermRegistrationRef.current?.cleanup === registration) {
        xtermRegistrationRef.current = null;
      }
    };
  }, [pane?.id, pane?.sessionId]);

  // 字体只更新字形度量；格数测量和 PTY 提交走同一协调器。
  useEffect(() => {
    const term = termRef.current;
    if (!term || term.options.fontSize === fontSize) return;
    term.options.fontSize = fontSize;
    if (containerRef.current && containerRef.current.clientWidth > 0 && !containerRef.current.closest("[hidden]")) scheduleFit();
  }, [fontSize, scheduleFit]);

  // —— round-139:IME 候选窗跟随 xterm 光标 ——
  //
  // 背景(2026-08-03 实测定位):用户报告"在 Reasonix 里打字乱序"。
  // 全链路排查(JS 侧 input-diag 序号 / Rust write_to_shell 日志 /
  // Reasonix 输入框回显)证明 kaya 的输入管线字节序完全忠实——
  // "乱字"的真正来源是 macOS 中文 IME 在中文模式下把击键扣在预编辑
  // 里、按自己的节奏整词提交(to→同、perli→普洱,合成按键实测),
  // 并吃掉 Return 确认候选。kaya 看不到预编辑过程,用户等于盲打,
  // IME 突然提交一个词就感知为"顺序错乱"。
  //
  // 之所以看不到:iTerm2 / 原生终端把 IME preedit 内联显示在光标处,
  // 候选窗也锚定光标;而 kaya 的 overlay textarea 是全屏透明的,
  // value 恒为 "",caret 永远在 offset 0(元素左上角),macOS IME 把
  // 候选窗钉在终端左上角,跟 Reasonix 底部的输入框完全脱节。
  //
  // 修复:overlay 的 caret rect 决定候选窗位置。caret 在 offset 0 时
  // 位于 padding 原点,所以把 overlay 的 padding-left/top 动态设为
  // xterm 光标的像素坐标,候选窗就跟随终端光标。textarea 保持全屏
  // (鼠标转发不受影响),视觉仍全透明,box-sizing: border-box 让
  // padding 不撑出容器。
  //
  // 数据源:xterm 内部 renderService 的 css cell 尺寸 + buffer.active
  // 的 cursorX/cursorY(私有 API,跟 snapshotCursor 同一套 defensive
  // 访问)。onCursorMove 驱动更新;shell/TUI 每次重绘都会移动光标,
  // 位置自然保持新鲜;fontSize 变化时 effect 重跑同步一次。
  useEffect(() => {
    const term = termRef.current;
    const overlay = overlayRef.current;
    if (!term || !overlay) return;
    let lastPadLeft = -1;
    let lastPadTop = -1;
    const syncOverlayCaretToCursor = () => {
      // 内存/性能修复(2026-09-19):隐藏 pane(后台 tab / chat-focused)
      // 短路 —— onCursorMove 与可见性无关,后台 tab 的 TUI spinner 每帧
      // 挪 cursor,会让每个隐藏 pane 按帧写不可见 overlay 的 style(纯
      // 样式 churn)。守卫写法同 scheduleFit / mount-fit 的
      // closest("[hidden]")。已知取舍:重新可见后 padding 要等下一次
      // cursor move 才刷新(光标没动过则旧值本来就正确),预热的隐藏
      // tab 首次可见的第一次 IME 合成可能锚在旧位置,随后自愈。
      if (overlay.closest("[hidden]")) return;
      try {
        const dims = (
          term as unknown as {
            _core?: {
              _renderService?: {
                dimensions?: { css?: { cell?: { width: number; height: number } } };
              };
            };
          }
        )._core?._renderService?.dimensions?.css?.cell;
        const buf = term.buffer.active;
        if (!dims || !buf || dims.width <= 0 || dims.height <= 0) return;
        const col = Math.max(0, Math.min(buf.cursorX, term.cols - 1));
        const row = Math.max(0, Math.min(buf.cursorY, term.rows - 1));
        const padLeft = Math.round(col * dims.width);
        const padTop = Math.round(row * dims.height);
        if (padLeft === lastPadLeft && padTop === lastPadTop) return;
        lastPadLeft = padLeft;
        lastPadTop = padTop;
        overlay.style.paddingLeft = `${padLeft}px`;
        overlay.style.paddingTop = `${padTop}px`;
      } catch {
        /* xterm internals not ready yet — 下一次 cursor move 再试 */
      }
    };
    const t = term as unknown as {
      onCursorMove?: (cb: () => void) => { dispose: () => void };
    };
    const cursorMoveDisposable =
      typeof t.onCursorMove === "function"
        ? t.onCursorMove(syncOverlayCaretToCursor)
        : { dispose: () => {} };
    syncOverlayCaretToCursor();
    return () => cursorMoveDisposable.dispose();
  }, [fontSize, pane?.sessionId]);

  // —— reconnect 的 xterm buffer 清理:收敛到「本 pane 的 PTY 会话被替换」——
  // C2 (2026-08-20 review fix)。旧实现监听全局 shellAlive 的 false→true:
  // setPaneSessionId 无条件返回 shellAlive:true(store.ts round-131 注释),
  // Settings「立即重连」(reconnectShell 先 setShellAlive(false) 再经 D1
  // 翻 true)会让**所有**已挂载 Terminal 实例执行 term.clear()+reset(),
  // 其它正常运行的 tab 的显示层 scrollback 被无声清空。
  //
  // 新实现:以本 pane 的 sessionId 前后对比为条件。reconnectShell 把
  // sessionId 清成 ""(中间态)时不动 ref、保留旧 id;D1 建好新会话后
  // ("" → 新 id)对比出「会话被替换」,仅清本 pane 的 xterm —— 其它 pane
  // 的 sessionId 没变,不触发任何 wipe。新 tab / boot 的首次 sessionId
  // 赋值是 "" → 新 id(prev 为空),不 wipe(xterm 本就空);reconnect 的
  // 旧 id → "" → 新 id 才判替换。生产路径里 shellAlive 翻 true 必伴随
  // 某个 pane 的 sessionId 变化(setPaneSessionId 原子翻转),故 wipe 不会
  // 漏;其余依赖 shellAlive 的行为(safeFocusOverlay 的 form-element
  // guard、refocus effect、scroll follow)不受影响。
  const prevSessionIdRef = useRef(pane?.sessionId ?? "");
  useEffect(() => {
    const current = pane?.sessionId ?? "";
    const prev = prevSessionIdRef.current;
    if (current !== prev) {
      if (current !== "" && prev !== "") {
        // 本 pane 的 PTY 会话被替换(reconnect / D1 重建)—— 只清本 pane
        const term = termRef.current;
        if (term) {
          // clear/reset 同步执行 —— 用户希望看到旧 buffer 立刻消失
          term.clear();
          term.reset();
        }
        // fit 走 debounce:如果当时正好有 ResizeObserver 在飞,合并即可
        scheduleFit();
        // 新会话就绪 → 焦点拿回 overlay;焦点在 INPUT/TEXTAREA/BUTTON/
        // contenteditable/panel 容器时不抢(见 safeFocusOverlay 实现与
        // 下方 refocus effect)。
        safeFocusOverlay();
      }
      if (current !== "") {
        prevSessionIdRef.current = current;
      }
      // current === "" 是 reconnect 中间态(reconnectShell 清了
      // sessionId)—— 故意不动 ref,保留旧 id,等 "" → 新 id 的对比。
    }
  }, [pane?.sessionId, scheduleFit, safeFocusOverlay]);

  // 重连清屏完成后才向总览公开本代视口，不参与终端写入和解析回执。
  useEffect(() => {
    const term = termRef.current;
    if (term && pane?.sessionId && pane.status === "alive") {
      return registerViewport(pane.id, pane.sessionId, term);
    }
  }, [pane?.id, pane?.sessionId, pane?.status]);

  // —— 用户输入 → overlay 事件链 → writeToShell ——
  // 这是 spec 2026-06-30-ime-input-overlay 的核心实现。
  // 之前 3 轮 (48c8d5d / intermediate / 9a3fde8) 都是 monkey-patch xterm 的
  // 内部状态机,在 macOS WKWebView + 中文 IME 下反复复发,根因是 xterm.js
  // 6.0.0 的 _inputEvent 的 _keyDownSeen gate 错丢 IME pass-through 字符
  // (xtermjs/xterm.js#5887)。本实现让 overlay 完全接管键盘事件,
  // 绕开 xterm 的输入管道,问题不再有复发空间。
  //
  // IME 状态机(2026-07-01 第四次重设计 — 事件驱动,无 timer):
  //   之前 4 轮累积了 imeActive + justEndedComposition + 1.5s idle timer
  //   + 1s synthetic Enter timer + lastEnterAt + bypassKeyCode229 + handleOverlayInput
  //   等一串特化逻辑,中英文处理差异大,real WKWebView bug 反复复发。
  //   根因:用 setTimeout 触发事件本身就是错的方向 — 真机 IME 漏发
  //   compositionend 是 WKWebView NSTextInputClient 的边界问题,而我们
  //   的 overlay 是普通 DOM textarea 走标准 NSTextInputClient → W3C
  //   CompositionEvent 桥接,事件可靠(Alacritty / WezTerm / VSCode terminal
  //   都是纯事件驱动无 timer)。新架构见 src/lib/imeState.ts — 3 态状态机
  //   idle / composing / justCommitted,转换严格只由事件触发。
  useEffect(() => {
    const overlay = overlayRef.current;
    if (!overlay) return;

    // 状态机实例(effect 内闭包,cleanup 时自然释放)
    const imStateRef: { current: ImState } = { current: initialState() };

    // ─── IME stuck 检测(count-based,无 timer)───
    // 真实 WKWebView + macOS 中文 IME 异常状态下漏发 compositionend 时
    // 兜底:composing 状态连续吞 N 次 escape 键(Enter / Backspace / Delete)
    // → 强制 reset 到 idle 并实际处理这个键(写 PTY)。让用户从 stuck
    // 状态恢复,不需要手动 blur 复位。
    //
    // 数 Enter + Backspace + Delete。用户 2026-07-01 真机回归显示 IME
    // 卡在 composing 状态会连续 fire compositionstart(8 次)但不 fire
    // compositionend,这种情况下所有键都被守卫吞 — 包括 Delete / Backspace。
    // 只数 Enter 不够,Delete / Backspace 也得数(阈值同 3,count-based,无 timer)。
    //
    // 不影响正常 pinyin 编辑:pinyin 期间 Backspace 是 IME 内部处理
    // pinyin fragments(逐个字母删),通常 1-2 次就完成,然后 Enter commit
    // 触发 compositionend 清零 stuck counter。
    let stuckEscapeKeyCount = 0;
    const STUCK_ESCAPE_KEY_THRESHOLD = 3;
    const isStuckEscapeKey = (k: string) =>
      k === "Enter" || k === "Backspace" || k === "Delete";
    const resetStuckCounter = () => {
      if (stuckEscapeKeyCount > 0) {
        DBG("IME stuck counter reset", { from: stuckEscapeKeyCount });
        stuckEscapeKeyCount = 0;
      }
    };

    // ─── Same-tick burst dedupe + writeToPty 统一入口 ───
    // Chromium 332913417 — macOS emoji picker(及部分 IME)在用户单次
    // 操作后会同步连续 fire beforeinput(insertText, same-data) 2-3 次。
    // 如果全部写入 PTY,zsh echo 回 xterm.js 时 emoji 会画在相同/相邻
    // cell 上,叠加成 3 段 <ffffffff> tofu box(emoji codepoint 在
    // SF Mono stack 里没有 glyph → fallback 是空方块)。
    //
    // 解决:用 microtask 划 tick 边界 —— 同一 tick 内同 data 的事件
    // 视为一次 burst,第 2 次起 dedupe。Microtask 是天然的 event-loop
    // tick 分界线(Promise.resolve().then 在每次同步代码结束后立即
    // flush,但 macrotask 之前)。所以:
    //   - 同步连发的 3 次 beforeinput('👋')     → dedupe 成 1 次
    //   - 33ms 间隔的 j/k key repeat            → 不同 tick → 全部写入
    //   - composition → beforeinput → compositionend 跨 tick → 不冲突
    //   - 用户真连点 emoji picker 2 次           → 不同 tick → 全部写入
    //
    // tick / lastData 留给 emoji picker dedupe 逻辑使用(imeState.ts 内部
    // 通过 beforeinputWrote 标志处理,无需在 Terminal.tsx 再做 same-tick dedupe —
    // keydown(用户长按 Backspace / Delete)是真机物理按键,不该 dedupe)。
    // 保留这些状态变量供将来扩展。
    let tickId = 0;
    let lastWriteTick = -1;
    let lastWriteData: string | null = null;
    let tickAdvanceScheduled = false;
    const flushTick = () => {
      if (lastWriteTick === tickId) tickId++;
      tickAdvanceScheduled = false;
    };

    // ─── keydown vs input 事件 double-write 防御 ───
    // macOS WKWebView Chinese IME 在 post-commit selection mode 状态
    // 下,user 按 Delete / Backspace / Enter 时会**同时 fire**:
    //   1. keydown 事件 → 我们的 imeState fast path 写字节(\x1b[3~ /\x7f /\r)
    //   2. input 事件 with deleteContent* / insertParagraph → 现有
    //      handleInput 也会写相同字节
    // 不 dedupe 会双删 / 双 Enter。input 事件基于 DOM 变化触发,IME
    // 在 post-commit 模式调整 selection 时会改 textarea value,触发
    // input 事件即便 keydown 已被我们 preventDefault。
    //
    // 解决:keydown write 时记录 performance.now() 到 lastStructuralKeydownTime。
    // handleInput 在写 structural 字节前检查,50ms 内的相同类型 input
    // 视为 keydown 的 mirror,跳过。50ms 覆盖 same-tick 事件(1-5ms)
    // 和 keyboard repeat(30-50ms),不会误吞正常间隔的连续按键。
    // — 非 structural inputType(insertText)不参与 dedupe,英文输入
    //   走 beforeinput 路径,IME 不会重复 fire input(per W3C spec)。
    let lastStructuralKeydownTime = 0;
    const STRUCTURAL_DEDUPE_WINDOW_MS = 50;

    // modal 守卫(Settings 的 .modal-mask / ConfirmDialog 的
    // .confirm-dialog-overlay):modal 打开时焦点可能还留在 overlay 上,
    // 但键盘输入属于 modal —— 所有输入路径都不写 PTY、不 stopPropagation、
    // 不设 __yhHandled,直接放行让事件正常冒泡(modal 挂在 window 的
    // Esc 关闭处理器必须能收到)。review round-3:守卫之前只认 .modal-mask
    // 且只盖 keydown —— ConfirmDialog 弹窗的 Esc 会被写进 PTY,普通可
    // 打印字符走 beforeinput(insertText)也完全绕过守卫。
    const isModalOpen = () => terminalModalOpen(overlay);

    // ─── 软件 key repeat 合成器(WKWebView 兜底)───
    // Tauri 2 的 macOS WKWebView 不把 OS-level key repeat frames 转发到
    // page:长按 j 只有第一个 keydown 落地,vim hjkl 长按光标只动一格
    // (commit 012487e / caf94ef 调查记录;WebView2Feedback#4810 同类)。
    // 首个 printable keydown 走自然路径(keydown → beforeinput → 写 PTY)
    // 并启动合成器;500ms 后若键仍按住,合成器以 33ms tick 补写。
    //
    // caf94ef(xterm.js 输入时代)曾因 modifier + 中文 IME edge case 被
    // revert(0103cc4),本版对应的防御:
    //   - 只在 imState === "idle" 时启动 / 补写;compositionstart → stopAll
    //   - held 键遇到 ctrl/meta/alt 介入 → 停合成、事件放行
    //   - keyup / window blur / overlay blur / 组件卸载 → 停止
    //   - 只覆盖 printable 单字符(hjkl / w / b / x 等 vim 移动键都是)
    //
    // 平台门控(Windows 移植 Phase 3b):createKeyRepeatManager 在非 macOS
    // 返回同形 no-op(WebView2/Chromium 原生转发 key repeat,合成器会
    // 双写);macOS 返回真实 KeyRepeatManager,下方整条事件链逐字节不变。
    const keyRepeat = createKeyRepeatManager({
      write: (key) => {
        // 守卫命中必须直接 stopAll(不能仅 return),否则 timer 留存会在
        // 恢复焦点 / 关弹窗 / 切回 tab 后继续狂吐字符。
        if (
          isModalOpen() ||
          imStateRef.current.kind !== "idle" ||
          document.activeElement !== overlay ||
          document.hidden ||
          (typeof document.hasFocus === "function" && !document.hasFocus()) ||
          overlay.closest("[hidden]") !== null
        ) {
          keyRepeat.stopAll();
          return;
        }
        DBG("repeat tick write");
        writeToPty(key, { onError: () => keyRepeat.stopAll() });
      },
    });

    const handleKeyDown = (e: KeyboardEvent) => {
      // 有打开的 modal(Settings 等)时不向 PTY 写入、不 stopPropagation、
      // 不设 __yhHandled —— 直接放行让事件正常冒泡:焦点可能还留在
      // overlay 上,但按键(如 Esc 关弹窗)属于 modal,modal 挂在 window
      // bubble 阶段的 keydown 必须能收到(review round-2:守卫放在两个
      // 监听的公共路径上,window 层守卫盖不住 overlay 直连路径)。
      if (isModalOpen()) {
        keyRepeat.stopAll();
        return;
      }
      // 防双发:window-level capture listener(下面挂的那个)已经处理过
      // 这个事件就跳过 — 否则 WKWebView 真机上 Enter/Delete 会发 2 遍。
      if ((e as unknown as { __yhHandled?: boolean }).__yhHandled) return;

      // Windows Ctrl+V / Ctrl+Shift+V 与 macOS ⌘V 一样交给原生 paste
      // 事件。keydown 异步 readText 会让后按的 Enter 先到，失焦后仍写旧 pane。
      const clipAction = windowsClipboardCombo(e, hasXtermSelection(termRef.current));
      if (clipAction === "paste") {
        keyRepeat.stopAll();
        e.stopPropagation(); // 不交给 xterm 再编码，也不取消浏览器默认粘贴
        return;
      }
      if (clipAction === "copy") {
        // 有选区时绝不能把复制键编码为人工 Ctrl+C。缺少写剪贴板 API
        // 时保留浏览器默认 copy，让下方 handleCopy 提供选区文本。
        keyRepeat.stopAll();
        e.stopPropagation();
        if (typeof navigator.clipboard?.writeText !== "function") return;
        e.preventDefault();
        const text = termRef.current?.getSelection() ?? "";
        if (text) {
          void navigator.clipboard.writeText(text).catch(() => {
            toast.warning(t("copyFailed"));
          });
        }
        return;
      }

      // ─── 合成 repeat:held 键的后续 keydown 与跨键止损 ───
      // 仅对当前 held 键且无 modifier/IME 干扰的原生 repeat=true 帧做抑制;
      // 其他任何按键(Meta/Ctrl/Alt/Shift/Backspace/Enter/Esc/丢失 keyup 后
      // 的同键新按 repeat=false)一律立即 stopAll,防止 macOS AppKit 丢 keyup
      // 导致单字符 30Hz 无限连发。
      if (keyRepeat.isHeld(e.key, e.code)) {
        if (
          e.repeat &&
          !e.ctrlKey &&
          !e.metaKey &&
          !e.altKey &&
          !e.isComposing &&
          imStateRef.current.kind === "idle" &&
          e.keyCode !== 229
        ) {
          e.preventDefault();
          e.stopPropagation();
          return;
        }
        keyRepeat.stopAll();
      } else {
        keyRepeat.stopAll();
      }

      // App.tsx 的全局热键 dispatcher 与 reloadBlocker 都在 window
      // capture 阶段跑,对命中的 app chord 调 preventDefault。已
      // preventDefault 的事件不再进 PTY:macOS 上这些 chord 本来就会因
      // metaKey 在 encodeKey 入口 passthrough(行为等价);Windows 上防
      // Ctrl+Shift+T / Ctrl+Alt+← 等应用热键被 encodeKey 编成 control
      // byte(\x14 / \x1b[D)泄漏进 PTY。
      //
      // 注意(v2.1.9 修正):注册顺序并非「App 先」—— React 子组件
      // effect 先 flush,本 handler(window capture)先于 App 的
      // dispatcher 注册,同节点同阶段按注册序触发,所以 App 的
      // preventDefault 永远晚于本守卫,defaultPrevented 对 App chord
      // 来不及生效。它只是对其他来源(如 reloadBlocker,注册更早)
      // 的兜底;App chord 由下面的平台守卫兜住。
      if (e.defaultPrevented) return;
      // Windows(2026-08-29 真机修复):Ctrl+Shift 是应用热键 chord
      // (platform.ts),绝不允许落进 PTY —— encodeKey 会把
      // Ctrl+Shift+D 编成 \x04(EOT,pwsh 空行收到直接退出 →
      // 「分屏后窗格假死」)、Ctrl+Shift+S 编成 \x13(XOFF,输出冻结)。
      // 只 return、不 preventDefault/stopPropagation:事件继续传给
      // App 的 dispatcher 执行对应动作。macOS 的 ⌘ chord 由 encodeKey
      // 的 metaKey passthrough 天然挡住;裸 Ctrl+letter(无 Shift)
      // 不受本守卫影响,照旧透传(SIGINT 等语义)。守卫放在 keyRepeat
      // 块之后:held 键遇 modifier 的停合成逻辑需要对这类组合键照常
      // 执行(macOS 现状;Windows 的 keyRepeat 是 no-op)。
      //
      // 2026-09-11(M6):只吞**应用级** Ctrl+Shift 热键(isWindowsAppChord,
      // 与 App.tsx 主闸的键集一一对应),不再一刀切吞掉整类 Ctrl+Shift ——
      // 其余 Ctrl+Shift+letter 照常透传为 control byte,与 macOS 一致
      // (readline 的 Ctrl+Shift+A/E/K/U 等恢复)。新增应用热键时同步
      // platform.ts::WINDOWS_APP_CHORD_KEYS。
      if (isWindowsAppChord(e)) return;

      // Windows alt-chord(Ctrl+Alt+←/→/↑/↓,pane 导航 / tab 重排,
      // platform.ts::appAltModifierPressed)同样不能落进 PTY:encodeKey 在
      // Ctrl/Alt 处理**之前**无条件把方向键编成 `\x1b[D` 等(terminalKeys.ts),
      // 只 return 交给 App / TabStrip 的 handler 执行。macOS 的 ⌘⌥ chord 由
      // encodeKey 顶部的 metaKey passthrough 天然挡住,Windows 无等价保护。
      // 只挡方向键:AltGr 在 Windows 也是 Ctrl+Alt,但产出可打印字符,不能吞。
      if (
        isWindowsHost() &&
        e.ctrlKey &&
        e.altKey &&
        (e.key === "ArrowLeft" ||
          e.key === "ArrowRight" ||
          e.key === "ArrowUp" ||
          e.key === "ArrowDown")
      ) {
        return;
      }

      const evt: ImEvent = {
        type: "keydown",
        key: e.key,
        code: e.code,
        isComposing: e.isComposing,
        modifiers: { ctrl: e.ctrlKey, meta: e.metaKey, alt: e.altKey },
      };
      const decision = decide(imStateRef.current, evt);

      // ─── IME stuck 检测 ───
      // composing 状态连续吞 N 次 escape 键(Enter / Backspace / Delete),
      // 说明 IME 没正常 fire compositionend 卡死了 — 强制 reset 到 idle
      // 并实际处理这个键(写 PTY)。让用户从 stuck 状态恢复,不需要手动
      // blur 复位。
      //
      // 数 Enter + Backspace + Delete(见上面 stuckEscapeKeyCount 注释)。
      // 用户 2026-07-01 真机回归:IME 卡在 composing 状态会连续 fire
      // compositionstart(8 次)但不 fire compositionend,所有键都被守卫吞
      // — 包括 Delete / Backspace。只数 Enter 不够,Delete / Backspace
      // 也得数(阈值同 3,count-based,无 timer)。
      // count-based,无 timer。
      let activeDecision = decision;
      if (
        decision.action === "swallow" &&
        imStateRef.current.kind === "composing" &&
        isStuckEscapeKey(e.key)
      ) {
        stuckEscapeKeyCount++;
        if (stuckEscapeKeyCount >= STUCK_ESCAPE_KEY_THRESHOLD) {
          DBG("IME stuck detected: force reset to idle + process key", {
            threshold: STUCK_ESCAPE_KEY_THRESHOLD,
            key: e.key,
            isComposing: e.isComposing,
          });
          imStateRef.current = { kind: "idle", lastData: "", hasUserActivity: true };
          stuckEscapeKeyCount = 0;
          // 重新 decide,此时 state 是 idle,key 会走 passthrough 路径
          activeDecision = decide(imStateRef.current, evt);
          // 立即处理这个 key(writeAndDispatch 带 dedupe,二次进入会被 dedupe)
          const fallback = encodeKey({
            key: e.key,
            code: e.code,
            keyCode: e.keyCode,
            ctrlKey: e.ctrlKey,
            altKey: e.altKey,
            shiftKey: e.shiftKey,
            metaKey: e.metaKey,
            isComposing: e.isComposing,
          });
          if (fallback.kind === "send") {
            e.preventDefault();
            e.stopPropagation();
            // stuck reset 路径不走 dedupe — 用户按多次 Backspace / Delete 想
            // 逃出 IME 卡死,每次都是独立按键,每个都该写 PTY。
            // — 同样标记 structural keydown 时间,防止 input 事件双写
            lastStructuralKeydownTime = performance.now();
            writeToPty(fallback.data);
          }
          return;
        } else {
          imStateRef.current = decision.nextState;
          // structural key(Enter/Backspace/Delete)在 composing 状态被 swallow
          // 也需要标记 lastStructuralKeydownTime,让后续 input 事件
          // (insertParagraph / deleteContent*)被 structural dedupe catch
          // (2026-07-02 修 1st Enter 漏写 \r bug:stuck detection 分支
          // 也处理 swallow,不能漏掉 timestamp 设置)。
          if (isStuckEscapeKey(e.key)) {
            lastStructuralKeydownTime = performance.now();
          }
          return;
        }
      } else if (decision.action === "swallow") {
        // 非 escape 键(字符键)在 composing 中被吞,正常 swallow
        imStateRef.current = decision.nextState;
        // structural key(Enter/Backspace/Delete)在 justCommitted 被 swallow
        // (1st Enter IME 同步 keydown、composing pinyin 编辑期 Backspace 等)
        // 也需要标记 lastStructuralKeydownTime,让后续 input 事件(insertParagraph
        // / deleteContent*)被 structural dedupe catch(2026-07-02 修 1st Enter
        // 漏写 \r bug:1st Enter keydown swallow 不设 dedupe timestamp,input
        // 接着 fire → switch 写 \r → 跟 iTerm2 行为不一致)。
        if (isStuckEscapeKey(e.key)) {
          lastStructuralKeydownTime = performance.now();
        }
        return;
      } else {
        // 非 swallow → 清 stuck counter
        resetStuckCounter();
      }

      if (activeDecision.action === "write") {
        // state machine 已经判断这个 keydown 写字节:可能是
        //   - justComitted + 2nd+ Enter(无 modifier)→ 写 \r
        //   - justComitted + Backspace/Delete(无 modifier)→ 写 \x7f/\x1b[3~
        // 1st Enter in justComitted(isFirstEnter=true)走 swallow 路径,不会
        // 到达这里(IME 同步 fire 的 keydown 被吞,跟 iTerm2 / WezTerm 一致)。
        e.preventDefault();
        e.stopPropagation();
        // 不走 dedupe:Enter 是离散事件,连续 Enter 应该全部写 \r
        // (rapid Enter 兜底,Safari order 下 2 个 Enter 都该 work)。
        // emoji picker 抖动是 beforeinput 同步连发,跟 keydown 不同源。
        // — 标记 keydown 写了 structural 字节,让 handleInput 跳过
        //   同一 IME 周期的 input 事件(WKWebView post-commit 模式下
        //   IME 同步 fire input 事件,会双写)。
        lastStructuralKeydownTime = performance.now();
        writeToPty(activeDecision.data!);
        imStateRef.current = activeDecision.nextState;
        return;
      }

      // passthrough:状态转 nextState(justCommitted → idle),然后让
      // encodeKey 处理事件。非 Enter / 非 Backspace / 非 Delete 的 keydown
      // (比如方向键、Escape、字母键)走这条路径。
      imStateRef.current = activeDecision.nextState;

      // ─── keyCode 229 universal IME signal 兜底 ───
      // W3C UI Events spec:"If an Input Method Editor is processing key
      // input and the event is keydown, return 229"。所有浏览器都遵守,
      // 覆盖 Doubao / Sogou 英文模式 fire 229 的场景(xterm.js #5887)。
      // 仅对独立手动 Ctrl+C 放行,确保写域隔离态下可始终手动 Ctrl+C 解除。
      const manualCtrlC = isManualCtrlCEvent(e);
      if (e.keyCode === 229 && !manualCtrlC) {
        return;
      }

      DBG("overlay keydown", {
        isComposing: e.isComposing,
        target: (e.target as HTMLElement | null)?.tagName,
        imState: imStateRef.current.kind,
      });
      const result = encodeKey({
        key: e.key,
        code: e.code,
        keyCode: e.keyCode,
        ctrlKey: e.ctrlKey,
        altKey: e.altKey,
        shiftKey: e.shiftKey,
        metaKey: e.metaKey,
        isComposing: e.isComposing,
      });
      if (result.kind === "send") {
        e.preventDefault();
        e.stopPropagation();
        // keydown encodeKey 路径不走 dedupe — 用户长按 Backspace / Delete
        // 是多个独立物理按键,每个都该写 PTY。dedupe 只为 emoji picker
        // beforeinput 同步连发设计,见 writeAndDispatch 注释。
        const manualCancel = result.data === "\x03" && manualCtrlC;
        writeToPty(result.data, { intent: manualCancel ? "manual_cancel" : undefined });
      }
      // "passthrough" → 让浏览器 / beforeinput 自己处理
      //
      // 首个 printable keydown → 启动合成 repeat 兜底(WKWebView 不转发
      // OS repeat 帧,见 keyRepeat.ts 头注释)。只在 idle 状态且非重复帧
      // (!e.repeat) 启动,防止 stopAll 后迟到的 repeat=true 帧重武装合成器。
      if (
        result.kind === "passthrough" &&
        !e.repeat &&
        e.key.length === 1 &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.altKey &&
        !e.isComposing &&
        imStateRef.current.kind === "idle"
      ) {
        keyRepeat.start(e.key, e.code);
      }
    };

    const handleBeforeInput = (e: InputEvent) => {
      // modal 打开时不写 PTY(同 handleKeyDown 的 isModalOpen 守卫):
      // 普通可打印字符走 beforeinput(insertText) → decide → writeToPty,
      // 不经过 keydown 路径,守卫必须盖到这里(review round-3)。早退不
      // 推进 state,与 keydown 守卫一致;composition 链路仍由
      // compositionstart/end handler 推进,不会把状态机卡在 composing。
      if (isModalOpen()) {
        keyRepeat.stopAll();
        return;
      }
      if (e.isComposing || e.inputType !== "insertText") {
        keyRepeat.stopAll();
      }
      const evt: ImEvent = {
        type: "beforeinput",
        inputType: e.inputType,
        data: e.data ?? "",
        isComposing: e.isComposing,
      };
      // 浏览器有时还会发带正文的输入事件；诊断只记录类型和状态。
      DBG("overlay beforeinput", {
        inputType: e.inputType,
        isComposing: e.isComposing,
        state: imStateRef.current.kind,
      });
      const decision = decide(imStateRef.current, evt);

      if (decision.action === "noop") {
        // composing + preedit fragment / composing + delete 等:no-op
        // — 2026-07-02 修复:noop action 也要更新 state。state 推进是 state
        //   machine 决定的(例如 composing + insertText(isComposing=true)→ noop
        //   但 state 不变;composing + insertText(isComposing=false)→ 走
        //   write 分支,这里不进 noop)。Terminal.tsx 不能"忘记"采纳
        //   nextState,否则后续事件会基于错误的 state 做判断。
        imStateRef.current = decision.nextState;
        return;
      }

      if (decision.action === "write" && decision.data) {
        e.preventDefault();
        e.stopPropagation();
        // ─── Same-tick burst dedupe(Chromium 332913417)───
        // 注意:dedupe 时**不**更新 state,这样 compositionend 仍能看到
        // beforeinputWrote=false → 写出 commit 文本(典型 case:连打
        // "hello" 时 2nd "l" 的 beforeinput 被 dedupe,但 2nd "l" 的
        // compositionend 仍然写 "l",避免 double-fire 同时不丢字符)。
        if (lastWriteData === decision.data && lastWriteTick === tickId) {
          DBG("overlay beforeinput dedupe (same-tick burst)");
          return;
        }
        lastWriteData = decision.data;
        lastWriteTick = tickId;
        if (!tickAdvanceScheduled) {
          tickAdvanceScheduled = true;
          Promise.resolve().then(flushTick);
        }
        writeToPty(decision.data);
        imStateRef.current = decision.nextState;
        return;
      }

      // 注:writeAndDispatch 在 keydown 路径被 bypass 防止长按误吞,
      // 这里我们让 beforeinput 走 writeToPty 也保留原始行为(emoji picker
      // dedupe 由 nextState 推进 + lastWriteTick 检测在 handleBeforeInput
      // 内部自行处理,见 onBeforeInput 决策)。但实际上 emoji picker 抖动
      // 已在 imeState.ts 内部通过 state.beforeinputWrote 标记防 double-write,
      // 不需要在 Terminal.tsx 再加 dedupe。

      // passthrough:让 beforeinput 路径处理(主要给 idle + 非 insertText)
      imStateRef.current = decision.nextState;
    };

    // ─── input 事件 handler(2026-07-02 加,绕过 macOS WKWebView IME 拦截)───
    // 背景:macOS Chinese IME 在 commit 后进入"post-commit selection mode",
    // 会吞掉用户后续的 Backspace/Delete/Enter(用来做"清候选"等内部操作),
    // 用户需要按 3 次才能真正让 keydown 到达 textarea。但 `input` 事件是基于
    // textarea DOM 值变化触发的,IME 状态干扰不了它。`inputType` 精确描述动作
    // (insertText / deleteContentBackward 等),所以用 input 事件 + inputType
    // 作为 keydown 的 fallback,绕过 IME 拦截。
    //
    // xterm.js 5887 / CodeMirror 6 / Slate 都用这个方案。
    const handleInput = (e: InputEvent) => {
      // modal 打开时不写 PTY(同 handleKeyDown 的 isModalOpen 守卫):
      // Enter 经 input(insertParagraph)、Delete 经 input(deleteContent*)
      // 这条 fallback 路径同样要挡住(review round-3)。
      if (isModalOpen()) return;
      // ─── composing state 守卫(2026-07-02 真机回归加) ───
      // macOS WKWebView Chinese IME 用户的 Enter 触发(中文 commit 后执行
      // 命令)走 input event with insertParagraph,e.isComposing=false 但
      // state.kind 还是 "composing"(因为 IME 没有 fire compositionend 或
      // insertText)。之前守卫 `e.isComposing && state === composing` 漏
      // 这种情况,直接写 \r 到 PTY,导致"中文没 commit 但命令执行了"。
      //
      // 修复:composing state 下 input handler 不写任何 structural byte。
      // 含义:composing 表示 IME 还在 processing 用户的输入,用户的键不是
      // 终端命令。让 IME 先 commit(compositionend / insertText 触发 state →
      // justCommitted / idle),再处理用户的键。
      //
      // — 不影响 idle 路径:state=idle 时不会进这个守卫
      // — 不影响 justCommitted 路径:state=justCommitted 时不会进这个守卫
      //   (Delete / Enter fast path 在 justCommitted 工作正常,1 次生效)
      // — 不影响 pinyin 编辑:active pinyin 时 input event 也走这个守卫,
      //   但 IME 自己处理(通过 compositionupdate),input handler 不写 PTY
      if (imStateRef.current.kind === "composing") return;

      // ─── justCommitted state 守卫(2026-07-02 真机回归加) ───
      // macOS WKWebView Chinese IME 在 commit 之后,beforeinput 已经被
      // state machine 处理了(写 + 状态推进),但 IME 会再 fire 一个 input
      // event 同样类型 + data:
      //   - IME commit 写字符后,beforeinput(insertText, "你好") 写 + state→justCommitted;
      //     接着 IME fire input(insertText, "你好") → 重复写,double-fire
      //
      // 修复:justCommitted 状态下 input(insertText) 不再写 PTY。state
      // machine 已经在 beforeinput 路径上写过了,input event 是 duplicate,跳过。
      // — convert / pass-through 模式都走 beforeinput 写,input 路径不再写,
      //   避免 double-write(无论 IME 转换还是不转换)
      // — 不影响 structural inputType(后面 structural 守卫继续用 timestamp
      //   dedupe,因为 keydown 路径在 justCommitted 写字节后可能 fire input
      //   同步事件,需要 dedupe)
      if (imStateRef.current.kind === "justCommitted") {
        // 仍然让 structural keydown/input 镜像走 timestamp dedupe
        // (keydown fast path 写完后 IME 可能 fire input 同步事件,需要
        // 50ms 时间窗内 dedupe)。insertText 这种"已写过"的走立即跳过
        // (2026-07-02 fix:beforeinput 路径写过,input 路径是 duplicate)。
        // insertParagraph 不在这里 skip:让下面的 structural dedupe
        // 通过 lastStructuralKeydownTime 统一处理(2026-07-02 fix:1st
        // Enter keydown swallow 时也设 timestamp,让 input 同步事件被
        // dedupe catch;IME 吞 keydown 的场景则没 timestamp,input 走
        // switch 写 \r 当 fallback,跟 iTerm2 一致)。
        if (e.inputType === "insertText") {
          DBG("input dedupe: justCommitted + insertText 已被 beforeinput 处理");
          return;
        }
        // 其他 inputType(包括 insertParagraph)继续走下面的 timestamp dedupe 逻辑
      }

      // insertCompositionText 是 IME 内部事件,让 beforeinput 路径处理
      // (state machine 已经处理,input 路径重复写会产生垃圾数据 — 比如真机
      // 看到的 "\n" 出现在 pinyin 之前)。所有字符插入(中文/英文)都走
      // beforeinput,input 路径只处理 delete / insertParagraph 这种 input 事件。
      if (e.inputType === "insertCompositionText") return;

      // ─── keydown fast path double-write 防御 ───
      // macOS WKWebView Chinese IME post-commit selection mode 下,
      // keydown fast path(imeState 写 \x1b[3~ /\x7f /\r)之后 IME 会
      // 同步 fire input 事件 with 相同 inputType。input 事件基于 DOM
      // 变化触发,IME 在 selection 调整时会改 textarea value,即便我们
      // 在 keydown 上 preventDefault,input 事件仍可能 fire。
      //
      // 50ms 时间窗内同 structural inputType 视为 keydown 的镜像,跳过。
      // — 不影响 insertText:正常英文输入不参与 dedupe(per W3C spec,
      //   preventDefault'd beforeinput 不会触发 input 事件)。
      // — 不影响 emoji picker:emoji 走 beforeinput + 自己的 dedupe。
      const isStructuralInputType =
        e.inputType.startsWith("delete") ||
        e.inputType === "insertParagraph" ||
        e.inputType === "insertLineBreak";
      if (
        isStructuralInputType &&
        performance.now() - lastStructuralKeydownTime <= STRUCTURAL_DEDUPE_WINDOW_MS
      ) {
        DBG("input dedupe: keydown fast path already wrote structural byte", {
          inputType: e.inputType,
          deltaMs: Math.round(performance.now() - lastStructuralKeydownTime),
        });
        return;
      }

      DBG("input (after dedupe): dispatching", { inputType: e.inputType });

      switch (e.inputType) {
        case "insertText":
          // 字符插入(英文等)
          if (e.data) {
            e.preventDefault();
            writeToPty(e.data);
          }
          break;
        case "deleteContentBackward":
          // Backspace(删除光标前一个字符)
          e.preventDefault();
          writeToPty("\x7f");
          break;
        case "deleteContentForward":
          // Delete(删除光标后一个字符)
          e.preventDefault();
          writeToPty("\x1b[3~");
          break;
        case "deleteWordBackward":
          // Ctrl/Opt+Backspace(删除一个词)
          e.preventDefault();
          writeToPty("\x17");
          break;
        case "deleteWordForward":
          // Ctrl/Opt+Delete(删除后面一个词)
          e.preventDefault();
          writeToPty("\x1b[1;3P");
          break;
        case "insertLineBreak":
          // Shift+Enter(插入换行,不是执行命令)
          e.preventDefault();
          writeToPty("\n");
          break;
        case "insertParagraph":
          // Enter(执行命令)
          e.preventDefault();
          writeToPty("\r");
          break;
        case "deleteHardLineBackward":
        case "deleteSoftLineBackward":
          // Cmd+Backspace(删除整行)
          e.preventDefault();
          writeToPty("\x15");
          break;
        case "deleteHardLineForward":
          // Cmd+Delete(删除后面整行)
          e.preventDefault();
          writeToPty("\x1b[K");
          break;
        // 其他 inputType(insertFromPaste, historyUndo 等)不在 PTY 范围,忽略
      }
    };

    const handleCompositionStart = (_e: CompositionEvent) => {
      // IME 开始合成 → 停掉 key repeat 合成器(caf94ef revert 的 IME
      // edge case 防御:pinyin 预编辑期间不向 PTY 补写字符)
      keyRepeat.stopAll();
      const decision = decide(imStateRef.current, { type: "compositionstart" });
      imStateRef.current = decision.nextState;
      DBG("IME composition START (state machine)", {
        action: decision.action,
        state: imStateRef.current.kind,
      });
      if (decision.action === "noop") {
        DBG("IME composition START — post-commit 窗口内,IME 自动 fire,忽略");
        return;
      }
      DBG("IME composition START (overlay)", {
        imState: imStateRef.current.kind,
      });
    };

    const handleCompositionUpdate = (e: CompositionEvent) => {
      keyRepeat.stopAll();
      const decision = decide(imStateRef.current, {
        type: "compositionupdate",
        data: e.data,
      });
      imStateRef.current = decision.nextState;
      // compositionupdate 是 IME 正常响应的信号,清 stuck counter
      // (否则 pinyin 编辑期间多次 Backspace 会误触发 stuck reset)
      resetStuckCounter();
    };

    const handleCompositionEnd = (e: CompositionEvent) => {
      keyRepeat.stopAll();
      const decision = decide(imStateRef.current, {
        type: "compositionend",
        data: e.data,
      });
      imStateRef.current = decision.nextState;
      DBG("IME composition END (state machine)", {
        action: decision.action,
        state: imStateRef.current.kind,
      });
      resetStuckCounter();
      if (decision.action === "write" && decision.data) {
        // compositionend 不走 writeAndDispatch dedupe — dedupe 是为
        // beforeinput 重复 fire 设计的(compositionend 不会同步连发,
        // 跟 beforeinput 不是同一事件源)。如果 compositionend 也 dedupe,
        // "hello" 里 2nd "l" 的 compositionend 会因 beforeinput 写过 "l"
        // 而被误丢。
        // modal 打开时不写 PTY(modal 期间的 IME commit 也被挡,review
        // round-3),但 state 已在上面正常推进 —— 否则 modal 期间开始的
        // composition 会把状态机留在 composing,关 modal 后 keydown 全被吞。
        if (!isModalOpen()) {
          writeToPty(decision.data);
          DBG("IME composition END (overlay) — wrote composed text");
        }
      } else {
        DBG("IME composition END (overlay) — passthrough (no write)", {});
      }
    };

    // capture 阶段确保我们在浏览器默认行为之前处理
    overlay.addEventListener("keydown", handleKeyDown, { capture: true });
    overlay.addEventListener("beforeinput", handleBeforeInput as EventListener, {
      capture: true,
    });
    overlay.addEventListener("input", handleInput as EventListener);
    overlay.addEventListener("compositionstart", handleCompositionStart);
    overlay.addEventListener("compositionupdate", handleCompositionUpdate);
    overlay.addEventListener("compositionend", handleCompositionEnd);

    // ─── 合成 repeat 的停止信号 ───
    // keyup:停对应键;macOS 下 Meta 键按住时释放字母键不会派发字母 keyup,
    // 放开 Meta 时也必须全清兜底。overlay + window capture 双挂防止焦点
    // 被 xterm-helper-textarea 抢走时漏收 keyup。
    const handleKeyUp = (e: KeyboardEvent) => {
      if (e.key === "Meta") {
        keyRepeat.stopAll();
      } else {
        keyRepeat.stop(e.key, e.code);
      }
    };
    overlay.addEventListener("keyup", handleKeyUp, { capture: true });
    window.addEventListener("keyup", handleKeyUp, { capture: true });
    // 切窗 / 切标签 / 原生面板 / 鼠标点击 / 右键菜单 / 粘贴均立即停合成;
    // macOS 全屏 Space 切换或窗口隐藏时 activeElement 仍停在 overlay(不发 overlay blur),
    // 若当时处于 IME composing / justCommitted,必须在 window blur / pagehide / hidden 时同步复位 IME 状态机。
    const resetImeOnFocusLoss = () => {
      keyRepeat.stopAll();
      resetStuckCounter();
      imStateRef.current = decide(imStateRef.current, { type: "blur" }).nextState;
    };
    const handleStopRepeat = () => keyRepeat.stopAll();
    const handleVisibilityChange = () => {
      if (document.hidden) resetImeOnFocusLoss();
    };
    window.addEventListener("blur", resetImeOnFocusLoss);
    window.addEventListener("pagehide", resetImeOnFocusLoss);
    window.addEventListener("mousedown", handleStopRepeat, { capture: true });
    window.addEventListener("contextmenu", handleStopRepeat, { capture: true });
    document.addEventListener("visibilitychange", handleVisibilityChange);
    window.addEventListener("paste", handleStopRepeat, { capture: true });

    // ─── IME 状态机兜底:overlay 失焦时强制重置(事件驱动,非 timer) ───
    // 极端场景:composition 已 start 但用户切走焦点 / 关窗 / 杀进程
    // → compositionend 可能不会 fire → state 卡在 composing / justCommitted
    // → 所有 keydown 被吞掉 → terminal 假死。overlay blur 时把整个
    // IME 状态机恢复到 idle,避免下次 composition 开始时残留数据污染。
    //
    // 这是事件驱动的兜底(blur 是事件),不是 timer 兜底。WKWebView
    // textarea 的 compositionend 在普通 DOM textarea 路径下可靠 —
    // 我们依赖事件链,只在用户主动失焦时强制 reset。
    const handleOverlayBlur = () => {
      const oldState = imStateRef.current;
      resetImeOnFocusLoss();
      if (oldState.kind !== "idle") {
        DBG("overlay blur: IME 状态机强制 reset", {
          from: oldState.kind,
          to: imStateRef.current.kind,
        });
      }
    };
    overlay.addEventListener("blur", handleOverlayBlur);

    // —— WKWebView 兜底:window-level capture keydown ——
    // 现象(WKWebView 真机):Enter / Delete 在 <textarea rows={1} value="">
    // 上的 keydown 不 fire,但普通字符经 beforeinput 还能写。WKWebView
    // 在单行受控 textarea 上把 Enter/Delete 的 keydown 内部消费掉了,
    // 不到 overlay 的 listener。
    //
    // 兜底方案:同时在 window 上挂 capture-phase keydown。覆盖三种
    // 焦点情况,缺一不可(中文 IME / macOS 简拼 IME 真机场景下,
    // xterm.js 经常抢焦点到它的 .xterm-helper-textarea):
    //   1. overlay 是 activeElement:正常处理
    //   2. .xterm-helper-textarea 是 activeElement(xterm.js 抢了):
    //      抢回 overlay 焦点 + 处理事件。否则 Enter/Delete 在
    //      .xterm-helper-textarea 上落到 xterm.js 内部,我们的 overlay
    //      收不到 — 这是用户 2026-07-01 报告"中文 delete return 按键
    //      不能用"的根因
    //   3. body 或其他非表单元素:activeElement 不是 overlay 时不拦
    //      (避免劫持 Chat composer 等其他组件)
    //
    // 注:capture phase 顺序是 window → ... → target,所以 window 的
    // listener 先于 overlay 的 listener 跑。为避免双发,我们用
    // `e.__yhHandled` flag(挂在事件对象上)标记已经处理过:window 处理
    // 后设 flag,overlay listener 看到 flag 就跳过;反过来同理。
    // 用 stopImmediatePropagation 也行,但那样会破坏 React 自己的
    // synthetic event dispatch;flag 方式更克制。
    const handleWindowKeyDown = (e: KeyboardEvent) => {
      // 有打开的 modal(Settings / ConfirmDialog 等)时不向 PTY 写入:
      // 焦点可能还留在 overlay 上,但按键(如 Esc 关弹窗)属于 modal,
      // 这里直接放行,避免 \x1b 先被写进 PTY(review low)。handleKeyDown
      // 本体也有同一守卫(overlay 直连路径不经过这里);window 层保留是
      // 为了在 modal 打开时不做 xterm 焦点抢回、不设 __yhHandled。
      if (isModalOpen()) {
        keyRepeat.stopAll();
        return;
      }
      const ae = document.activeElement;
      // body / 其他组件:不拦
      if (ae === overlay) {
        // 正常路径
      } else if (ae instanceof HTMLElement && ae.classList.contains("xterm-helper-textarea")) {
        if (!containerRef.current?.contains(ae)) return;
        // xterm.js 抢焦点 → 抢回 overlay 后再处理(中文 IME 真机场景)
        overlay.focus();
      } else {
        // Chat composer / Settings / dialog 等,不拦
        return;
      }
      // 如果已经在 capture chain 上被我们处理过,跳过 — 避免双发
      if ((e as unknown as { __yhHandled?: boolean }).__yhHandled) return;
      handleKeyDown(e);
      (e as unknown as { __yhHandled?: boolean }).__yhHandled = true;
    };
    window.addEventListener("keydown", handleWindowKeyDown, { capture: true });

    DBG("overlay event listeners installed");

    return () => {
      overlay.removeEventListener("keydown", handleKeyDown, { capture: true });
      overlay.removeEventListener("beforeinput", handleBeforeInput as EventListener, {
        capture: true,
      });
      overlay.removeEventListener("input", handleInput as EventListener);
      overlay.removeEventListener("compositionstart", handleCompositionStart);
      overlay.removeEventListener("compositionupdate", handleCompositionUpdate);
      overlay.removeEventListener("compositionend", handleCompositionEnd);
      overlay.removeEventListener("keyup", handleKeyUp, { capture: true });
      window.removeEventListener("keyup", handleKeyUp, { capture: true });
      window.removeEventListener("blur", resetImeOnFocusLoss);
      window.removeEventListener("pagehide", resetImeOnFocusLoss);
      window.removeEventListener("mousedown", handleStopRepeat, { capture: true });
      window.removeEventListener("contextmenu", handleStopRepeat, { capture: true });
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      window.removeEventListener("paste", handleStopRepeat, { capture: true });
      keyRepeat.stopAll();
      overlay.removeEventListener("blur", handleOverlayBlur);
      window.removeEventListener("keydown", handleWindowKeyDown, { capture: true });
      // 不需要清理 timer — 新架构完全事件驱动,无 setTimeout
      DBG("overlay event listeners removed");
    };
  }, [writeToPty]);

  // —— mouse / wheel / contextmenu 事件转发到 xterm canvas ——
  // Overlay 在 z-index: 10 覆盖整个 terminal-body,接收 pointer events
  // (CSS pointer-events: auto 是默认的,因为我们要让 overlay focus 收键盘)。
  // 但 xterm 的 selection / scrollback / 右键菜单是绑在 .xterm-screen 上的,
  // 不转发的话用户没法选区 / 滚动 / 弹右键菜单。
  //
  // 转发策略(spec §3):
  //   - mousedown / mousemove / mouseup:合成 MouseEvent 派发到 .xterm-screen
  //   - wheel:同 mousedown,但派发后 preventDefault 阻止页面滚动
  //   - contextmenu:同 mousedown,不 preventDefault,让浏览器弹原生菜单
  //
  // 合成事件的 clientX / clientY 跟原事件一样,这样 xterm 的 getBoundingClientRect
  // 计算的 cell 坐标会跟直接点击 xterm canvas 完全一致。
  useEffect(() => {
    const overlay = overlayRef.current;
    if (!overlay) return;

    // isDragging:从 mousedown 到 mouseup 之间转发 mousemove,
    // 避免大量没用的 mousemove 事件(浏览器一帧可能 60+ 次)
    let isDragging = false;

    const getScreenEl = (): HTMLElement | null => {
      // 委派到 safeGetXtermScreen(导出 helper,可单测)。
      return safeGetXtermScreen(termRef.current);
    };

    // Round-69 FIX(2026-07-06):tmux / screen / vim / less 等 TUI 用
    // DECSET 1000/1002/1003 (mouse-tracking) 时,overlay 架构下
    // xterm.js 的 MouseService.sendEvent 不 fire(round-3 patch 验证:
    // 合成 MouseEvent 派发到 .xterm-screen 后 MouseService 完全没被
    // 调到)。正向解:自己生成 SGR mouse escape sequence 直接 writeToShell,
    // 绕开 xterm.js MouseService。
    //
    // SGR 编码格式(DECSET 1006):
    //   \x1b[<Cb;Px;PyM   mousedown / mousemove (action bit in Cb)
    //   \x1b[<Cb;Px;Pym   mouseup(SGR 用 'm' 替代 'M' 表释放)
    //
    // Cb 编码(从 xterm.js CoreMouseService.ts::eventCode 复刻):
    //   bit 4 (16) = Ctrl, bit 3 (8) = Alt, bit 2 (4) = Shift
    //   bit 0-1 (0-3) = button (0=left, 1=middle, 2=right)
    //   bit 6 (64) = wheel / button aux1
    //   bit 5 (32) = MOVE action
    //
    // macOS 上 Alt+drag 在 tmux 内应该走 native selection(我们
    // 设了 macOptionClickForcesSelection: true)。所以在 DECSET 1000
    // 模式下 + Alt 按住时,仍 fall through 到 xterm.js dispatch 路径
    // 让 SelectionService 处理(不应该走我们手动 escape 路径)。
    const forwardMouseEvent = (e: MouseEvent | WheelEvent) => {
      const screenEl = getScreenEl();
      if (!screenEl) return;
      const term = termRef.current;
      if (!term) return;

      const mouseMode = (term as unknown as {
        modes?: { mouseTrackingMode?: string };
      }).modes?.mouseTrackingMode;
      const isWheel = e.type === "wheel";

      // ─── 路径 1:DECSET mouse-tracking 模式 + 非 Alt modifier ───
      // 手动生成 SGR escape,直接 writeToShell。绕开 xterm.js MouseService
      // (它在 overlay 架构下不 fire)。
      const st = useStore.getState();
      // Round-127 (2026-07-19):sessionId 必须 fresh-read,不能用闭包 pane。
      // 本 effect deps 是 [],闭包 pane 是 mount 时的对象;round-100 D1 把
      // PTY 创建挪进 Terminal mount effect 后,pane mount 时 sessionId="",
      // setPaneSessionId 在 createShellSession resolve 后才异步发生,而
      // TerminalPanelMulti 用 key={paneId} mount-once 不 remount —— 闭包
      // pane.sessionId 永远停留在 ""。path 1 因此整体失效(tmux 滚轮 /
      // plain-drag / vim 鼠标全死,2026-07-18 用户报告)。fresh-read 跟
      // round-120 Finding #9 修 doCreate 闭包用的是同一个 pattern(见
      // 本文件 doCreate 里 livePane 的注释)。回归锁:Terminal.test.tsx
      // "round-127:mount 后异步 setTabSessionId,wheel 仍写 SGR escape"。
      const liveSid = findPaneById(
        st.terminal.tabs,
        pane?.id ?? "",
      )?.pane.sessionId;
      if (
        mouseMode &&
        mouseMode !== "none" &&
        st.shellAlive &&
        // v22/round-127: 鼠标转发走本 Terminal 实例所属 pane 的 sessionId
        // (liveSid 按 pane?.id fresh-read),不再是 store.shell.sessionId。
        // 注意不是 "active pane" —— 每个 <Terminal> 实例只服务自己的 pane;
        // 只是 inactive pane 的 overlay display:none 收不到事件,恰好等价。
        // (sessionId 为空 —— pane 还没连上 PTY 时直接走 path 2 即可,
        // 由 xterm.js 自己处理)。详情见 src/lib/terminalTabs.ts。
        liveSid &&
        // macOS 上 Alt+drag 走 native selection(`macOptionClickForcesSelection`
        // 让 SelectionService.shouldForceSelection 返 true,处理选区),
        // 不应该被我们截胡。
        !e.altKey
      ) {
        const cellSize = (term as unknown as {
          _core?: {
            _renderService?: {
              dimensions?: {
                css?: { cell?: { width: number; height: number } };
              };
            };
          };
        })._core?._renderService?.dimensions?.css?.cell;
        if (cellSize?.width && cellSize?.height) {
          const rect = screenEl.getBoundingClientRect();
          const col = Math.max(
            1,
            Math.floor((e.clientX - rect.left) / cellSize.width) + 1,
          );
          const row = Math.max(
            1,
            Math.floor((e.clientY - rect.top) / cellSize.height) + 1,
          );

          // modifier bits
          let code = 0;
          if (e.ctrlKey) code |= 16;
          if (e.shiftKey) code |= 4;
          // altKey 已经在路径判断里被排除(走 native selection)

          let final: "M" | "m" = "M";

          if (isWheel) {
            // Wheel events: vt200 / drag / any mode 都会转发 wheel
            code |= 64; // wheel bit
            const dy = (e as WheelEvent).deltaY ?? 0;
            code |= dy < 0 ? 0 : 1; // 0=up, 1=down
          } else {
            const me = e as MouseEvent;
            code |= me.button & 3; // 0=left, 1=middle, 2=right
            if (me.button & 4) code |= 64;
            if (me.button & 8) code |= 128;

            if (e.type === "mousemove") {
              // 'any' mode: 任何 motion 都发;其他 mode 只发 button-held motion
              if (mouseMode === "any" || (me.buttons & 7)) {
                code |= 32; // MOVE bit
              } else {
                return; // x10 / vt200 / drag 不发无按钮的 mousemove
              }
            } else if (e.type === "mouseup") {
              final = "m"; // SGR 用 'm' 表释放
            }
            // mousedown: 不加 action bit,final='M'
          }

          const seq = `\x1b[<${code};${col};${row}${final}`;
          DBG("forward mouse escape", {
            mouseMode,
            type: e.type,
            code,
            col,
            row,
            seq: JSON.stringify(seq),
          });
          // v22/round-127: 用本 tab 的 fresh-read sessionId(已在上方
          // 路径 1 守卫中检查非空;不用闭包 tab,见上方 round-127 注释)。
          void writeTerminalInput(liveSid, seq).catch(() => {});
          return;
        }
      }

      // ─── 路径 2:非 mouse-tracking 或 Alt+drag ───
      // 维持原行为:合成 MouseEvent/WheelEvent 派发到 .xterm-screen,
      // 让 xterm.js SelectionService 处理 native selection(Alt+drag 在
      // tmux 内走 `macOptionClickForcesSelection` 强选区路径)。
      // detail 透传是必须的:xterm SelectionService.handleMouseDown 用
      // detail 区分 single / double / triple click,detail=0 三个 handler
      // 都不跑(2026-07-02 用户报告 macOS 真机 drag-to-select 不工作
      // 的 root cause)。原生 click detail=1 / 2 / 3。
      const detail = safeReadMouseProperty(e, "detail");
      // round-147:xterm 6.1 的新 scrollable(StandardWheelEvent)优先读旧式
      // wheelDeltaY(定义时)→ deltaY=wheelDeltaY/120。真实滚轮事件的 wheelDeltaY
      // 向上为正(+120/格);合成事件若不显式给 wheelDeltaY,浏览器会把 deltaY
      // (向上为负)原样镜像进 wheelDeltaY → 方向反转,滚轮上滚在底部被钳住不动
      // / 下滚滚到顶部(用户报告"滚轮不跟进滚动 / 滚动条滚动时文字混乱")。这里把
      // 原始事件的 wheelDeltaX/Y/wheelDelta 透传,保住真实方向约定。这三个是
      // legacy MouseWheelEvent 字段,不在 TS 的 WheelEvent/WheelEventInit 标准
      // 类型里,故用宽化类型读取 + 对 init 对象字面量做 WheelEventInit cast。
      const legacyWheel = e as WheelEvent & {
        wheelDeltaX?: number;
        wheelDeltaY?: number;
        wheelDelta?: number;
      };
      const ev = isWheel
        ? new WheelEvent("wheel", {
            bubbles: true,
            cancelable: true,
            clientX: e.clientX,
            clientY: e.clientY,
            deltaX: (e as WheelEvent).deltaX,
            deltaY: (e as WheelEvent).deltaY,
            deltaZ: (e as WheelEvent).deltaZ,
            deltaMode: (e as WheelEvent).deltaMode,
            wheelDeltaX: legacyWheel.wheelDeltaX,
            wheelDeltaY: legacyWheel.wheelDeltaY,
            wheelDelta: legacyWheel.wheelDelta,
            shiftKey: e.shiftKey,
            ctrlKey: e.ctrlKey,
            altKey: e.altKey,
            metaKey: e.metaKey,
          } as WheelEventInit)
        : new MouseEvent(e.type, {
            bubbles: true,
            cancelable: true,
            clientX: e.clientX,
            clientY: e.clientY,
            screenX: e.screenX,
            screenY: e.screenY,
            button: safeReadMouseProperty(e, "button"),
            buttons: safeReadMouseProperty(e, "buttons"),
            detail,
            shiftKey: e.shiftKey,
            ctrlKey: e.ctrlKey,
            altKey: e.altKey,
            metaKey: e.metaKey,
          });
      screenEl.dispatchEvent(ev);
    };

    const handleMouseDown = (e: MouseEvent) => {
      forwardMouseEvent(e);
      isDragging = true;
    };

    const handleMouseMove = (e: MouseEvent) => {
      if (!isDragging) return;
      forwardMouseEvent(e);
    };

    const handleMouseUp = (e: MouseEvent) => {
      if (!isDragging) return;
      forwardMouseEvent(e);
      isDragging = false;
    };

    const handleWheel = (e: WheelEvent) => {
      // 转发给 xterm 自己处理 scrollback
      forwardMouseEvent(e);
      // preventDefault 阻止浏览器窗口滚动(Tauri 窗口可能因此 resize)
      e.preventDefault();
    };

    const handleContextMenu = (e: MouseEvent) => {
      // 不 preventDefault,让浏览器 / xterm 弹原生菜单
      forwardMouseEvent(e);
    };

    overlay.addEventListener("mousedown", handleMouseDown);
    overlay.addEventListener("mousemove", handleMouseMove);
    overlay.addEventListener("mouseup", handleMouseUp);
    overlay.addEventListener("wheel", handleWheel, { passive: false });
    overlay.addEventListener("contextmenu", handleContextMenu);

    DBG("overlay mouse listeners installed");

    return () => {
      overlay.removeEventListener("mousedown", handleMouseDown);
      overlay.removeEventListener("mousemove", handleMouseMove);
      overlay.removeEventListener("mouseup", handleMouseUp);
      overlay.removeEventListener("wheel", handleWheel);
      overlay.removeEventListener("contextmenu", handleContextMenu);
      DBG("overlay mouse listeners removed");
    };
  }, []);

  // —— 剪贴板 / copy / cut / paste ——
  // xterm.js 的 hasSelection() / getSelection() 提供 selection API。
  // 我们的 overlay 是透明 <textarea>,browser 默认 copy/paste 行为是
  // 复制/粘贴 overlay 的空 value。我们要劫持这些,根据是否有 xterm
  // 选区来决定行为:
  //   - copy:有 xterm 选区 → 复制选区到 clipboard;无选区 → 放行
  //   - cut:同 copy(terminal 实际上很少 cut,跟 copy 同行为即可)
  //   - paste:读取 clipboard text → writeToShell
  useEffect(() => {
    const overlay = overlayRef.current;
    const container = containerRef.current;
    if (!overlay || !container) return;

    const handleCopy = (e: ClipboardEvent) => {
      const term = termRef.current;
      if (!term) return;
      if (hasXtermSelection(term)) {
        // 有 xterm 选区:劫持默认行为,复制选区到 clipboard
        e.preventDefault();
        const text = term.getSelection();
        if (text && e.clipboardData) {
          e.clipboardData.setData("text/plain", text);
        }
        DBG("overlay copy: xterm selection", { len: safeSelectionLength(text) });
      }
      // 无选区:放行,让浏览器复制 overlay 的空 value(等于什么都不复制)
    };

    const handleCut = (e: ClipboardEvent) => {
      const term = termRef.current;
      if (!term) return;
      if (hasXtermSelection(term)) {
        e.preventDefault();
        const text = term.getSelection();
        if (text && e.clipboardData) {
          e.clipboardData.setData("text/plain", text);
        }
        DBG("overlay cut: xterm selection", { len: safeSelectionLength(text) });
        // 不写 \\x7f:终端 application 收到 paste 自己会处理删除;
        // 如果我们主动写 \\x7f,会跟 application 的处理冲突。
      }
    };

    // 在容器捕获阶段同时接管 overlay 与 xterm 的备用 textarea，避免
    // xterm 自己的 paste 监听器绕过弹窗守卫、分块限制或重复发送。
    const handlePaste = (e: ClipboardEvent) => {
      // 已被上层取消时也要拦住 xterm 的备用监听器，不能让它再写一遍。
      e.stopPropagation();
      if (e.defaultPrevented) return;
      e.preventDefault();
      const term = termRef.current;
      if (!term || !pane?.sessionId) return;
      const focused = document.activeElement;
      if (!focused || (focused !== overlay && focused !== term.textarea)) return;
      if (overlay.closest("[hidden]") || terminalModalOpen(overlay)) return;
      const { activeTabId, tabs } = useStore.getState().terminal;
      const tab = tabs.find(item => item.id === activeTabId);
      if (!tab || tab.id !== tabId || tab.activePaneId !== pane.id) return;
      const current = tab.panes[pane.id];
      if (current?.status !== "alive" || current.sessionId !== pane.sessionId) return;

      const raw = e.clipboardData?.getData("text/plain");
      if (!raw) return;
      // CRLF 最多把长度减半。明显超限的文本不再分配额外的编码缓冲区。
      if (raw.length > 2 * PASTE_QUEUE_BYTES) {
        toast.warning(t("pasteTooLarge"));
        return;
      }
      // 同一 pane 在 shell、密码提示和 TUI 之间切换，按粘贴时的模式判断。
      // 保留既有 LF 换行，每个 CRLF 只输入一次换行。与 xterm 一样在
      // 括号粘贴内将 ESC 显示为 ␛，避免剪贴板内容被解释为粘贴边界。
      const bracketed = term.modes.bracketedPasteMode && !term.options.ignoreBracketedPasteMode;
      const text = raw.replace(/\r\n/g, "\n");
      const { writes, bytes } = buildPasteWrites(bracketed ? text.replace(/\x1b/g, "␛") : text, bracketed);
      if (!writes.length) {
        toast.warning(t("pasteTooLarge"));
        return;
      }
      // 批次只关联本次事件（含 BEGIN / END），前台身份由 Rust 从首票确定。
      const id = writes.length > 1 ? crypto.randomUUID() : undefined;
      for (const [index, chunk] of writes.entries()) {
        const pasteChunk = id ? { id, index, count: writes.length } : undefined;
        writeToPty(chunk, { intent: { rawPaste: !bracketed, pasteChunk } });
      }
      DBG("overlay paste → writeToShell", { bytes, chunks: writes.length });
    };

    overlay.addEventListener("copy", handleCopy);
    overlay.addEventListener("cut", handleCut);
    container.addEventListener("paste", handlePaste, true);

    return () => {
      overlay.removeEventListener("copy", handleCopy);
      overlay.removeEventListener("cut", handleCut);
      container.removeEventListener("paste", handlePaste, true);
    };
  }, [pane?.id, pane?.sessionId, tabId, writeToPty, t]);

  // —— 容器尺寸变化时:fit + 通知后端 resize ——
  // 走 scheduleFit() 走 debounce —— ResizeObserver 在 fullscreen toggle
  // 或 reload 期间会一连串触发,直接调 fit() 会同步测 DOM 阻塞主线程,
  // 让 chat composer 收不到 keydown。
  useEffect(() => {
    const container = containerRef.current;
    // container 通常非空(ref 在 JSX 已挂)但 TS 需要 null guard 让
    // `container` 在 `ro.observe(container)` 那行 narrowed 成 HTMLDivElement。
    if (!container) return;

    const ro = new ResizeObserver(() => {
      scheduleFit();
      // E11(2026-09-18):D1 的「条件未就绪」defer 靠事件自愈 —— 容器从
      // display:none 变可见(chat-focused → split / 非 active tab 激活)
      // 或几何首次就绪时 RO 必然触发,这里补踢一次 D1。trigger effect 的
      // 依赖只有 [pane?.status, isThisTabActive],覆盖不了「tab 保持
      // active 但容器可见性翻转」(viewMode 切换)—— E11 的确定性卡死
      // 路径。非 pending 时 doCreate 入口 fresh-read 状态即返回(一次
      // 读店的 no-op),并发由 inFlightD1 dedupe。
      void doCreateRef.current?.();
    });
    ro.observe(container);
    return () => {
      ro.disconnect();
      cancelPendingFit();
    };
  }, [scheduleFit, cancelPendingFit]);

  // —— DPR 变化兜底 refit(2026-09-05,分辨率适配 review)——
  // 窗口在 Retina 内屏 ↔ 外接 1x 显示器之间拖动、Windows 缩放
  // 100%↔150% 切换时,CSS 像素尺寸不变 → 上面的 ResizeObserver 不
  // 触发。xterm 自己的 ScreenDprMonitor 会重测字宽并按新 DPR 重建
  // WebGL atlas(字形不模糊由上游保证),但 cell 尺寸微变后
  // cols/rows 不再与 pane 宽度对齐(右缘几 px 空隙 / 差 1 列),
  // PTY 也收不到 SIGWINCH,要拖到下次容器尺寸变化才自愈。
  // 这里监听 resolution change 补一次 scheduleFit(带全部既有守卫:
  // rAF 合帧 / 协调器成功确认去重 / 统一最小尺寸)。
  // matchMedia 的 resolution 查询是值匹配 —— 一次 change 后查询即
  // 失效,必须按新 DPR 重新注册(同 xterm ScreenDprMonitor 的做法)。
  // jsdom / 老浏览器无 matchMedia → 安全跳过。
  useEffect(() => {
    if (typeof window.matchMedia !== "function") return;
    let mql: MediaQueryList | null = null;
    let armRaf = 0;
    const arm = () => {
      mql?.removeEventListener("change", onDprChange);
      mql = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
      mql.addEventListener("change", onDprChange);
    };
    const onDprChange = () => {
      scheduleFit();
      // re-arm 推迟到下一帧:WebKit 在显示器切换的 change 回调里
      // devicePixelRatio 可能仍报旧值,同步 re-arm 会注册一个永不
      // 匹配的查询,DPR 检测静默失效直到 remount。
      // 先 cancel 上一帧未发的 arm:同一 mql 一帧内两次 change
      // (热插拔协商期 DPR 抖动)+ 同帧 unmount 时,只 cancel 最后
      // 一个 raf 会让先排的 arm 在 unmount 后泄漏一个 mql listener。
      cancelAnimationFrame(armRaf);
      armRaf = requestAnimationFrame(arm);
    };
    arm();
    return () => {
      cancelAnimationFrame(armRaf);
      mql?.removeEventListener("change", onDprChange);
    };
  }, [scheduleFit]);

  // —— 会话刚建好时,主动 fit + 通知后端,让 prompt 正常出来 + focus overlay ——
  //
  // round-98 (2026-07-09): was `setTimeout(120ms)` — a hard-coded
  // delay that ran fit() before `document.fonts.ready` resolved on
  // cold start. ui-monospace falls through to SF Mono
  // asynchronously, so the 120ms measure used fallback metrics and
  // returned the wrong cols/rows → PTY was resized to wrong
  // dimensions → Claude Code (and other TUIs) reading
  // `process.stdout.columns` formatted output for the wrong width →
  // /help columns misaligned + box-drawing chars split into 4
  // horizontal lines (user report 2026-07-09).
  //
  // New flow: await `document.fonts.ready` so the xterm canvas
  // measures the actual loaded font, then fit + resize. Falls back
  // to a synchronous 80ms timeout if `document.fonts` is unavailable
  // (jsdom test env, very old browsers). The mount effect re-fires
  // when `pane.sessionId` changes (creates a NEW PTY → need to refit),
  // so a `setPaneSessionId` mid-life cycle also gets the new fit timing.
  useEffect(() => {
    const sid = pane?.sessionId;
    if (!sid) return;
    let cancelled = false;
    const doFit = () => {
      if (cancelled) return;
      // 2026-09-11(同 scheduleFit 的隐藏守卫):隐藏 pane(祖先带
      // `hidden`)不 fit、也不 resize PTY —— FitAddon 在 display:none 下
      // 不 bail,会算出极小 cols 并把 tiny SIGWINCH 发给正在跑/预热中的
      // TUI。pane 重新可见时 ResizeObserver 会以真实尺寸 refit。
      if (containerRef.current?.closest("[hidden]")) return;
      scheduleFit();
      safeFocusOverlay();
    };
    if (typeof document !== "undefined" && document.fonts?.ready) {
      // Wrap the Promise so an unhandled rejection (e.g. browser
      // threw on the FontFaceSet check) doesn't crash the React
      // tree — fall through to the synchronous fit path.
      document.fonts.ready.then(doFit, doFit);
    } else {
      // Fallback for environments without FontFaceSet (jsdom).
      const t = window.setTimeout(doFit, 80);
      return () => {
        cancelled = true;
        window.clearTimeout(t);
      };
    }
    return () => {
      cancelled = true;
    };
    // Round-120 (2026-07-16, code review Finding #7): deps narrowed
    // from `[pane?.sessionId, safeFocusOverlay]` to `[pane?.sessionId]`.
    // `safeFocusOverlay` ref changes on every isThisTabActive flip
    // (every tab switch), so the old deps fired doFit + resizeShell
    // IPC even though sessionId didn't change. safeFocusOverlay
    // silently returned in that case (form-element / terminal-overlay
    // guard), so the visible cost was wasted fit.fit() + resizeShell.
    // The sessionId-change → focus-grab coupling is still served by
    // the shellAlive effect (which calls safeFocusOverlay when
    // shellAlive flips) and the refocus effect (line 2484 / 2508).
  }, [pane?.sessionId]);

  // —— window focus 回窗口:把焦点拿回 overlay ——
  // 场景:用户点 <NewSessionButton> 触发按钮聚焦,然后点击其他地方让
  // 浏览器窗口失焦,再切回本应用。`focus` 事件在 window 切回时触发,
  // 我们重新 focus overlay 让用户能直接打字。同时覆盖 cmd+tab 切窗
  // 回来的场景(overlay 自动 refocus)。
  //
  // 不监听 window blur:用户主动切窗(Cmd+Tab / Cmd+W)时,我们不应该
  // 抢焦点。spec §3 要求"失而复得"才 refocus,不是无脑抢。
  useEffect(() => {
    const onWindowFocus = () => {
      // 只在 shell 还活着时抢焦点;shell dead 时用户通常想看错误提示
      if (useStore.getState().shellAlive) {
        safeFocusOverlay();
      }
    };
    window.addEventListener("focus", onWindowFocus);
    return () => window.removeEventListener("focus", onWindowFocus);
    // Deps: `safeFocusOverlay`(其 identity 随 `isThisTabActive` 翻转)。
    // 用 `[]` 会捕获首渲染的 safeFocusOverlay —— 对 boot 时从
    // localStorage 恢复的 inactive tab(display:none 挂载,
    // isThisTabActive=false),闭包内的 `if (!isThisTabActive) return;`
    // 永远命中,该 tab 激活后 window focus 回归永远无法夺回 overlay
    // (用户感知:"窗口失而复得后键盘静默失灵")。重跑只重建一个
    // listener,无其他副作用。
  }, [safeFocusOverlay]);

  // —— Emoji 选择器 / 系统 IME 关闭后:主动抢回焦点 ——
  // 场景:用户按 Shift+6 / Cmd+Ctrl+Space 弹出 macOS emoji 选择器
  // (是个 NSPanel,不触发 window focus / blur)。关闭 emoji 后,
  // document.activeElement 可能不是 overlay — 它可能指向 emoji
  // 关闭后留在 DOM 里的某些 stale element,或者干脆是 body。
  // 我们的 window-level capture-phase keydown 兜底检查
  // `document.activeElement === overlay`,activeElement 不对就不拦,
  // 所以 Enter / Delete 又失效。
  //
  // 修复策略:三重保险
  //   1. focusin — 任何 element 拿到焦点都触发,emoji 关闭后如果
  //      WKWebView 给某个 element focus,这里能接住
  //   2. visibilitychange — emoji panel 关闭时 webview 可能从
  //      hidden → visible,触发这个
  //   3. MutationObserver on body — emoji panel 在 WKWebView 里
  //      偶尔会留下 stub DOM 节点(observer 检测到 childList 变化)
  // 三者任一触发都跑 refocus:shell 还活着 + 焦点不在 Chat composer
  // + 焦点不在 overlay → 抢回 overlay。
  useEffect(() => {
    const refocus = () => {
      if (!useStore.getState().shellAlive) return;
      const overlay = overlayRef.current;
      if (!overlay || overlay.closest("[inert]")) return;
      // 如果焦点已经在 overlay,不需要 refocus。
      //
      // Round-94 once added `setLastActivePane("terminal")` here (and
      // in branches 2/3/4 below) to fix "click shell → 聚焦 routes to
      // chat-focused". Round-96 regressed that those setter
      // calls lived on PROGRAMMATIC focusin paths (xterm init,
      // shellAlive reconnect, tab sessionId mount, window-focus
      // regain, post-modal focus landing on body), so any non-shell
      // click silently flipped lastActivePane and broke chat
      // routing. The setter moved to the mousedown handlers at
      // line 1666 and line 1704 (which ONLY fire on user-initiated
      // shell interaction). This branch's only job is now: stay
      // put, the overlay is already the focus target.
      if (document.activeElement === overlay) {
        // No-op: focus is already correct. See comment block above.
        return;
      }
      const ae = document.activeElement as HTMLElement | null;
      if (!ae) return;
      // ─── xterm.js 抢焦点场景(2026-07-01 真机回归) ───
      // xterm.js 6.0.0 在 bindMouse 的 mousedown listener 里调
      // `term.focus()` → `this.textarea.focus()`,任何点击 terminal-body
      // 都会让 .xterm-helper-textarea 拿到焦点。我们的 IME overlay
      // keydown handler 派发到 overlay(不是 xterm 的 textarea),所以
      // Enter / Delete / Backspace 等 structural 键落到 xterm 的 _keyDown
      // → triggerDataEvent 但我们没订阅 onData → 字节丢。用户感知:Enter /
      // Delete 经常需要按多次才生效(printable char 也丢,只是偶尔能走
      // beforeinput 路径偶然到达)。
      //
      // xterm.js 的 textarea class 是固定的 `xterm-helper-textarea`
      // (在 xterm.js 源码 TextArea.ts open() 里加的),用这个 class 区分
      // 用户主动 focus 的 textarea(composer / Settings)跟 xterm.js 抢
      // 的 textarea。**必须放在通用 TEXTAREA 守卫之前**——否则会被
      // 一并跳过。
      //
      // Round-96: this branch is reachable from BOTH user clicks
      // (where the mousedown site already set lastActivePane) AND
      // programmatic safeFocusOverlay (xterm init / shellAlive
      // reconnect / tab sessionId mount / window-focus regain) where
      // calling setLastActivePane here would be wrong — the user
      // didn't ask to interact with the shell. Steal focus to the
      // overlay, leave routing untouched.
      if (ae.classList.contains("xterm-helper-textarea")) {
        // v31 / Task 7: 只抢回本 Terminal 自己 xterm 的 helper
        // textarea。多 pane 下同 tab 每个 pane 都有自己的 xterm +
        // helper textarea;用户点击 pane B 时 xterm.js 把焦点给 B
        // 的 helper textarea,pane A 的 refocus 若不加容器守卫会
        // 把焦点抢到 A 的 overlay(点击置焦被打断)。
        if (!containerRef.current?.contains(ae)) return;
        DBG("refocus: xterm.js 抢焦点,抢回 overlay", {});
        // 直接 overlay.focus(),不走 safeFocusOverlay(那个会因 TEXTAREA
        // 守卫跳过,无法夺回)。同步抢回后,后续 keydown 落到 overlay。
        overlay.focus();
        return;
      }

      // ─── Round-92(2026-07-08)切 tab 焦点丢失修复 ───
      // round-76 起所有 Terminal 都 mount(round-76 architecture),
      // 多个 terminal-overlay 共存 DOM。当 user 从旧 tab 切到新 tab
      // 时,旧 tab 的 overlay 仍是 activeElement(新 tab 的 Terminal
      // 才 mount,新 overlay 的 ref 还没在 activeElement 里)。旧 overlay
      // 跟新 overlay 是不同 element(不同 data-testid),上面 if
      // (document.activeElement === overlay) 比较不通过 → 进
      // TEXTAREA 守卫 → 跳过 → 新 overlay 永远 focus 不上 →
      // xterm-focus class 加不上 → cursor 不可见,user 看到新 tab
      // 空空如也(下面 DBG log 实际观察到:active 是 TEXTAREA +
      // testid="terminal-overlay")。
      //
      // 修复:active element 是任何 terminal-overlay(任何 tab 的)
      // 时都抢焦点到 THIS overlay,不再 skip。这样切 tab 时旧
      // overlay 的焦点被新 overlay 主动夺回。
      //
      // Round-96: same rationale as the xterm-helper-textarea
      // branch — don't touch lastActivePane here either.
      if (ae.classList.contains("terminal-overlay")) {
        // v31 / Task 7: 「另一个 overlay」分两种 ——
        //   - 别的 tab 的 overlay(round-92 原场景,已隐藏):抢回,
        //     行为不变。
        //   - 同 tab 另一个 pane 的 overlay(现在**可见**,是用户
        //     点击 / ⌘⌥导航的合法焦点目标):只有本 pane 是该 tab 的
        //     activePaneId 时才抢回(焦点误落 sibling 时纠正);非
        //     active pane 一律不抢,否则点击 pane B 会被 pane A
        //     的 focusin 兜底抢回,activePaneId 与焦点永远漂移。
        const otherPaneId = ae.getAttribute("data-pane-id");
        const myTab = useStore
          .getState()
          .terminal.tabs.find((t) => t.id === tabId);
        if (
          myTab &&
          otherPaneId &&
          myTab.panes[otherPaneId] !== undefined &&
          myTab.activePaneId !== pane?.id
        ) {
          return;
        }
        DBG("refocus: 别的 tab 的 overlay 拿到焦点,抢回", {});
        overlay.focus();
        return;
      }
      // 跳过所有 form input / button / contenteditable —— 这些是
      // 用户主动 focus 想输入或点击的元素,抢走焦点会破坏 UX。
      // 包含 Settings 面板的所有 input(thinking toggle / 模型名 /
      // shell path 等)和 Chat composer。
      const tag = ae.tagName;
      if (
        tag === "INPUT" ||
        tag === "TEXTAREA" ||
        tag === "SELECT" ||
        tag === "BUTTON" ||
        ae.isContentEditable
      ) {
        DBG("refocus skip: form element focused", {
          tag,
          testid: ae.getAttribute("data-testid"),
        });
        return;
      }
      // 焦点在 Chat composer / Settings 面板 / 其他面板容器时也跳过。
      // 用 closest 找祖先里是否有 data-testid 或 settings 类名。
      // Round-97: selector is the module-scope PANEL_CONTAINER_SELECTOR
      // shared with safeFocusOverlay. To extend the panel set,
      // edit the constant — single source of truth.
      if (ae.closest(PANEL_CONTAINER_SELECTOR)) {
        DBG("refocus skip: panel container", { tag });
        return;
      }
      DBG("refocus → overlay.focus()", {
        prevTag: tag,
        prevTestid: ae.getAttribute("data-testid"),
      });
      // Otherwise: focus is somewhere "outside" but our handler is
      // being called — this is the rebuild-focus case (xterm just
      // mounted, focus was lost, refocus grabs it back to the shell).
      //
      // Round-96 (2026-07-09, regression lock): do NOT call
      // `setLastActivePane("terminal")` here. The pre-round-96 code
      // added this setter to fix "click shell → 聚焦 routes to
      // chat-focused", but that fix is implemented correctly by
      // the **other 3 branches** of this handler:
      //   - branch 1 (`document.activeElement === overlay`):
      //     fires only when shell focus is genuinely the target
      //     (covers Terminal.tsx onMouseDown direct overlay focus
      //     + post-tab-switch refocus)
      //   - branch 2 (`xterm-helper-textarea`): fires on user click
      //     inside xterm area (xterm steals focus, we grab it back,
      //     this IS user intent)
      //   - branch 3 (`terminal-overlay` in another tab's overlay):
      //     fires on tab-switch refocus
      // Adding `setLastActivePane("terminal")` to THIS default branch
      // (branch 4) caused a regression: any focusin on body /
      // topbar-background / non-form-element would fire this branch
      // — e.g. user clicks the empty topbar area in chat-focused
      // mode → focusin lands on body → branch 4 fires →
      // `setLastActivePane("terminal")` silently flips routing
      // state → next ⌘⇧F / 综合菜单「聚焦」 routes to
      // terminal-focused even though the user was just in chat
      // area. Lock: tests/e2e/layout.spec.ts::"focus: non-shell
      // click does NOT flip lastActivePane to terminal (round-96
      // regression lock)".
      safeFocusOverlay();
    };
    document.addEventListener("focusin", refocus, { capture: true });
    document.addEventListener("visibilitychange", refocus);
    // MutationObserver 兜底:emoji 选择器关闭后偶尔会插入/删除某些
    // DOM 节点(emoji 选择器自己的 web 元素),观察 body childList 变化
    const mo = new MutationObserver(() => {
      // 等下一帧让 emoji 关闭的 focus 副作用跑完
      requestAnimationFrame(refocus);
    });
    observeBodyChildList(document.body, mo);
    return () => {
      document.removeEventListener("focusin", refocus, { capture: true });
      document.removeEventListener("visibilitychange", refocus);
      mo.disconnect();
    };
    // Deps: `safeFocusOverlay` —— 与 window-focus effect 相同的
    // stale-closure 修复(boot 时 inactive 的 tab 首渲染捕获
    // isThisTabActive=false 的守卫,激活后 refocus 兜底永久 no-op)。
    // 重跑只重建 listener + observer,无其他副作用。
  }, [safeFocusOverlay]);

  return (
    // v22: TabStrip is now the terminal pane header (rendered by App.tsx
    // outside this component). Terminal only renders the xterm body.
    <div className="terminal-pane">
      {pane && <OverviewTaskDraft paneId={pane.id} />}
      {pane && (
        <TerminalRecoveryBar
          paneId={pane.id}
          historyState={historyState}
          hasHistory={hasHistory}
        />
      )}
      {launchPhase && <p className="terminal-launch-status" role="status" data-testid="agent-launch-phase" data-phase={launchPhase}>
        {t(`launch.${launchPhase}`)}
      </p>}
      <div
        className="terminal-body"
        ref={containerRef}
        // ─── Round-79:defense-in-depth click focus on terminal-body ───
        // 如果 mouse event 因为任何原因没冒泡到 overlay(例如未来某天
        // 加了子元素挡住),点到 terminal-body 任意位置也应该 focus
        // overlay。overlay 自己的 onMouseDown 是第一道防线,这是
        // 兜底。
        onMouseDown={() => {
          // v31 / Task 7 fix: setActivePaneId 必须先于 focus() ——
          // store 更新是同步的,先落 activePaneId,focus() 触发的
          // focusin 链里**另一个 pane** 的 refocus branch-3 守卫
          // (fresh-read activePaneId)才会判定「本 pane 非 active」
          // 直接放行。若先 focus 后 set,旧 active pane 会把焦点
          // 同步抢回,终态只能靠冒泡 handler 的二次 focus 侥幸救回
          // (xterm .focus class 抖动 + 诊断噪声)。
          // props optional,bare <Terminal/> 测试无 tabId/pane,
          // 防御跳过。
          if (tabId && pane) {
            useStore.getState().setActivePaneId(tabId, pane.id);
          }
          overlayRef.current?.focus({ preventScroll: true });
          // Round-96 (2026-07-09): mousedown is the unambiguous
          // user-intent signal that the shell pane is the active
          // one. The focusin-handler branches (round-94) conflated
          // user clicks with programmatic overlay.focus() calls
          // (xterm mount, shellAlive reconnect, tab sessionId
          // mount, window-focus regain) and silently flipped
          // lastActivePane even when the user was clicking the
          // topbar / chat-pane background. Setting the routing
          // state HERE (user gesture only, not focusin chains)
          // preserves round-94's "click shell → ⌘⇧F goes to
          // terminal-focused" intent without the topbar-click
          // regression. Companion: the terminal-body onMouseDown
          // below (defense-in-depth) also calls this.
          setLastActivePane("terminal");
        }}
      >
        {/*
          2026-10-12:xterm 挂载包裹层 —— 无 padding 的确定高度容器,
          让 FitAddon 量到真实内容区(.terminal-body 的 6px/8px 垂直
          padding 否则会被父级 computed height 计入可用高度,末行被裁,
          见 fitContainerRef 声明注释)。overlay / dead-overlay 都是
          absolute 定位,与本层互不干扰。
        */}
        <div className="terminal-fit" ref={fitContainerRef} />
        {/*
          IME 输入 overlay(2026-06-30 spec):
          透明 <textarea> 覆盖整个 terminal-body,接收所有键盘 / IME /
          beforeinput 事件,直接 writeToShell。xterm.js 的 textarea 在
          下层只负责渲染输出,不参与输入。
        */}
        <textarea
          ref={overlayRef}
          className="terminal-overlay"
          data-testid="terminal-overlay"
          // round-81: selectTab() uses this to querySelector the new
          // active pane's overlay and focus it. See terminalTabs.ts
          // `selectTab` for the matching lookup. Without this attribute
          // the focus would land on whichever overlay the DOM query
          // found first (which may be inactive when tabs are nested
          // via TerminalPanelMulti's hidden-attribute toggling).
          // v31 / Task 4: data-tab-id → data-pane-id(按 pane 打标)。
          data-pane-id={pane?.id}
          aria-label={t("ariaLabel")}
          autoCorrect="off"
          autoCapitalize="off"
          spellCheck={false}
          // ─── Round-79:click-to-focus fix(2026-07-07 真机 regression)───
          // 之前 overlay <textarea> 没有 onMouseDown —— 点击 shell 时焦点
          // 流转完全依赖 refocus effect(监听 focusin,从 xterm 抢回来)。
          // 在 Chromium 跟某些 WKWebView 路径下 xterm.js 的 bindMouse
          // 抢焦点是异步的(synthetic mousedown 转发给 .xterm-screen 在
          // 另一个 microtask 里 dispatch),focusin 跟 click 之间有时序
          // race,导致 overlay 永远拿不到焦点。
          //
          // 显式 onMouseDown 同步调 overlay.focus() —— 任何 click
          // 路径(overlay / terminal-body / xterm canvas,只要冒泡到
          // 我们的 React subtree)都能保证 overlay 拿到焦点。
          // xterm 后续的 focus steal 由 refocus effect(后续 focusin
          // 事件触发)再抢回,两层防御。
          //
          // Round-97 (2026-07-09): also call setLastActivePane
          // here. Pre-round-97 only terminal-body's onMouseDown
          // did — the overlay's own mousedown relied on bubbling
          // to terminal-body. mousedown IS a bubbling event by
          // spec, but defense-in-depth + removes the dependency
          // on a third-party handler (terminal-body) firing
          // first. Now both mousedown sites locally own the
          // routing flip.
          // Lock: src/components/__tests__/Terminal.test.tsx
          //   "overlay's own mousedown sets lastActivePane
          //   (defense in depth, round-97)"
          // asserts `setLastActivePane` is called >= 2 times in a
          // single overlay mousedown (once by the overlay, once
          // by terminal-body's bubble handler).
          onMouseDown={() => {
            // v31 / Task 7 fix: setActivePaneId 先于 focus()(理由见
            // terminal-body onMouseDown 的注释:旧 active pane 的
            // refocus branch-3 守卫 fresh-read activePaneId,先落
            // store 才不会被同步抢回)。
            if (tabId && pane) {
              useStore.getState().setActivePaneId(tabId, pane.id);
            }
            overlayRef.current?.focus({ preventScroll: true });
            setLastActivePane("terminal");
          }}
          // tabIndex 默认 0,会按 Tab 顺序排第一个,确保在 xterm 的
          // textarea (tabIndex=-1) 之后仍是 focusable
          // 单行,跟终端行为一致(用户按 Enter 触发我们的 keydown handler)
          rows={1}
          // 不能 readOnly!readOnly 会让浏览器跳过 beforeinput(insertText)
          // 事件,我们的 keydown → beforeinput 流水线就断在 E2E-1
          // (键盘 type 'l' 不再 fire beforeinput → writeToShell 拿不到)。
          // 维持 value="" + 空 onChange 的"受控"模式:浏览器看到用户输入
          // 时,fire beforeinput,我们 preventDefault + 写 PTY,然后 onChange
          // 不做事(空 handler),React 看到 value 永远是 "" 不重渲染。
          value=""
          onChange={() => {
            /* 受控空值,beforeinput 已经 preventDefault 不会真改 value */
          }}
          style={{
            position: "absolute",
            top: 0,
            left: 0,
            width: "100%",
            height: "100%",
            background: "transparent",
            color: "transparent",
            caretColor: "transparent",
            border: "none",
            outline: "none",
            resize: "none",
            padding: 0,
            // round-139:IME 候选窗跟随光标 —— padding-left/top 由
            // syncOverlayCaretToCursor 动态设置为 xterm 光标像素坐标
            // (caret 在 offset 0 时位于 padding 原点)。border-box 让
            // 动态 padding 不把 textarea 撑出容器。
            boxSizing: "border-box",
            margin: 0,
            overflow: "hidden",
            zIndex: 10,
            font: "inherit",
            // —— 防止 overlay 的 native textarea 选区干扰 xterm 选区 ——
            // <textarea> 默认 user-select: text,WKWebView (macOS Tauri)
            // 在 mousedown 时会启动 textarea 自身的 selection 状态,跟
            // 我们 forward 给 xterm 的 mouse events 抢处理,导致
            // drag-to-select 在真机上失败(WebKit 跟 Chromium 行为差)。
            // 两边都关掉:userSelect 阻止 native selection,WebkitUserSelect
            // 覆盖 Safari 旧版。两个 inline style 都要给,因为
            // jsdom/Chromium 不识别 vendor prefix 时会 fallback 到
            // 标准名,反之亦然。
            userSelect: "none",
            WebkitUserSelect: "none",
          }}
        />
        {/*
          2026-10-11(v3.0.9):dead pane 就地重连入口。此前重连只在
          Settings 里,用户对着「已断开」的 tab 没有可见出口
          (2026-10-11 Windows 实报)。zIndex 需高于输入 overlay(10)、
          低于 pane-divider(20)——容器本身 pointer-events:none,
          不挡死 pane 内容的划选复制(样式见 App.css)。
        */}
        {pane?.status === "dead" && (
          <div className="terminal-dead-overlay">
            <span>{t("disconnected")}</span>
            <button
              type="button"
              data-testid="terminal-reconnect"
              onClick={() => void reconnectShell(pane.id)}
            >
              {t("reconnect")}
            </button>
          </div>
        )}
      </div>
    </div>
  );
});
