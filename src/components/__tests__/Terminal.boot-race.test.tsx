// Round-116 (2026-07-13): multi-tab boot focus race — reproduction + lock-in.
//
// Symptom: "打开 kaya 后个别 shell tab 没有光标，能输入命令，能执行".
//
// Root cause: when N <Terminal>s mount on boot (round-76 architecture:
// mount-all, hide inactive via `hidden` attribute), each one's mount
// useEffect schedules `requestAnimationFrame(() => { fit.fit();
// safeFocusOverlay(); })` (Terminal.tsx:753-761). The first Terminal's RAF
// calls `overlay.focus()` which makes `document.activeElement` a TEXTAREA;
// every subsequent Terminal's `safeFocusOverlay()` then hits the existing
// TEXTAREA skip branch (line 487-494) and returns without stealing focus.
// `TerminalPanelMulti`'s render order is `tabs.map()` order (line 44-78),
// so if the active tab is NOT `tabs[0]` (user dragged it to reorder),
// the active tab's overlay never receives a focus event → `onOverlayFocus`
// (line 682) never runs → `.xterm-rows` never gets `xterm-focus` →
// xterm.js 6.0.0's render service never flips cursor blink on.
// Typing still works because `writeToShell` is decoupled from focus.
//
// Fix: short-circuit `safeFocusOverlay()` when `!isThisTabActive`.
// Hidden tabs don't need focus; letting them participate in the boot RAF
// race is the bug.
//
// This test renders THREE real <Terminal> instances via real
// <TerminalPanelMulti> with activeTabId="tab_3" (not tabs[0]), then
// asserts that ONLY tab_3's `.xterm-rows` has `xterm-focus`. Pre-fix:
// tab_1 wins the race → tab_3 fails. Post-fix: tab_3 wins → all good.

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, waitFor, act } from "@testing-library/react";
import { TerminalPanelMulti } from "../TerminalPanelMulti";
import { useStore } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";
import { __resetShellOutputListenerForTests } from "../../lib/tauri";
import { listenMock } from "../../test/setup";

// v31 pane 数据模型:统一约定 pane.id === tab.id(与 v30→v31 迁移产物
// 一致),单 pane tab = { kind: "leaf", paneId } 的 layout。
function makeTab(
  id: string,
  over: Partial<TerminalPane> = {},
): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: "",
        title: "shell",
        cwd: "/tmp",
        hasForeground: false,
        status: "alive",
        createdAt: 1,
        ...over,
      },
    },
    activePaneId: id,
    createdAt: 1,
  };
}

// ─── Mocks (copied from Terminal.test.tsx:58-173) ───────────────────────────
// We need real <Terminal> (not the TerminalPanelMulti stub) so the focus
// sync chain (mount useEffect → RAF → overlay.focus() → focus event →
// onOverlayFocus → xterm-focus class on .xterm-rows) actually runs.
// The mocks below are package-level so they coexist with the real
// `../Terminal` import.

// Mock xterm — same MockXTerm as Terminal.test.tsx. Constructs
// `.xterm` / `.xterm-helper-textarea` / `.xterm-screen > .xterm-rows`
// inside term.open() so querySelector can find them.
vi.mock("@xterm/xterm", () => ({
  Terminal: class MockXTerm {
    cols = 80;
    rows = 24;
    element: any = null;
    textarea: HTMLTextAreaElement | null = null;
    _keyDownSeen = false;
    modes = { mouseTrackingMode: "none" as string };
    _core = {
      _renderService: {
        dimensions: {
          css: {
            cell: { width: 7, height: 14 },
            canvas: { width: 80 * 7, height: 24 * 14 },
          },
        },
      },
    };
    _keyPressHandled = false;
    write = vi.fn();
    clear = vi.fn();
    reset = vi.fn();
    focus = vi.fn();
    loadAddon = vi.fn();
    options: Record<string, unknown> = {};
    constructor(opts: Record<string, unknown> = {}) {
      this.options = opts;
    }
    open = vi.fn(function (this: any, el: HTMLElement) {
      this.element = el;
      const ta = document.createElement("textarea");
      ta.className = "xterm-helper-textarea";
      el.appendChild(ta);
      this.textarea = ta;
      const screen = document.createElement("div");
      screen.className = "xterm-screen";
      el.appendChild(screen);
      const rows = document.createElement("div");
      rows.className = "xterm-rows";
      screen.appendChild(rows);
      el.classList.add("xterm");
    });
    onData = vi.fn().mockReturnValue({ dispose: vi.fn() });
    scrollToBottom = vi.fn();
    dispose = vi.fn();
    attachCustomKeyEventHandler = vi.fn().mockReturnValue({ dispose: vi.fn() });
  },
}));

vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class MockFitAddon {
    fit = vi.fn();
  },
}));

// Callback-capturing ResizeObserver so any fit-storm interactions could
// be triggered later if needed. For this boot-race test we don't drive
// the resize callback — the mount RAF + 200ms setTimeout covers the path.
if (typeof window !== "undefined") {
  window.ResizeObserver = class MockRO {
    cb: () => void;
    constructor(cb: () => void) {
      this.cb = cb;
    }
    observe = vi.fn();
    unobserve = vi.fn();
    disconnect = vi.fn();
  } as unknown as typeof ResizeObserver;
}

