// v22 / round-76: render N <Terminal>s (one per tab) and hide inactive
// panels via the HTML `hidden` attribute (= display:none).  Each xterm
// keeps its scrollback buffer live while hidden, so a tab switch shows
// the up-to-date buffer instantly instead of a freshly mounted empty
// pane (the pre-round-76 behavior, which the user reported as unusable).
//
// Why mount-all-instead-of-remount:
//   - Round-75's TerminalPanelWrapper rendered only the active tab's
//     <Terminal>; switching tabs caused React to unmount the old one and
//     mount a fresh one.  xterm useEffect disposed the old xterm and
//     constructed a new one on each switch, wiping scrollback.
//   - Round-76 mounts all Terminals once and toggles visibility.  xterm
//     renders happily inside `display: none` (HTML spec) — Chromium and
//     WKWebView both preserve the canvas + scrollback across display
//     changes, so the visual switch is a single CSS toggle rather than a
//     costly xterm rebuild.
//
// shell:output routing: installShellOutputRouter (terminalTabs.ts) was
// updated to deliver chunks to the xterm owning each session_id regardless
// of active/inactive status, so an inactive tab's xterm keeps filling up
// while the user is looking elsewhere.  Switch back → buffer is fresh.

import { PaneTreeView } from "./PaneTreeView";
import type { TerminalTab } from "../lib/store";

export interface TerminalPanelMultiProps {
  tabs: TerminalTab[];
  activeTabId: string;
}

export function TerminalPanelMulti({
  tabs,
  activeTabId,
}: TerminalPanelMultiProps) {
  // Reserve a slot for every tab so each <Terminal> mounts exactly once
  // at creation time.  `key={tab.id}` keeps React from remounting a
  // <Terminal> when its tab object reference changes (which happens on
  // every store mutation that doesn't change the tab itself — e.g.
  // title OSC updates, hasForeground flips).  Without the stable key,
  // a no-op tab update would still re-render Terminal and possibly
  // touch xterm internals.
  //
  // v31 / Task 5 fix（评审 Important）:单 pane 与多 pane 统一走
  // PaneTreeView 的扁平化绝对定位渲染 —— 消除了「单 pane 直挂
  // <Terminal> vs 多 pane 走 split 容器」的组件类型分叉。这是
  // split(1→2)/close(2→1) 时已有 pane 的 Terminal 不 remount 的
  // 前提(同一个 <PaneTreeView> 组件实例 + 内部 key=paneId 的平级
  // leaf)。单 pane 时 leaf 几何 = 100% 满铺,视觉与直挂等价。
  // <Terminal> 按 key={paneId} mount-once,与 tab 级同理。
  return (
    <>
      {tabs.map((tab) => (
        <div
          key={tab.id}
          className="terminal-panel"
          // The HTML hidden attribute is equivalent to display: none and
          // toggles cleanly in both Chromium and WKWebView.  We use it
          // instead of a CSS class so the inactive panel is invisible but
          // xterm keeps updating in the background.
          hidden={tab.id !== activeTabId}
          // data-tab-id lets E2E specs target a specific tab's panel
          // without depending on the DOM order.
          data-tab-id={tab.id}
          data-testid="terminal-panel"
          // The wrapper uses display: contents? No — we want the inactive
          // panel to NOT take up any space, so display: none via hidden
          // is correct.  Note xterm.js internally uses a Canvas element
          // which is happy to render inside display:none (Chromium &
          // WKWebView preserve the canvas + scrollback across display
          // toggles — verified in Chromium 132 + WKWebView 18.x).
          //
          // Round-93 (2026-07-08): the wrapper needs explicit `height:
          // 100%` so `.terminal-pane` (which declares `height: 100%`)
          // resolves against a definite parent. Without it the percent
          // height chain breaks at this div, `.terminal-pane` collapses
          // to xterm's intrinsic 24-row canvas height (~432px), and
          // ResizeObserver never refits xterm — the locked 432px
          // doesn't fill the available space in tall viewports. User-
          // reported symptom in Tauri macOS fullscreen: shell occupies
          // the top ~half of the available height, with the lower half
          // empty (392px at 900h viewport). The same chain was breaking
          // in windowed mode too, but the empty space was small enough
          // (~90px at 600h default window) to be unnoticed.
          //
          // Task 5 fix: 高度链现在多走两格 —— .terminal-panel(100%)
          // → .pane-root(height:100%) → .pane-leaf(绝对定位,百分比
          // 几何,100% 满铺时与直挂等价) → .terminal-pane(100%)。
          // 每一格都是 definite size,round-93 的链条不断。
        >
          <PaneTreeView tab={tab} isActiveTab={tab.id === activeTabId} />
        </div>
      ))}
    </>
  );
}