// ─── Setup: seed store + spy HTMLTextAreaElement.prototype.focus ────────────
// jsdom's programmatic `.focus()` is a no-op (doesn't dispatch a focus
// event). Without the spy, the mount-time `overlay.focus()` call would
// never fire the `focus` event → `onOverlayFocus` listener never runs →
// `.xterm-rows` never gets `xterm-focus` → the test can't distinguish
// pre-fix from post-fix. The spy makes `.focus()` dispatch a real
// FocusEvent matching what browsers (Chromium / WKWebView) actually do.
//
// Re-entry guard: Terminal.tsx:689's onOverlayFocus calls `overlayEl?.focus()`
// AFTER dispatching the focus event itself — in a real browser that's a
// no-op (already focused, no new event). In jsdom with our spy, without a
// guard that would recurse infinitely. The `inFocusSpy` flag breaks the
// recursion (1st spy call → dispatch → listener → 2nd spy call → return).
let focusSpy: ReturnType<typeof vi.spyOn> | null = null;
let inFocusSpy = false;

beforeEach(() => {
  focusSpy = vi
    .spyOn(HTMLTextAreaElement.prototype, "focus")
    .mockImplementation(function (this: HTMLTextAreaElement) {
      if (inFocusSpy) return; // break onOverlayFocus → overlay.focus() recursion
      inFocusSpy = true;
      try {
        this.dispatchEvent(new FocusEvent("focus", { bubbles: false }));
      } finally {
        inFocusSpy = false;
      }
    });

  // Reset store to fresh + seed 3 tabs with activeTabId="tab_3"
  // (deliberately not tabs[0] to reproduce the reorder race scenario).
  useStore.setState(useStore.getInitialState());
  useStore.setState({
    shell: { sessionId: "sid_3", shell: "/bin/zsh", cwd: "/" },
    shellAlive: true,
    terminal: {
      tabs: [
        makeTab("tab_1", {
          sessionId: "sid_1",
          title: "shell",
          cwd: "/",
          createdAt: 0,
        }),
        makeTab("tab_2", {
          sessionId: "sid_2",
          title: "tab 2",
          cwd: "/",
          createdAt: 1,
        }),
        makeTab("tab_3", {
          sessionId: "sid_3",
          title: "tab 3",
          cwd: "/",
          createdAt: 2,
        }),
      ],
      activeTabId: "tab_3",
    },
  });

  // Default listen / invoke mocks. Terminal.test.tsx wires the same.
  listenMock.mockReset();
  listenMock.mockImplementation(async (_event, _handler) => () => {});
  __resetShellOutputListenerForTests();
});

afterEach(() => {
  focusSpy?.mockRestore();
  focusSpy = null;
});

// ─── The test ───────────────────────────────────────────────────────────────

describe("Terminal — multi-tab boot focus race (round-116)", () => {
  it("boot: only active tab (tab_3) gets xterm-focus on .xterm-rows", async () => {
    const tabs = useStore.getState().terminal.tabs;
    const { container } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_3" />,
    );

    // Wait for all 3 <Terminal>s to mount + open xterm. term.open()
    // appends .xterm-rows to each panel, so 3 .xterm-rows == 3 mounted
    // Terminals with their onOverlayFocus listeners registered.
    await waitFor(() => {
      expect(container.querySelectorAll(".xterm-rows").length).toBe(3);
    });

    // Flush the mount-RAF + the sessionId-driven doFit's fonts.ready
    // fallback. Mount RAF is polyfilled as setTimeout(16ms) in jsdom;
    // fonts.ready rejects in jsdom → falls through to setTimeout(80ms)
    // per Terminal.tsx:2214. 200ms covers both with margin.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 200));
    });

    const tab1Rows = container
      .querySelector('[data-tab-id="tab_1"]')!
      .querySelector(".xterm-rows")!;
    const tab2Rows = container
      .querySelector('[data-tab-id="tab_2"]')!
      .querySelector(".xterm-rows")!;
    const tab3Rows = container
      .querySelector('[data-tab-id="tab_3"]')!
      .querySelector(".xterm-rows")!;

    // Pre-fix expectation:
    //   - tab_1 wins the boot-race (first TerminalPanelMulti map entry
    //     runs its RAF first; safeFocusOverlay grabs focus).
    //   - tab_3 (active) never gets focus event → no xterm-focus class.
    //   - Test FAILS at the tab_3 assertion.
    //
    // Post-fix expectation (safeFocusOverlay short-circuits when
    // !isThisTabActive):
    //   - tab_1 / tab_2 inactive → safeFocusOverlay returns immediately.
    //   - tab_3 active → grabs focus, onOverlayFocus fires, .xterm-rows
    //     gets xterm-focus class.
    //   - Test PASSES.
    expect(tab3Rows.classList.contains("xterm-focus")).toBe(true);
    expect(tab1Rows.classList.contains("xterm-focus")).toBe(false);
    expect(tab2Rows.classList.contains("xterm-focus")).toBe(false);
  });
});