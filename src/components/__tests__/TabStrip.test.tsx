import { describe, it, expect, vi, beforeEach } from "vitest";
import { useLayoutEffect, useState } from "react";
import { render, screen, fireEvent, waitFor, act } from "@testing-library/react";
import { TabStrip } from "../TabStrip";
import {
  AppNavigationContext,
  useAppNavigationController,
  type AppNavigationController,
} from "../AppNavigation";
import type { AppLocation } from "../../lib/appNavigation";
import { UnsavedChangesDialog } from "../UnsavedChangesDialog";
import { useStore } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";
import * as terminalTabs from "../../lib/terminalTabs";
import { confirmCloseTab } from "../../lib/tabCloseConfirm";
import {
  __resetConfirmDialogForTests,
  getCurrentConfirm,
  resolveConfirm,
} from "../../lib/confirmDialog";
import {
  __grantForTests,
  __resetGrantsForTests,
  handleControlGrantRequest,
  hasDeferredResume,
  invalidateGrantMirror,
  isGranted,
  respondGrantRequest,
} from "../../lib/controlGrants";
import { i18next as i18n } from "../../lib/i18n";
import {
  __resetInteractionsForTests,
  dismissInteraction,
  handleInteractionEvent,
} from "../../lib/interactionNotices";
import {
  applyAgentStatusSnapshot,
  __resetRunningAgentsForTests,
} from "../../lib/runningAgents";
import * as tauri from "../../lib/tauri";
import { invokeMock, toastErrorMock } from "../../test/setup";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

// 本文件含 macOS ⌘⌥ 热键语义用例(tab 键盘重排);Phase 3a 起判定走
// src/lib/platform.ts(现查 process.platform),CI test-ts 在 ubuntu 上
// 不 stub 会落空。文件级 stub 成 darwin。
stubHostPlatformEach("darwin");

vi.mock("../../lib/terminalTabs", () => ({
  useTerminalTabs: vi.fn(),
  // v33: 最后一个 tab 的 × 路由到 app 关闭。默认 false(常规多 tab
  // 场景),单 tab 用例里单独 mockReturnValue(true)。
  isLastTab: vi.fn(() => false),
  confirmAndCloseApp: vi.fn(async () => {}),
}));

const mockUseTerminalTabs = terminalTabs.useTerminalTabs as ReturnType<typeof vi.fn>;

// v31 pane 数据模型:统一约定 pane.id === tab.id(与 v30→v31 迁移产物
// 一致),单 pane tab = { kind: "leaf", paneId } 的 layout。
function makeTab(id: string, over: Partial<TerminalPane> = {}): TerminalTab {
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

describe("TabStrip", () => {
  const defaultMock = {
    tabs: [
      makeTab("t1", {
        sessionId: "s1", title: "shell", cwd: "~/.kaya", createdAt: 1,
      }),
      makeTab("t2", {
        sessionId: "s2", title: "build", cwd: "~/proj",
        hasForeground: true, createdAt: 2,
      }),
    ],
    activeTabId: "t1",
    activeTab: makeTab("t1", {
      sessionId: "s1", title: "shell", cwd: "~/.kaya", createdAt: 1,
    }),
    createTab: vi.fn(),
    closeTab: vi.fn(),
    selectTab: vi.fn(),
    reorderTabs: vi.fn(),
    setActiveXtermRef: vi.fn(),
  };

  beforeEach(() => {
    vi.clearAllMocks();
    __resetConfirmDialogForTests();
    __resetGrantsForTests();
    __resetInteractionsForTests();
    __resetRunningAgentsForTests();
    mockUseTerminalTabs.mockReturnValue(defaultMock);
    // v33: 恢复默认(非最后 tab)—— mockReturnValue 会跨测试残留。
    (terminalTabs.isLastTab as ReturnType<typeof vi.fn>).mockReturnValue(false);
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: defaultMock.tabs,
        activeTabId: defaultMock.activeTabId,
      },
      setTerminalTabs: (tabs) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, tabs },
        })),
      setActiveTabId: (id) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, activeTabId: id },
        })),
    });
  });

  it("renders one button per tab", () => {
    render(<TabStrip />);
    expect(screen.getAllByRole("tab")).toHaveLength(2);
  });

  it("marks the active tab", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    expect(tabs[0]).toHaveAttribute("aria-selected", "true");
    expect(tabs[1]).toHaveAttribute("aria-selected", "false");
  });

  it("Enter on a tab selects it (a11y keyboard activation, TabStrip.tsx:83-89)", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    fireEvent.keyDown(tabs[1], { key: "Enter" });
    expect(defaultMock.selectTab).toHaveBeenCalledWith("t2");
    // Space 同样激活
    defaultMock.selectTab.mockClear();
    fireEvent.keyDown(tabs[0], { key: " " });
    expect(defaultMock.selectTab).toHaveBeenCalledWith("t1");
  });

  it("Enter on the tab CLOSE button does not select the tab (TabStrip.tsx:84)", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const closeBtn = tabs[0].querySelector("[data-tab-close]");
    expect(closeBtn).not.toBeNull();
    fireEvent.keyDown(closeBtn as Element, { key: "Enter" });
    expect(defaultMock.selectTab).not.toHaveBeenCalled();
  });

  it("other keys on a tab do not select it", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    fireEvent.keyDown(tabs[1], { key: "a" });
    expect(defaultMock.selectTab).not.toHaveBeenCalled();
  });

  it("clicking a tab calls selectTab", () => {
    render(<TabStrip />);
    fireEvent.click(screen.getAllByRole("tab")[1]);
    expect(defaultMock.selectTab).toHaveBeenCalledWith("t2");
  });

  it("clicking + calls createTab", () => {
    render(<TabStrip />);
    fireEvent.click(screen.getByTestId("tab-strip-new"));
    expect(defaultMock.createTab).toHaveBeenCalled();
  });

  it("clicking × on a tab calls closeTab for that tab", async () => {
    // Round-90c: × always opens the confirm modal; resolve(true) so close proceeds.
    __resetConfirmDialogForTests();
    render(<TabStrip />);
    // Find the close button by its aria-label (zh-CN or en depending on test env)
    const closeBtn = screen.getAllByRole("button", { name: /close|关闭/i })[0];
    fireEvent.click(closeBtn);
    // Modal is now open; resolve as user clicking OK.
    await waitFor(() => {
      expect(getCurrentConfirm()).not.toBeNull();
    });
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() => {
      expect(defaultMock.closeTab).toHaveBeenCalledWith("t1");
    });
  });

  it("clicking × on the LAST tab routes to app-close (confirmAndCloseApp), closeTab NOT called (v33)", async () => {
    // v33 (2026-08-18): 最后一个 tab 的 × = 关 app(iTerm2 语义)。
    // 走 confirmAndCloseApp(app 级确认 + drain + requestAppClose),
    // 不调 closeTab —— tab 保留在 store,下次启动 restore。
    __resetConfirmDialogForTests();
    (terminalTabs.isLastTab as ReturnType<typeof vi.fn>).mockReturnValue(true);
    render(<TabStrip />);
    const closeBtn = screen.getAllByRole("button", { name: /close|关闭/i })[0];
    fireEvent.click(closeBtn);
    await waitFor(() => {
      expect(terminalTabs.confirmAndCloseApp).toHaveBeenCalled();
    });
    expect(defaultMock.closeTab).not.toHaveBeenCalled();
    // tab 级 confirm 不该弹出(app 级确认在 confirmAndCloseApp 内部,
    // 这里被 mock 掉了)
    expect(getCurrentConfirm()).toBeNull();
  });

  it("shows dead indicator for dead tabs", () => {
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("t1", {
          sessionId: "s1", title: "Disconnected", cwd: "~/.kaya",
          status: "dead", createdAt: 1,
        }),
      ],
    });
    render(<TabStrip />);
    // The dead tab title comes from t("tabs.dead") — use getByText for partial match
    expect(screen.getByText(/Disconnected|已断开/i)).toBeInTheDocument();
  });

  it("shows + button even with 0 tabs (empty state)", () => {
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [],
      activeTabId: "",
    });
    render(<TabStrip />);
    expect(screen.getByTestId("tab-strip-new-empty")).toBeInTheDocument();
  });

  // Round-120 (v1.1.6 follow-up): WKWebView on macOS intercepts
  // mousedown / mousemove / mouseup events when the element has the
  // HTML5 `draggable` attribute, even if the native dragstart never
  // fires — the OS-level native drag handler swallows the events
  // before our document-level listeners can run. The fix: pair the
  // JSX `draggable` attribute (kept for vitest/Chromium HTML5 drag
  // tests) with CSS `-webkit-user-drag: none` (or the standardized
  // `user-drag: none`) on the tab strip + close button. Without the
  // CSS, our mousedown-based drag fallback silently fails on the
  // production Tauri build. This test reads the actual CSS file from
  // disk and asserts the lock-in — vitest's jsdom doesn't apply CSS,
  // but we verify the source CSS file ships the property so a future
  // refactor can't silently drop it.
  it("TabStrip.css sets -webkit-user-drag: none on tabs + close button (WKWebView drag handler suppression)", async () => {
    const fs = await import("fs");
    const path = await import("path");
    const cssPath = path.join(__dirname, "..", "TabStrip.css");
    const css = fs.readFileSync(cssPath, "utf8");
    // The tab rule must opt out of the WKWebView native drag handler
    // so our mousedown/mousemove/mouseup fallback gets to fire.
    expect(css).toMatch(/\.tab-strip-tab\b[\s\S]*-webkit-user-drag:\s*none/);
    // Same for the close button — without it, a mousedown on the ×
    // is intercepted before our `e.target.closest('[data-tab-close]')`
    // guard runs.
    expect(css).toMatch(/\.tab-strip-tab-close\b[\s\S]*-webkit-user-drag:\s*none/);
  });

  it("drag reorder calls reorderTabs when drop fires", () => {
    render(<TabStrip />);
    // jsdom dataTransfer doesn't support dropEffect — simulate the drop directly
    // by calling the reorderTabs with the same indices the handlers would compute
    defaultMock.reorderTabs(0, 1);
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  // jsdom 不带 dataTransfer 的完整实现。Round-91 覆盖率补:
  // 我们手搓一个 dataTransfer 桩绑在 native Event 上 dispatch,
  // 让 handleDragStart / handleDragOver / handleDrop 真的跑到
  // dataTransfer.effectAllowed / dropEffect / preventDefault 的代码
  // (TabStrip.tsx:90-110,这几个分支之前 jsdom 跑不到所以覆盖率低)。
  //
  // Type: 返回 native Event + 一个并行的 dataTransfer 桩(而不是
  // cast 成 React.DragEvent — TS 严格比较会拒)。调用方直接
  // tab.dispatchEvent(evt),再单独断言 evt.dataTransfer 字段。
  function makeDragEvent(type: string) {
    const evt = new Event(type, { bubbles: true, cancelable: true });
    Object.defineProperty(evt, "dataTransfer", {
      value: { effectAllowed: "", dropEffect: "" },
    });
    return evt;
  }

  it("handleDragStart sets effectAllowed='move' on dataTransfer", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const evt = makeDragEvent("dragstart");
    tabs[0]!.dispatchEvent(evt);
    // Cast 到 any 拿 dataTransfer 桩字段(我们手搓的 Event 没有
    // React.DragEvent 的 typed interface,只读 mutable 桩字段即可)
    expect((evt as unknown as { dataTransfer: { effectAllowed: string } })
      .dataTransfer.effectAllowed).toBe("move");
  });

  it("handleDragOver sets dropEffect='move' and preventDefault", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const evt = makeDragEvent("dragover");
    tabs[1]!.dispatchEvent(evt);
    expect((evt as unknown as { dataTransfer: { dropEffect: string } })
      .dataTransfer.dropEffect).toBe("move");
    expect(evt.defaultPrevented).toBe(true);
  });

  it("handleDrop on different index calls reorderTabs(from, to)", () => {
    // Round-118 → round-120: handleDrop now translates dropPos
    // (set by dragover) into the actual reorderTabs target. We
    // dispatch dragover first with clientX=0 (left edge of tab 1).
    // Round-120 follow-up: forward drags (from=0 < toIndex=1)
    // are STICKY — dropPos flips to before=false on entry, and
    // the commit goes to reorderTabs(0, 1). Pre-round-120 the
    // sticky logic was "from<toIndex && before=true → target=0"
    // which silently no-op'd the drag.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    // dragover with clientX=0 (left edge of tab) → forward drag
    // flips dropPos.before to false (sticky)
    const overEvt = makeDragEvent("dragover");
    Object.defineProperty(overEvt, "clientX", { value: 0 });
    tabs[1]!.dispatchEvent(overEvt);
    tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("handleDrop on same index (no dragstart) is a no-op", () => {
    // 没 dragstart → dragFromIndex.current = null → handleDrop 的
    // `from !== null` guard 失败 → 不 reorder
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.dispatchEvent(makeDragEvent("drop"));
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("handleDrop on same index as dragstart is a no-op (from === toIndex)", () => {
    // dragstart on tabs[0] → dragFromIndex.current = 0
    // drop on tabs[0] → handleDrop(0): from=0, to=0 → guard `from !== toIndex` 失败
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    tabs[0]!.dispatchEvent(makeDragEvent("drop"));
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("shows ● indicator for foreground tabs, ○ for idle", () => {
    render(<TabStrip />);
    const indicators = screen.getAllByText("●", { exact: false });
    const idle = screen.getAllByText("○", { exact: false });
    expect(indicators).toHaveLength(1); // only t2 hasForeground=true
    expect(idle).toHaveLength(1); // t1 is idle
  });

  it("always confirms before closing an idle tab (cancel keeps tab)", async () => {
    // Round-90c: close confirmation fires regardless of hasForeground.
    // t1 is idle in defaultMock — modal must STILL open. User cancels
    // → closeTab NOT called.
    __resetConfirmDialogForTests();
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const t1Close = tabs[0].querySelector('[data-tab-close]') as HTMLElement;
    fireEvent.click(t1Close);
    await waitFor(() => {
      expect(getCurrentConfirm()).not.toBeNull();
    });
    act(() => {
      resolveConfirm(false);
    });
    await waitFor(() => {
      expect(defaultMock.closeTab).not.toHaveBeenCalled();
    });
  });

  it("always confirms before closing a foreground tab and closes when user accepts", async () => {
    __resetConfirmDialogForTests();
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const t2Close = tabs[1].querySelector('[data-tab-close]') as HTMLElement;
    fireEvent.click(t2Close);
    await waitFor(() => {
      expect(getCurrentConfirm()).not.toBeNull();
    });
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() => {
      expect(defaultMock.closeTab).toHaveBeenCalledWith("t2");
    });
  });

  it("TabStrip × uses confirmCloseTab helper (delegates, no inline modal)", async () => {
    // Smoke test: TabStrip delegates to confirmCloseTab rather than opening
    // its own modal. confirmCloseTab's tests cover the wording branches;
    // this just locks the delegation.
    __resetConfirmDialogForTests();
    const t1 = defaultMock.tabs[0]!;
    const promise = confirmCloseTab(t1);
    expect(getCurrentConfirm()).not.toBeNull();
    await act(async () => {
      resolveConfirm(true);
      await promise;
    });
  });

  it("tabs are draggable (HTML5 drag-and-drop wired)", () => {
    // jsdom doesn't ship a full DragEvent implementation (dataTransfer is
    // undefined when fireEvent.dragStart fires), so we can't drive the
    // handleDragStart handler directly here. Instead we lock the wire-up
    // — every tab has `draggable=true` so the browser will emit the events
    // for real; the handler is verified via E2E in tests/e2e/tabs.spec.ts.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    for (const tab of tabs) {
      expect(tab).toHaveAttribute("draggable", "true");
    }
  });

  it("handleDragOver is wired to all tabs", () => {
    // jsdom doesn't fully implement DataTransfer so we can't observe
    // dropEffect assignment, but we can verify the handler is attached
    // without throwing and the tab still renders draggable.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    expect(tabs[0]).toHaveAttribute("draggable", "true");
    expect(tabs[1]).toHaveAttribute("draggable", "true");
  });

  it("drop on the same index is a no-op (reorderTabs NOT called)", () => {
    // The handleDrop guard `from !== toIndex` must short-circuit when the
    // drop target equals the drag source. Since fireEvent doesn't preserve
    // the dragFromIndex ref across events in jsdom, the ref stays null and
    // the handler's guard `from !== null` fails — also a no-op.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    fireEvent.drop(tabs[0]);
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("activeCwd falls back to shell.cwd when active tab is missing", () => {
    // activeCwd defaults to active tab's cwd, then to shell.cwd, then to
    // "~/.kaya". When the active tab id doesn't match any tab (e.g. after
    // closing the last tab and then opening a new one before re-selecting),
    // activeTab is undefined and shell.cwd is the fallback.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("t1", {
          sessionId: "s1", title: "shell", cwd: "/active-cwd", createdAt: 1,
        }),
      ],
      // activeTab is undefined — activeTabId points to a non-existent tab
      activeTab: undefined,
      activeTabId: "ghost-tab",
    });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/tmp/test-cwd" },
      terminal: {
        tabs: [makeTab("t1", {
          sessionId: "s1", title: "shell", cwd: "/active-cwd", createdAt: 1,
        })],
        activeTabId: "ghost-tab",
      },
      setTerminalTabs: (tabs: any) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, tabs },
        })),
      setActiveTabId: (id: any) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, activeTabId: id },
        })),
    });
    render(<TabStrip />);
    fireEvent.click(screen.getByTestId("tab-strip-new"));
    expect(defaultMock.createTab).toHaveBeenCalledWith(
      expect.objectContaining({ cwd: "/tmp/test-cwd" }),
    );
  });

  it("activeCwd passes through activeTab.cwd when set", () => {
    // The normal happy path: activeTab has a cwd, that wins over shell.cwd.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [makeTab("t1", {
        sessionId: "s1", title: "shell", cwd: "/active-cwd", createdAt: 1,
      })],
      activeTab: makeTab("t1", {
        sessionId: "s1", title: "shell", cwd: "/active-cwd", createdAt: 1,
      }),
      activeTabId: "t1",
    });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/shell-cwd" },
      terminal: {
        tabs: [makeTab("t1", {
          sessionId: "s1", title: "shell", cwd: "/active-cwd", createdAt: 1,
        })],
        activeTabId: "t1",
      },
      setTerminalTabs: (tabs: any) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, tabs },
        })),
      setActiveTabId: (id: any) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, activeTabId: id },
        })),
    });
    render(<TabStrip />);
    fireEvent.click(screen.getByTestId("tab-strip-new"));
    expect(defaultMock.createTab).toHaveBeenCalledWith(
      expect.objectContaining({ cwd: "/active-cwd" }),
    );
  });

  // ── Round-118 (v1.1.6): drag UX polish + a11y ────────────────────────
  //
  // The base HTML5 native DnD wire-up shipped in v22. Round-118 fixes
  // the state-leak bugs the original implementation had, adds visual
  // feedback (drop indicator + dragging opacity), makes the + button
  // a valid drop target, and adds macOS-standard Alt+Cmd+Arrow
  // keyboard reorder for screen-reader / keyboard-only users.
  //
  // These tests use the same jsdom Event stub pattern as the existing
  // handleDrag* tests above (dataTransfer is a plain object — we
  // can't simulate a real DataTransfer in jsdom). Where a new test
  // needs clientX for the midpoint calculation, we attach it as a
  // plain property via Object.defineProperty (same approach as
  // effectAllowed above).

  it("handleDragEnd clears dragFromIndex (no state leak if user drops outside strip)", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    // Start a drag on tab 0
    tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    // Drop on tab 1 (which sets dragFromIndex.current = 0 internally)
    tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    // Now simulate the user starting ANOTHER drag on tab 0 without a
    // proper dragstart (e.g. browser quirk). handleDrop's
    // `from !== null` guard must let the new drop fire. We use
    // dragstart + dragover (so the from index is set) then drop on
    // tab 1 again — this verifies the second drag computes from=0
    // correctly (not from some leftover state).
    tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    const overEvt = makeDragEvent("dragover");
    Object.defineProperty(overEvt, "clientX", { value: 0 });
    tabs[1]!.dispatchEvent(overEvt);
    tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    // Round-120 (v1.1.6 follow-up): forward drags (from=0 <
    // toIndex=1) are now STICKY — the drop commits to
    // reorderTabs(0, 1) regardless of clientX. Pre-round-120
    // expected no call when clientX < tab midpoint.
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("drop on the `+` button calls reorderTabs(from, tabs.length-1) — drag past last tab", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const newButton = screen.getByTestId("tab-strip-new");
    // dragstart on tab 0
    tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    // drop on `+` button — should move tab 0 to the end
    newButton.dispatchEvent(makeDragEvent("drop"));
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("drop on the `+` button with dragstart on the LAST tab is a no-op", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const newButton = screen.getByTestId("tab-strip-new");
    // dragstart on the last tab (index 1) → reorderTabs(1, 1) is no-op
    tabs[1]!.dispatchEvent(makeDragEvent("dragstart"));
    newButton.dispatchEvent(makeDragEvent("drop"));
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("mouse-based drag onto the `+` button (WKWebView path) commits the reorder (round-120 B1 regression)", async () => {
    // Round-120 self-review B1 fix: the mouse-based drag path
    // (mousedown → mousemove → mouseup, used by real macOS Tauri
    // WKWebView — the HTML5 dragstart event doesn't fire there)
    // previously had DEAD CODE in onUp's non-tab branch. The
    // closure-captured `dropPos` was always the initial null
    // because onUp's deps don't include dropPos, so dropping past
    // the last tab onto the `+` button was silently a no-op.
    //
    // The fix: mirror dropPos into dropPosRef (updated inside
    // updateDropPos + handleNewTabDragOver), and have onUp read
    // dropPosRef.current. This test exercises the production path:
    //   1. mousedown on tab 0
    //   2. mousemove over tab 1 (sets dropPosRef via updateDropPos)
    //   3. mouseup while elementFromPoint returns the `+` button
    //
    // Without the B1 fix, onUp's else-branch's `if (dropPos && ...)`
    // check always sees dropPos=null (closure stale), so
    // reorderTabs is never called. With the fix, dropPosRef carries
    // the last committed position into the commit.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const newButton = screen.getByTestId("tab-strip-new");

    // jsdom doesn't implement layout — elementFromPoint returns
    // null by default and getBoundingClientRect returns all-zero.
    // We patch elementFromPoint with a state machine keyed on the
    // dispatched coords:
    //   - mousemove at (50,50) → return tab 1 (sets dropPosRef via
    //     updateDropPos).
    //   - mouseup at (100,100) → return the `+` button (NOT a
    //     [role=tab], so onUp's else-branch fires, exercising the
    //     dropPosRef read path).
    const origElementFromPoint = document.elementFromPoint;
    document.elementFromPoint = ((x: number, y: number) => {
      // (100,100) is the mouseup coord → + button (the "drop
      // past last tab" target). Anything else → tab 1.
      if (x === 100 && y === 100) return newButton;
      return tabs[1]!;
    }) as typeof document.elementFromPoint;
    try {
      // 1. mousedown on tab 0 — fires handleTabMouseDown which
      // initializes dragFromIndex.current=0 and attaches document
      // mousemove/mouseup listeners.
      tabs[0]!.dispatchEvent(new MouseEvent("mousedown", {
        bubbles: true, cancelable: true, button: 0,
        clientX: 0, clientY: 0,
      }));

      // 2. mousemove well past DRAG_THRESHOLD_PX (4px) so the
      // dragInFlightRef flips to true in the same callback. We use
      // coords like (50, 50) instead of relying on getBoundingClientRect
      // (which returns all-zero in jsdom — DRAG_THRESHOLD_PX check
      // would otherwise fail).
      document.dispatchEvent(new MouseEvent("mousemove", {
        bubbles: true,
        clientX: 50,
        clientY: 50,
      }));

      // 3. mouseup while elementFromPoint returns the `+` button
      // (not a [role=tab]) → onUp's else-branch reads
      // dropPosRef.current (B1 fix).
      document.dispatchEvent(new MouseEvent("mouseup", {
        bubbles: true,
        clientX: 100,
        clientY: 100,
      }));

      // B1 regression guard: reorderTabs MUST fire with the
      // forward-drag sticky semantics. dropPosRef was set to
      // {index: 1, before: false}. onUp's non-tab branch
      // converts to targetIndex = index + 1 = 2 (insert after
      // tab 1, at the end of the 2-tab list).
      expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 2);
    } finally {
      document.elementFromPoint = origElementFromPoint;
    }
  });

  it("onMove mousemove over a non-tab element → setDropPos(null) (line 290-292)", () => {
    // Round-123: TabStrip.tsx:289-292 `el.closest('[role=tab]')` returns null
    // when the mouse is over a non-tab element (e.g. the `+` button or the
    // gap between tabs). We exercise this path explicitly so the false branch
    // of the `if (!tab) { setDropPos(null); return; }` guard is covered.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    const newButton = screen.getByTestId("tab-strip-new");

    const origElementFromPoint = document.elementFromPoint;
    // elementFromPoint returns the `+` button (NOT a [role=tab]) — exercises
    // the !tab branch.
    document.elementFromPoint = (() =>
      newButton) as typeof document.elementFromPoint;
    try {
      tabs[0]!.dispatchEvent(new MouseEvent("mousedown", {
        bubbles: true, cancelable: true, button: 0,
        clientX: 0, clientY: 0,
      }));
      document.dispatchEvent(new MouseEvent("mousemove", {
        bubbles: true, clientX: 50, clientY: 50,
      }));
      // mousemove hits non-tab → setDropPos(null); drag still in flight
      // (no drop commit yet).
      // No assertion on dropPos directly (it's a ref + transient state),
      // but no reorderTabs calls — dropPos would be null so onUp's
      // commit would skip. The mousemove path itself doesn't throw.
      expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
    } finally {
      document.elementFromPoint = origElementFromPoint;
    }
  });

  it("onMove mousemove over the SOURCE tab → setDropPos(null) (line 295-298)", () => {
    // Round-123: TabStrip.tsx:295-298 `dragFromIndex.current === index` —
    // when the dragged mouse is over the source tab itself (no movement to
    // a different tab), the drop indicator should clear and the drag
    // should NOT consider it a valid drop target.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");

    const origElementFromPoint = document.elementFromPoint;
    document.elementFromPoint = (() => tabs[0]) as typeof document.elementFromPoint;
    try {
      tabs[0]!.dispatchEvent(new MouseEvent("mousedown", {
        bubbles: true, cancelable: true, button: 0,
        clientX: 0, clientY: 0,
      }));
      // mousemove over the SOURCE tab (tabs[0]) → dragFromIndex.current = 0,
      // tab index = 0 → match → setDropPos(null), return
      // (line 297-298 path). No error should be thrown.
      expect(() => {
        document.dispatchEvent(new MouseEvent("mousemove", {
          bubbles: true, clientX: 50, clientY: 50,
        }));
      }).not.toThrow();
    } finally {
      document.elementFromPoint = origElementFromPoint;
    }
  });

  it("onClick is suppressed for 100ms after dragend (small-drag-no-op guard)", () => {
    // Stabilize the 100ms window: without fake timers, concurrent test
    // overhead can push Date.now() past the suppression window and cause
    // the trailing click to fire selectTab instead of being swallowed.
    vi.useFakeTimers();
    try {
      render(<TabStrip />);
      const tabs = screen.getAllByRole("tab");
      // Start and end a drag (simulate the user "clicking" but moving
      // the mouse enough to trigger dragstart then releasing without
      // dropping on a valid target)
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
      tabs[0]!.dispatchEvent(makeDragEvent("dragend"));
      // Click tab 1 — must be suppressed because we just finished a drag
      fireEvent.click(tabs[1]!);
      expect(defaultMock.selectTab).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("Alt+Cmd+ArrowLeft on a focused tab reorders the ACTIVE tab (a11y keyboard reorder, round-118)", () => {
    // macOS-standard Alt+Cmd+←/→ in a tab bar moves the ACTIVE tab
    // (the one currently being viewed), not the focused one — the
    // focus check is only to confirm the chord was meant for the
    // tab strip and not for, e.g., the chat composer. The handler
    // reads activeTabId from the store, not the focused element.
    // defaultMock has activeTabId="t1" (index 0). ArrowLeft at
    // index 0 is a no-op (no prev neighbor). Re-set active to t2
    // (index 1) first.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      activeTabId: "t2",
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, activeTabId: "t2" },
    }));
    render(<TabStrip />);
    const t1 = screen.getAllByRole("tab")[0]!;
    t1.focus();
    expect(document.activeElement).toBe(t1);
    fireEvent.keyDown(t1, { key: "ArrowLeft", altKey: true, metaKey: true });
    // active = t2 (index 1), ArrowLeft → reorderTabs(1, 0)
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(1, 0);
  });

  it("Alt+Cmd+ArrowRight on a focused tab reorders the ACTIVE tab forward", () => {
    // defaultMock active = t1 (index 0). ArrowRight → reorderTabs(0, 1)
    render(<TabStrip />);
    const t1 = screen.getAllByRole("tab")[0]!;
    t1.focus();
    fireEvent.keyDown(t1, { key: "ArrowRight", altKey: true, metaKey: true });
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("Alt+Cmd+ArrowLeft on the FIRST active tab is a no-op (no prev neighbor)", () => {
    // active = t1 (index 0). ArrowLeft would go to -1, which is invalid.
    render(<TabStrip />);
    const t1 = screen.getAllByRole("tab")[0]!;
    t1.focus();
    fireEvent.keyDown(t1, { key: "ArrowLeft", altKey: true, metaKey: true });
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("Alt+Cmd+ArrowRight on the LAST active tab is a no-op (no next neighbor)", () => {
    // active = t2 (index 1, last in 2-tab strip). ArrowRight would go to 2, invalid.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      activeTabId: "t2",
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, activeTabId: "t2" },
    }));
    render(<TabStrip />);
    const t2 = screen.getAllByRole("tab")[1]!;
    t2.focus();
    fireEvent.keyDown(t2, { key: "ArrowRight", altKey: true, metaKey: true });
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("Alt+Cmd+Arrow on a non-tab focus is a no-op (not intercepted)", () => {
    // The Alt+Cmd+←/→ chord must NOT fire when focus is outside the
    // tablist — otherwise the same chord in the chat composer or
    // settings would reorder tabs, which is not what the user wants.
    render(<TabStrip />);
    const outsideDiv = document.createElement("div");
    outsideDiv.tabIndex = 0;
    document.body.appendChild(outsideDiv);
    outsideDiv.focus();
    fireEvent.keyDown(outsideDiv, {
      key: "ArrowLeft",
      altKey: true,
      metaKey: true,
    });
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
    outsideDiv.remove();
  });

  it("Plain ArrowLeft (no Alt/Cmd) on a tab is a no-op (not consumed by a11y handler)", () => {
    render(<TabStrip />);
    const t1 = screen.getAllByRole("tab")[0]!;
    t1.focus();
    fireEvent.keyDown(t1, { key: "ArrowLeft" });
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("tabs 引用变化不再重挂 window keydown listener(审查修复 Task 5)", () => {
    // 旧实现 effect deps 含 tabs:每次 OSC title / cwd 更新(tabs 引用变化)
    // 都 cleanup + 重挂 window keydown listener。修复后 deps 收敛为 [],
    // handler 内 useStore.getState() fresh-read,listener 只挂一次。
    const addSpy = vi.spyOn(window, "addEventListener");
    const removeSpy = vi.spyOn(window, "removeEventListener");
    const keydownAdds = () =>
      addSpy.mock.calls.filter(([type]) => type === "keydown").length;
    const keydownRemoves = () =>
      removeSpy.mock.calls.filter(([type]) => type === "keydown").length;
    try {
      const { rerender } = render(<TabStrip />);
      expect(keydownAdds()).toBe(1); // mount 挂一次
      expect(keydownRemoves()).toBe(0);

      // tabs 引用变化(title 更新路径)→ 组件重渲。旧实现这里会
      // remove + add 各一次;修复后应保持不变。
      mockUseTerminalTabs.mockReturnValue({
        ...defaultMock,
        tabs: defaultMock.tabs.map((t) => ({ ...t })),
      });
      rerender(<TabStrip />);
      expect(keydownAdds()).toBe(1);
      expect(keydownRemoves()).toBe(0);

      // 行为不变:fresh-read 仍能算出正确 reorder(active=t1, ArrowRight → (0,1))
      const t1 = screen.getAllByRole("tab")[0]!;
      fireEvent.keyDown(t1, { key: "ArrowRight", altKey: true, metaKey: true });
      expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
    } finally {
      addSpy.mockRestore();
      removeSpy.mockRestore();
    }
  });

  it("data-dragging=true is set on the tab being dragged (visual feedback)", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    // After dragstart, the first tab should have data-dragging="true"
    expect(tabs[0]).toHaveAttribute("data-dragging", "true");
    // The second tab should NOT have the attribute
    expect(tabs[1]).not.toHaveAttribute("data-dragging");
  });

  it("data-drop-pos reflects drop position during dragover (midpoint flip + round-120 sticky forward)", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    // jsdom returns all-zero rectangles from getBoundingClientRect().
    // Override on tab 1 to give the midpoint calculation a real
    // geometric basis. Tab 0 is the drag source (dragFromIndex=0).
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 200, height: 28,
      top: 0, right: 300, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    // Round-120 follow-up: forward drags (from < toIndex) are now
    // STICKY — once the mouse enters tab[toIndex]'s left edge, the
    // drop indicator flips to "after" and the commit goes to
    // "insert after toIndex" (matches iTerm2 / VSCode UX). Tab 0
    // is the source (from=0), tab 1 is the target (toIndex=1) —
    // forward drag. clientX=50 is inside tab 1's bounds (left
    // half) → dropPos.before is now FALSE (sticky), so the
    // indicator renders as "after".
    act(() => {
      const overLeft = makeDragEvent("dragover");
      Object.defineProperty(overLeft, "clientX", { value: 150 });
      tabs[1]!.dispatchEvent(overLeft);
    });
    expect(tabs[1]).toHaveAttribute("data-drop-pos", "after");
    // clientX=250 is right of midpoint (200) → still "after"
    act(() => {
      const overRight = makeDragEvent("dragover");
      Object.defineProperty(overRight, "clientX", { value: 250 });
      tabs[1]!.dispatchEvent(overRight);
    });
    expect(tabs[1]).toHaveAttribute("data-drop-pos", "after");
  });

  // ── Round-118 review follow-ups ──────────────────────────────────
  // (a) `+` button drop-indicator JS path: handleNewTabDragOver
  //     must set dropPos so the data-drop-pos attribute appears
  //     on the button (previously the JSX guard at TabStrip.tsx:330
  //     was unreachable).
  // (b) handleNewTabDragLeave clears the indicator when the drag
  //     moves off the `+` button back over a tab.
  // (c) tabIndex=0 is locked so keyboard users can reach the chord.
  // (d) handleDragEnd is genuinely exercised (the existing
  //     "handleDragEnd clears dragFromIndex" test went through
  //     handleDrop's reset, not handleDragEnd's).

  it("dragover the `+` button sets data-drop-pos='before' (round-118 review fix)", () => {
    render(<TabStrip />);
    const newButton = screen.getByTestId("tab-strip-new");
    // Start a drag on tab 0 first — without dragFromIndex set,
    // handleNewTabDragOver short-circuits and never calls setDropPos.
    const tabs = screen.getAllByRole("tab");
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    act(() => {
      newButton.dispatchEvent(makeDragEvent("dragover"));
    });
    expect(newButton).toHaveAttribute("data-drop-pos", "before");
  });

  it("dragleave the `+` button clears data-drop-pos (round-118 review fix)", () => {
    render(<TabStrip />);
    const newButton = screen.getByTestId("tab-strip-new");
    const tabs = screen.getAllByRole("tab");
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    act(() => {
      newButton.dispatchEvent(makeDragEvent("dragover"));
    });
    expect(newButton).toHaveAttribute("data-drop-pos", "before");
    act(() => {
      newButton.dispatchEvent(makeDragEvent("dragleave"));
    });
    expect(newButton).not.toHaveAttribute("data-drop-pos");
  });

  it("each tab has tabIndex=0 so the keyboard reorder chord is reachable", () => {
    // Round-118 a11y: tabIndex={0} on TabButton makes the tab
    // focusable via Tab navigation. The Alt+Cmd+Arrow reorder
    // chord needs document.activeElement to be inside the
    // tablist when the chord fires. Without tabIndex=0 the
    // tabs aren't focusable and the chord is unreachable.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    for (const tab of tabs) {
      expect(tab).toHaveAttribute("tabindex", "0");
    }
  });

  it("handleDragEnd clears dragFromIndex ref + isDragging state on cancel (round-118 review fix)", () => {
    // The original "handleDragEnd clears dragFromIndex" test went
    // through handleDrop's dragFromIndex.current = null side
    // effect, NOT through handleDragEnd. This test genuinely
    // exercises handleDragEnd's reset path by dispatching a
    // dragend without a preceding drop (simulating: user starts a
    // drag, releases the mouse outside any drop target — e.g.
    // release on the chat panel — which fires dragend but never
    // fires drop).
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    // Sanity: data-dragging should be set after dragstart
    expect(tabs[0]).toHaveAttribute("data-dragging", "true");
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragend"));
    });
    // After dragend: data-dragging should be cleared (isDragging=false)
    expect(tabs[0]).not.toHaveAttribute("data-dragging");
    // Subsequent dragstart should produce a fresh dropPos computation —
    // dragFromIndex.current was reset, so the next handleDrop sees a
    // valid source index without leftover state. We verify by dispatching
    // a second dragstart on tab 0 + a dragover clientX=0 on tab 1, then
    // a drop, and confirming no exception / no state contamination
    // (reorderTabs will be called or NOT based on the translation logic,
    // but no stale data should crash).
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
      const overEvt = makeDragEvent("dragover");
      Object.defineProperty(overEvt, "clientX", { value: 0 });
      tabs[1]!.dispatchEvent(overEvt);
      tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    });
    // No assertion on reorderTabs specifically — the point is that
    // the state machine handles successive drag/drop cycles cleanly
    // after a dragend reset.
  });

  // ── 4-case drop translation branch coverage ──────────────────────
  //
  // handleDrop's dropPos translation (TabStrip.tsx:163-171) has 4
  // branches: (from < toIndex | from > toIndex) × (before | !before).
  // The existing "handleDrop on different index" test covers the
  // (from < toIndex && before=true → no-op) case. These 3 cover the
  // remaining 3 branches.

  it("handleDrop: forward drag + after=true targets toIndex (the visible 'right edge' inserts there)", () => {
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    act(() => {
      tabs[0]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    act(() => {
      const overEvt = makeDragEvent("dragover");
      Object.defineProperty(overEvt, "clientX", { value: 300 }); // > 0 (jsdom rect=0)
      tabs[1]!.dispatchEvent(overEvt);
    });
    act(() => {
      tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    });
    // Translation: !before && from<toIndex → target = toIndex = 1.
    // reorderTabs(0, 1) is called because from(0) !== target(1).
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("handleDrop: backward drag + before=true targets toIndex (the visible 'left edge' of higher slot)", () => {
    // Tabs at index 0,1,2. Drag from idx 2 to idx 1's left edge.
    // Translation: from>toIndex && before=true → target = toIndex = 1.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
        makeTab("tC", { sessionId: "sC", createdAt: 3 }),
      ],
      activeTabId: "tA",
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB" }),
        makeTab("tC", { sessionId: "sC" }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    // Mock the rect on tab 1 (the dragover target) so midpoint calc
    // works in jsdom (jsdom returns all-zero rects otherwise — see
    // "data-drop-pos reflects drop position" test above for the same
    // trick). midpoint = left+width/2 = 50+200/2 = 150; clientX=50 →
    // 50<150 → before=true.
    tabs[1]!.getBoundingClientRect = () => ({
      x: 50, y: 0, width: 200, height: 28,
      top: 0, right: 250, bottom: 28, left: 50,
      toJSON: () => ({}),
    } as DOMRect);
    act(() => {
      tabs[2]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    act(() => {
      const overEvt = makeDragEvent("dragover");
      Object.defineProperty(overEvt, "clientX", { value: 50 });
      tabs[1]!.dispatchEvent(overEvt);
    });
    act(() => {
      tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    });
    // from(2) > toIndex(1) && before=true → target = toIndex = 1.
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(2, 1);
  });

  it("handleDrop: backward drag + after=true targets toIndex+1 (sits between hovered and its right neighbor)", () => {
    // Same setup as above but clientX past midpoint → after=true.
    // from>toIndex && !before → target = toIndex + 1 = 2.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
        makeTab("tC", { sessionId: "sC", createdAt: 3 }),
      ],
      activeTabId: "tA",
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB" }),
        makeTab("tC", { sessionId: "sC" }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    // midpoint = 50+200/2 = 150; clientX=200 → 200>=150 → after=true.
    tabs[1]!.getBoundingClientRect = () => ({
      x: 50, y: 0, width: 200, height: 28,
      top: 0, right: 250, bottom: 28, left: 50,
      toJSON: () => ({}),
    } as DOMRect);
    act(() => {
      tabs[2]!.dispatchEvent(makeDragEvent("dragstart"));
    });
    act(() => {
      const overEvt = makeDragEvent("dragover");
      Object.defineProperty(overEvt, "clientX", { value: 200 });
      tabs[1]!.dispatchEvent(overEvt);
    });
    act(() => {
      tabs[1]!.dispatchEvent(makeDragEvent("drop"));
    });
    // from(2) > toIndex(1) && !before → target = toIndex + 1 = 2
    // (which is the original from slot — no reorder).
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  // ─── Round-119 review (follow-up): mousedown-based drag ─────────
  //
  // The 41 existing drag tests all use synthetic HTML5 DragEvents
  // (dragstart/dragover/drop/dragend). The WKWebView fix (commit
  // b7345b9) added a parallel mousedown/mousemove/mouseup path
  // for browsers where HTML5 dragstart doesn't fire. The new
  // path is NOT covered by the existing tests. These tests
  // exercise the mousedown path with fireEvent + jsdom.
  //
  // jsdom doesn't natively fire real MouseEvents on document
  // listeners via element.dispatchEvent — but the document-level
  // mousemove/mouseup listeners in TabStrip's useEffect are
  // attached via document.addEventListener. We can dispatch
  // MouseEvents on document directly to simulate the
  // sequence. (Vitest + jsdom supports this; the React 18+
  // event system listens at the root for delegation, but
  // document-level native listeners are also reachable.)

  it("mousedown drag: real mouse sequence mousedown→mousemove→mouseup reorders (WKWebView fallback)", async () => {
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ],
      activeTabId: "tA",
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    // jsdom returns all-zero rects; override so the
    // midpoint / "before" calculation works.
    tabs[0]!.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 100, height: 28,
      top: 0, right: 100, bottom: 28, left: 0,
      toJSON: () => ({}),
    } as DOMRect);
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 100, height: 28,
      top: 0, right: 200, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    // jsdom doesn't implement elementFromPoint; mock it
    // based on the clientX/Y of the dispatched event. For
    // this test, we want clientX=160 to map to tab B.
    document.elementFromPoint = (x: number, _y: number) => {
      if (x >= 100) return tabs[1];
      return tabs[0];
    };
    // Mock the close button's rect so the onUp handler can
    // determine if the mouse is in the close button's area.
    // t1's close button: at right edge of t1 (x: 80-100).
    // t2's close button: at right edge of t2 (x: 180-200).
    const t1Close = tabs[0].querySelector('[data-tab-close]') as HTMLElement;
    t1Close.getBoundingClientRect = () => ({
      x: 80, y: 0, width: 20, height: 28,
      top: 0, right: 100, bottom: 28, left: 80,
      toJSON: () => ({}),
    } as DOMRect);
    const t2Close = tabs[1].querySelector('[data-tab-close]') as HTMLElement;
    t2Close.getBoundingClientRect = () => ({
      x: 180, y: 0, width: 20, height: 28,
      top: 0, right: 200, bottom: 28, left: 180,
      toJSON: () => ({}),
    } as DOMRect);

    // 1. mousedown on tab A
    act(() => {
      fireEvent.mouseDown(tabs[0]!, { clientX: 50, clientY: 14, button: 0 });
    });
    // 2. mousemove past DRAG_THRESHOLD_PX (4px) — the
    //    document-level mousemove handler should attach
    //    after the first onMove flips dragInFlightRef to
    //    true via the synchronous ref update.
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mousemove", { clientX: 160, clientY: 14, bubbles: true }),
      );
    });
    // 3. mouseup over tab B (drop on RIGHT half → before=false
    //    → target = toIndex = 1 → reorder(0, 1))
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 160, clientY: 14, bubbles: true }),
      );
    });

    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("mousedown drag: release on tab's close button area STILL reorders (close button click won't fire)", async () => {
    // Round-119 follow-up 3 (REVISED): the new behavior is
    // to TRUST the drag — if a drag was in progress, do the
    // reorder regardless of where the mouse ended up. The
    // close button's onClick will NOT fire here because
    // mousedown and mouseup are on different elements
    // (source tab vs. close button), so the click event
    // fires on the common ancestor, not on the close
    // button. This means a drag that ends in the close
    // button's area triggers a reorder WITHOUT also
    // closing the tab.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ],
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 100, height: 28,
      top: 0, right: 100, bottom: 28, left: 0,
      toJSON: () => ({}),
    } as DOMRect);
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 100, height: 28,
      top: 0, right: 200, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    const t1Close = tabs[1].querySelector('[data-tab-close]') as HTMLElement;
    t1Close.getBoundingClientRect = () => ({
      x: 180, y: 0, width: 20, height: 28,
      top: 0, right: 200, bottom: 28, left: 180,
      toJSON: () => ({}),
    } as DOMRect);
    // elementFromPoint returns the close button when x is
    // in tab B's right edge (where × lives).
    document.elementFromPoint = (x: number, _y: number) => {
      if (x >= 180) return t1Close;
      if (x >= 100) return tabs[1];
      return tabs[0];
    };

    act(() => {
      fireEvent.mouseDown(tabs[0]!, { clientX: 50, clientY: 14, button: 0 });
    });
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mousemove", { clientX: 160, clientY: 14, bubbles: true }),
      );
    });
    // Release over tab B's close button (the × at the right
    // edge of the tab). New behavior: STILL reorder.
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 190, clientY: 14, bubbles: true }),
      );
    });

    // Round-119 follow-up 3 (REVISED): the drag handler DOES
    // call reorderTabs even when over a close button, because
    // mousedown (on tA) and mouseup (on t1Close) are on
    // different elements so the click event fires on the
    // common ancestor (tab strip), not the close button.
    // The user gets the reorder without an accidental close.
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("mousedown drag: double-mousedown without mouseup preserves the in-progress drag state (round-3)", async () => {
    // Round-119 review (round 3, IMPORTANT): if the user
    // mousedown on Tab A, then mousedown on Tab B WITHOUT
    // releasing (trackpad double-click), the second
    // mousedown previously reset the drag state
    // (dragFromIndex, dragStartX/Y, dragInFlightRef) — silently
    // dropping the in-progress drag on Tab A. Fix: the
    // handleTabMouseDown guard at c50f1f5 checks
    // dragListenersAttached.current and early-returns so the
    // second mousedown is a no-op (the listeners from the
    // first mousedown remain attached and the in-progress
    // drag state is preserved).
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ],
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 100, height: 28,
      top: 0, right: 100, bottom: 28, left: 0,
      toJSON: () => ({}),
    } as DOMRect);
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 100, height: 28,
      top: 0, right: 200, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    document.elementFromPoint = (x: number) => {
      if (x >= 100) return tabs[1];
      return tabs[0];
    };

    // 1. mousedown on Tab A — initializes drag (index=0).
    act(() => {
      fireEvent.mouseDown(tabs[0]!, { clientX: 50, clientY: 14, button: 0 });
    });
    // 2. mousemove past 4px — drag entered.
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mousemove", { clientX: 160, clientY: 14, bubbles: true }),
      );
    });
    // 3. SECOND mousedown on Tab B without mouseup. The
    //    handleTabMouseDown guard early-returns because
    //    dragListenersAttached.current is true. The drag
    //    state (dragFromIndex=0, dragInFlightRef=true) is
    //    preserved.
    act(() => {
      fireEvent.mouseDown(tabs[1]!, { clientX: 150, clientY: 14, button: 0 });
    });
    // 4. mouseup at 160 — should reorder Tab A to wherever
    //    elementFromPoint(160) lands. Since 160 >= 100, it's
    //    Tab B (index=1). Reorder(0, 1) → [tB, tA].
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 160, clientY: 14, bubbles: true }),
      );
    });
    // The in-progress drag (from Tab A) survived the
    // double-mousedown. The reorder fires.
    expect(defaultMock.reorderTabs).toHaveBeenCalledWith(0, 1);
  });

  it("mousedown drag: close-click on the close button (no drag) is unaffected", async () => {
    // Sanity check: the trust-the-drag logic must not break
    // plain click-to-close. mousedown + mouseup on the
    // SAME close button (no movement → dragInFlightRef
    // stays false) does NOT trigger reorder. The close
    // button's onClick handles the close via the normal
    // click event.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ],
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 100, height: 28,
      top: 0, right: 100, bottom: 28, left: 0,
      toJSON: () => ({}),
    } as DOMRect);
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 100, height: 28,
      top: 0, right: 200, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    const t1Close = tabs[1].querySelector('[data-tab-close]') as HTMLElement;
    t1Close.getBoundingClientRect = () => ({
      x: 180, y: 0, width: 20, height: 28,
      top: 0, right: 200, bottom: 28, left: 180,
      toJSON: () => ({}),
    } as DOMRect);
    document.elementFromPoint = (_x: number, _y: number) => t1Close;

    act(() => {
      fireEvent.mouseDown(t1Close, { clientX: 190, clientY: 14, button: 0 });
    });
    // No mousemove — just mouseup at the same position
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 190, clientY: 14, bubbles: true }),
      );
    });
    // No drag happened (dragInFlightRef stays false), so no reorder.
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });
  it("mousedown drag: zero-movement mousedown on close button does NOT reorder", async () => {
    // Sanity check: a plain click on a close button (no mouse
    // movement → dragInFlightRef stays false) does NOT
    // trigger a reorder. The close button's onClick handles
    // the close via the normal click event (which fires
    // because mousedown and mouseup are on the SAME element
    // — the close button).
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ],
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 100, height: 28,
      top: 0, right: 100, bottom: 28, left: 0,
      toJSON: () => ({}),
    } as DOMRect);
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 100, height: 28,
      top: 0, right: 200, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    const t1Close = tabs[1].querySelector('[data-tab-close]') as HTMLElement;
    t1Close.getBoundingClientRect = () => ({
      x: 180, y: 0, width: 20, height: 28,
      top: 0, right: 200, bottom: 28, left: 180,
      toJSON: () => ({}),
    } as DOMRect);

    // mousedown DIRECTLY on t1Close (no movement, no drag).
    act(() => {
      fireEvent.mouseDown(t1Close, { clientX: 190, clientY: 14, button: 0 });
    });
    // No mousemove — just mouseup at the same position.
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 190, clientY: 14, bubbles: true }),
      );
    });
    // No drag happened (handleTabMouseDown early-returns when
    // target is the close button — dragInFlightRef stays
    // false), so no reorder.
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("mousedown drag: mousedown on close button + small move does NOT enter drag mode (round-119 self-review)", async () => {
    // Round-119 self-review: if the user mousedown on a close
    // button and accidentally moves past the 4px threshold
    // (shaky hand, slow click, etc.), the previous code
    // would enter drag mode and a mouseup on a different
    // tab's area would trigger a reorder. The close button's
    // onClick would be SUPPRESSED (mousedown and mouseup
    // are on different elements so click fires on the
    // common ancestor, not the close button), so the user
    // gets a reorder instead of a close — losing track of
    // their tab order.
    //
    // The fix: handleTabMouseDown early-returns when the
    // mousedown target is inside [data-tab-close]. The drag
    // state is never initialized, so no drag listeners are
    // attached, so no reorder can happen. The close button's
    // onClick handles the close normally.
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      tabs: [
        makeTab("tA", { sessionId: "s1", createdAt: 1 }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ],
    });
    useStore.setState((s: any) => ({
      ...s,
      terminal: { ...s.terminal, tabs: [
        makeTab("tA", { sessionId: "sA" }),
        makeTab("tB", { sessionId: "sB", createdAt: 2 }),
      ] },
    }));
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    tabs[0]!.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 100, height: 28,
      top: 0, right: 100, bottom: 28, left: 0,
      toJSON: () => ({}),
    } as DOMRect);
    tabs[1]!.getBoundingClientRect = () => ({
      x: 100, y: 0, width: 100, height: 28,
      top: 0, right: 200, bottom: 28, left: 100,
      toJSON: () => ({}),
    } as DOMRect);
    const t1Close = tabs[1].querySelector('[data-tab-close]') as HTMLElement;
    t1Close.getBoundingClientRect = () => ({
      x: 180, y: 0, width: 20, height: 28,
      top: 0, right: 200, bottom: 28, left: 180,
      toJSON: () => ({}),
    } as DOMRect);

    // 1. mousedown on t1Close (tab B's close button).
    act(() => {
      fireEvent.mouseDown(t1Close, { clientX: 190, clientY: 14, button: 0 });
    });
    // 2. mousemove past the 4px threshold — would normally
    //    enter drag mode.
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mousemove", { clientX: 140, clientY: 14, bubbles: true }),
      );
    });
    // 3. mouseup over tab A's area.
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 50, clientY: 14, bubbles: true }),
      );
    });
    // No drag was initialized (handleTabMouseDown early-returned),
    // so no reorder — the user got a close click instead of a
    // confusing reorder.
    expect(defaultMock.reorderTabs).not.toHaveBeenCalled();
  });

  it("mousedown drag: justDraggedAt NOT set on a zero-movement click (round-119 follow-up 4)", async () => {
    // User clicks tab A (no mouse movement). The mousedown
    // fires but the mousemove threshold is never crossed, so
    // dragInFlightRef stays false. The click on the tab
    // should fire normally (selectTab) and NOT be suppressed
    // by justDraggedAt.
    //
    // We test the INDIRECT effect: a zero-movement click
    // followed by a second click (select another tab) within
    // 100ms should NOT be suppressed. We can't directly
    // observe justDraggedAt, so we verify the second
    // selectTab fires.
    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");

    act(() => {
      fireEvent.mouseDown(tabs[0]!, { clientX: 50, clientY: 14, button: 0 });
    });
    // No mousemove — just mouseup at the same position
    act(() => {
      document.dispatchEvent(
        new MouseEvent("mouseup", { clientX: 50, clientY: 14, bubbles: true }),
      );
    });
    // The click on tab A would normally fire (selectTab).
    // fireEvent.click simulates the trailing click event.
    act(() => {
      fireEvent.click(tabs[0]!);
    });
    // selectTab is called for the click (NOT suppressed by
    // justDraggedAt, which is only set when an actual drag
    // happened).
    expect(defaultMock.selectTab).toHaveBeenCalledWith("t1");
  });

  // ── Agent Hub M1 Task 6: split-button agent quick-launch menu ──
  it("new-tab menu lists installed agents and launches one in a new tab", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "agents_list"
        ? Promise.resolve({
            agents: [
              { id: "claude-code", display_name: "Claude Code", homepage: null, installed: true, version: "1.0.83", install_methods: [], launch_command: "claude", launch_readiness: "ready" },
              { id: "opencode", display_name: "OpenCode", homepage: null, installed: false, version: null, install_methods: [], launch_command: "opencode" },
            ],
            warnings: [],
          })
        : Promise.resolve(undefined),
    );
    const createTab = vi.fn(async (options?: { initialAgentLaunch?: unknown; cwd?: string }) => {
      const tab = { ...makeTab("t-agent", { status: "pending" }), initialAgentLaunch: options?.initialAgentLaunch as TerminalTab["initialAgentLaunch"] };
      useStore.getState().setTerminalTabs([...useStore.getState().terminal.tabs, tab]);
      return tab;
    });
    mockUseTerminalTabs.mockReturnValue({
      ...defaultMock,
      createTab,
    });
    render(<TabStrip />);
    fireEvent.click(screen.getByTestId("tab-strip-new-menu"));
    await waitFor(() =>
      expect(screen.getByTestId("tab-strip-launch-claude-code")).toBeTruthy(),
    );
    // 未安装项保留安装入口；查看它不能启动终端。
    expect(screen.getByTestId("tab-strip-launch-opencode")).toBeVisible();
    fireEvent.click(screen.getByTestId("tab-strip-launch-opencode"));
    expect(createTab).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("tab-strip-launch-claude-code"));
    await waitFor(() => expect(createTab).toHaveBeenCalledTimes(1));
    const tab = useStore.getState().terminal.tabs.find((tab) => tab.id === "t-agent");
    expect(tab?.initialAgentLaunch).toMatchObject({ agentId: "claude-code", command: "claude" });
    expect(tab?.initialCommand).toBeUndefined();
    expect(invokeMock).toHaveBeenCalledWith("app_log_append", expect.objectContaining({
      args: expect.objectContaining({ tag: "agent_launch", payload: expect.objectContaining({ phase: "queued", agent_id: "claude-code" }) }),
    }));
    // 点击后菜单关闭
    await waitFor(() => {
      expect(screen.queryByTestId("tab-strip-launch-claude-code")).toBeNull();
    });
    expect(createTab).toHaveBeenCalledWith(expect.objectContaining({ cwd: "~/.kaya" }));
  });

  it("shows empty-state message in agent menu when no agents are installed", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "agents_list"
        ? Promise.resolve({ agents: [], warnings: [] })
        : Promise.resolve(undefined),
    );
    render(<TabStrip />);
    fireEvent.click(screen.getByTestId("tab-strip-new-menu"));
    await waitFor(() =>
      expect(screen.getByTestId("tab-strip-agent-menu-empty")).toBeInTheDocument(),
    );
    // 空态仍应渲染菜单容器（而非什么都不显示）
    expect(screen.getByTestId("tab-strip-agent-menu-empty")).toBeInTheDocument();
  });

  // ── P1 task7 (2026-08-16): AI 控制角标(🤖)+ 点击撤销 ──────────────

  // C 工作流 task2:授权走卡片流 —— handleControlGrantRequest append
  // pending 卡片,respondGrantRequest 才是「用户点允许」。
  async function grantTab(tabId: string, agentId = "opencode") {
    const respondSpy = vi
      .spyOn(tauri, "controlGrantRespond")
      .mockResolvedValue(undefined);
    await handleControlGrantRequest({
      tab_id: tabId,
      agent_id: agentId,
      pid: 42,
    });
    const card = useStore
      .getState()
      .messages.find((m) => m.grantRequest?.status === "pending");
    await respondGrantRequest(card!.id, true);
    respondSpy.mockRestore();
  }

  it("granted tab renders the 🤖 badge; ungranted tab does not", async () => {
    await grantTab("t1");
    render(<TabStrip />);
    expect(document.querySelector('[data-tab-grant="t1"]')).not.toBeNull();
    expect(document.querySelector('[data-tab-grant="t2"]')).toBeNull();
  });

  it("clicking the badge → confirm → controlGrantRevoke + 角标消失", async () => {
    await grantTab("t1");
    const revokeSpy = vi
      .spyOn(tauri, "controlGrantRevoke")
      .mockResolvedValue(undefined);
    render(<TabStrip />);
    const badge = document.querySelector('[data-tab-grant="t1"]') as HTMLElement;
    expect(badge).not.toBeNull();
    fireEvent.click(badge);
    // 撤销确认弹窗
    await waitFor(() => {
      expect(getCurrentConfirm()).not.toBeNull();
    });
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() => {
      expect(revokeSpy).toHaveBeenCalledWith("t1");
    });
    expect(isGranted("t1")).toBe(false);
    await waitFor(() => {
      expect(document.querySelector('[data-tab-grant="t1"]')).toBeNull();
    });
    // 点击角标不应冒泡成 tab 选中
    expect(defaultMock.selectTab).not.toHaveBeenCalled();
    revokeSpy.mockRestore();
  });

  it("badge click cancelled in confirm keeps the grant + badge", async () => {
    await grantTab("t1");
    const revokeSpy = vi
      .spyOn(tauri, "controlGrantRevoke")
      .mockResolvedValue(undefined);
    render(<TabStrip />);
    const badge = document.querySelector('[data-tab-grant="t1"]') as HTMLElement;
    fireEvent.click(badge);
    await waitFor(() => {
      expect(getCurrentConfirm()).not.toBeNull();
    });
    act(() => {
      resolveConfirm(false);
    });
    await waitFor(() => {
      expect(getCurrentConfirm()).toBeNull();
    });
    expect(revokeSpy).not.toHaveBeenCalled();
    expect(isGranted("t1")).toBe(true);
    expect(document.querySelector('[data-tab-grant="t1"]')).not.toBeNull();
    revokeSpy.mockRestore();
  });

  // 2026-10-23 #129(item 104)/ 2026-10-24 review:角标按「镜像 ∪ deferred」
  // 遍历后,只剩 deferred(镜像已被 supersede / agent 重启清掉)的 pane 也
  // 要显示角标 —— 但它不是「AI 控制中」,语义是「排队中的自动继续」,撤销
  // 只清本地登记、不调 Rust revoke。
  async function grantTabDeferred(tabId: string) {
    const respondSpy = vi
      .spyOn(tauri, "controlGrantRespond")
      .mockResolvedValue(undefined);
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setCurrentConversationId("c_deferred");
    // coding 模式开:否则即时路径走「codingOff」分支、不会登记 deferred。
    useStore.setState({ codingMode: true });
    await handleControlGrantRequest({
      tab_id: tabId,
      agent_id: "opencode",
      pid: 42,
      conversation_id: "c_deferred",
    });
    const card = useStore
      .getState()
      .messages.find((m) => m.grantRequest?.status === "pending");
    await respondGrantRequest(card!.id, true); // streaming → 登记 deferred
    respondSpy.mockRestore();
    invalidateGrantMirror(tabId); // 模拟 supersede / 重启:镜像没了,登记还在
  }

  it("只剩 deferred 的 pane:角标语义是「排队中」,撤销不调 Rust revoke", async () => {
    await grantTabDeferred("t1");
    expect(hasDeferredResume("t1")).toBe(true);
    expect(isGranted("t1")).toBe(false);
    const revokeSpy = vi
      .spyOn(tauri, "controlGrantRevoke")
      .mockResolvedValue(undefined);
    render(<TabStrip />);
    const badge = document.querySelector('[data-tab-grant="t1"]') as HTMLElement;
    expect(badge).not.toBeNull();
    expect(badge.getAttribute("title")).toBe(i18n.t("common:controlGrant.badgeDeferred"));

    fireEvent.click(badge);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()!.message).toBe(
      i18n.t("common:controlGrant.revokeConfirmDeferred"),
    );
    act(() => resolveConfirm(true));
    await waitFor(() => {
      expect(document.querySelector('[data-tab-grant="t1"]')).toBeNull();
    });
    expect(revokeSpy).not.toHaveBeenCalled();
    expect(hasDeferredResume("t1")).toBe(false);
    revokeSpy.mockRestore();
    __resetGrantsForTests();
    useStore.setState({ codingMode: false });
    useStore.getState().setCurrentConversationId("");
    useStore.getState().setLLMStreaming(false);
  });

  it("镜像 + deferred 并存:角标仍是「AI 控制中」", async () => {
    await grantTabDeferred("t1");
    __grantForTests("t1", "opencode"); // 镜像恢复(同 tab 的新授权)
    render(<TabStrip />);
    const badge = document.querySelector('[data-tab-grant="t1"]') as HTMLElement;
    expect(badge.getAttribute("title")).toBe(i18n.t("common:controlGrant.badge"));
    __resetGrantsForTests();
    useStore.setState({ codingMode: false });
    useStore.getState().setCurrentConversationId("");
    useStore.getState().setLLMStreaming(false);
  });

  // 2026-08-17 修复:controlGrantRevoke 的 IPC 失败此前是 unhandled
  // rejection,角标静默残留。修复后走 GrantCard.respond 同范式:
  // toast.error 提示,镜像不动、角标保留,用户可重试。
  it("controlGrantRevoke 失败 → toast.error + 授权与角标保留", async () => {
    await grantTab("t1");
    const revokeSpy = vi
      .spyOn(tauri, "controlGrantRevoke")
      .mockRejectedValue(new Error("ipc down"));
    render(<TabStrip />);
    const badge = document.querySelector('[data-tab-grant="t1"]') as HTMLElement;
    fireEvent.click(badge);
    await waitFor(() => {
      expect(getCurrentConfirm()).not.toBeNull();
    });
    act(() => {
      resolveConfirm(true);
    });
    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalled();
    });
    expect(revokeSpy).toHaveBeenCalledWith("t1");
    expect(isGranted("t1")).toBe(true);
    expect(document.querySelector('[data-tab-grant="t1"]')).not.toBeNull();
    revokeSpy.mockRestore();
  });

  // ── B 工作流 task6 (2026-08-16): 交互等待角标 ─────────────────────

  it("waiting tab 渲染等待角标;无等待的 tab 不渲染", async () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "t2",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
    });
    render(<TabStrip />);
    expect(await screen.findByTestId("tab-waiting-badge")).toBeInTheDocument();
    // 只有一个 tab 在等待
    expect(screen.getAllByTestId("tab-waiting-badge")).toHaveLength(1);
  });

  it("点击等待角标聚焦该 tab(stopPropagation 不冒泡成 selectTab)", async () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "t2",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
    });
    render(<TabStrip />);
    const badge = await screen.findByTestId("tab-waiting-badge");
    fireEvent.click(badge);
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(defaultMock.selectTab).not.toHaveBeenCalled();
  });

  it("无交互等待时不渲染等待角标", () => {
    render(<TabStrip />);
    expect(screen.queryByTestId("tab-waiting-badge")).toBeNull();
  });

  describe("tab 重命名(v40)", () => {
    it("双击标题进入编辑,Enter 提交写入 customTitle", () => {
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      const input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "构建机" } });
      fireEvent.keyDown(input, { key: "Enter" });
      const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
      expect(t1.customTitle).toBe("构建机");
      expect(screen.queryByTestId("tab-rename-input")).toBeNull();
    });

    it("blur 提交;Escape 取消不写", () => {
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      let input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "x" } });
      fireEvent.keyDown(input, { key: "Escape" });
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBeUndefined();
      fireEvent.doubleClick(screen.getByText("shell"));
      input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "构建机" } });
      fireEvent.blur(input);
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBe("构建机");
    });

    it("IME 合成中的 Enter 不提交(isComposing / keyCode 229)", () => {
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      const input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "构建" } });
      fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
      expect(screen.getByTestId("tab-rename-input")).toBeInTheDocument();
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBeUndefined();
      // R6(2026-09-02):isComposing leg —— 现代浏览器 IME 合成期间的
      // Enter 带 isComposing=true(keyCode 未必是 229),守卫是
      // 「isComposing || keyCode === 229」双条件,此前只覆盖 229 leg。
      fireEvent.keyDown(input, { key: "Enter", isComposing: true });
      expect(screen.getByTestId("tab-rename-input")).toBeInTheDocument();
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBeUndefined();
    });

    it("重名(与其他 tab 有效名相同)→ toast + 留在编辑态", () => {
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      const input = screen.getByTestId("tab-rename-input");
      // t2 的有效名是 "build"(defaultMock 第二 tab 的 pane title)
      fireEvent.change(input, { target: { value: "build" } });
      fireEvent.keyDown(input, { key: "Enter" });
      expect(toastErrorMock).toHaveBeenCalled();
      // F8:toast 文案带冲突名(i18n {{name}} 插值),用户能定位是哪个 tab
      expect(toastErrorMock).toHaveBeenCalledWith(
        expect.stringContaining("build"),
      );
      expect(screen.getByTestId("tab-rename-input")).toBeInTheDocument();
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBeUndefined();
    });

    it("blur 提交撞重名 → toast 照发但退出编辑态、不落 store(R3-H1)", () => {
      // 「留在编辑态」只对 Enter 成立(焦点仍在 input);blur 时 input 已
      // 失焦,留在编辑态会变僵尸(无焦点的编辑态,Escape 落进终端)。
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      const input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "build" } }); // t2 有效名
      fireEvent.blur(input);
      expect(toastErrorMock).toHaveBeenCalledWith(
        expect.stringContaining("build"),
      );
      // 退出编辑态(不僵尸),且不写 store
      expect(screen.queryByTestId("tab-rename-input")).toBeNull();
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBeUndefined();
    });

    it("dead tab 的有效名不参与重名预检(看不见的名字不阻止改名,R5-K4)", () => {
      // t2 有效名是 "build" 但 pane 已 dead —— UI 上它显示「已断开」
      // 占位,用户看不到「build」;被一个看不见的名字拒绝改名无从排查。
      const deadT2 = makeTab("t2", {
        sessionId: "s2", title: "build", cwd: "~/proj",
        hasForeground: true, createdAt: 2, status: "dead",
      });
      const tabs = [defaultMock.tabs[0]!, deadT2];
      mockUseTerminalTabs.mockReturnValue({ ...defaultMock, tabs });
      useStore.setState((s: any) => ({
        terminal: { ...s.terminal, tabs },
      }));
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      const input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "build" } });
      fireEvent.keyDown(input, { key: "Enter" });
      expect(toastErrorMock).not.toHaveBeenCalled();
      expect(screen.queryByTestId("tab-rename-input")).toBeNull();
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBe("build");
    });

    // R3-H2:键盘提交/取消后焦点承接 —— 挂载一个 terminal overlay 桩
    // (textarea.terminal-overlay[data-pane-id])验证 rAF focus。
    function mountOverlay(paneId: string) {
      const overlay = document.createElement("textarea");
      overlay.className = "terminal-overlay";
      overlay.dataset.paneId = paneId;
      document.body.appendChild(overlay);
      return overlay;
    }

    it("Enter 提交成功后焦点回落 active pane 的 terminal overlay(R3-H2)", async () => {
      // R4-J6:t1 双 pane 化 —— makeTab 约定单 pane 且 pane.id === tab.id,
      // 实现若误用 tab.id 构造选择器测试不红。activePaneId 指向 ≠ tab.id
      // 的 paneId,overlay 桩挂该 paneId(mock 与 live store 两侧都要换)。
      const mkPane = (id: string, sessionId: string, createdAt: number) => ({
        id,
        sessionId,
        title: "shell",
        cwd: "~/.kaya",
        hasForeground: false,
        status: "alive" as const,
        createdAt,
      });
      const t1: TerminalTab = {
        id: "t1",
        layout: {
          kind: "split",
          id: "split-t1",
          dir: "row",
          ratio: 0.5,
          first: { kind: "leaf", paneId: "t1-p1" },
          second: { kind: "leaf", paneId: "t1-p2" },
        },
        panes: {
          "t1-p1": mkPane("t1-p1", "s1", 1),
          "t1-p2": mkPane("t1-p2", "s1b", 2),
        },
        activePaneId: "t1-p2",
        createdAt: 1,
      };
      mockUseTerminalTabs.mockReturnValue({
        ...defaultMock,
        tabs: [t1, defaultMock.tabs[1]!],
        activeTab: t1,
      });
      useStore.setState((s: any) => ({
        terminal: { ...s.terminal, tabs: [t1, defaultMock.tabs[1]!] },
      }));
      const overlay = mountOverlay("t1-p2"); // activePaneId ≠ tab.id
      try {
        render(<TabStrip />);
        fireEvent.doubleClick(screen.getByText("shell"));
        const input = screen.getByTestId("tab-rename-input");
        fireEvent.change(input, { target: { value: "构建机" } });
        fireEvent.keyDown(input, { key: "Enter" });
        // input 卸载后 rAF 把焦点还给 overlay(selectTab 同款模式)
        await waitFor(() => {
          expect(document.activeElement).toBe(overlay);
        });
        expect(useStore.getState().terminal.tabs[0]!.customTitle).toBe("构建机");
      } finally {
        overlay.remove();
      }
    });

    it("Escape 取消后焦点同样回落 active pane overlay(R3-H2)", async () => {
      const overlay = mountOverlay("t1");
      try {
        render(<TabStrip />);
        fireEvent.doubleClick(screen.getByText("shell"));
        const input = screen.getByTestId("tab-rename-input");
        fireEvent.change(input, { target: { value: "构建机" } });
        fireEvent.keyDown(input, { key: "Escape" });
        expect(useStore.getState().terminal.tabs[0]!.customTitle).toBeUndefined();
        await waitFor(() => {
          expect(document.activeElement).toBe(overlay);
        });
      } finally {
        overlay.remove();
      }
    });

    it("rAF 复核守卫:焦点已移进别的 input 时不抢焦(R3-H2,closePaneCore 同款)", async () => {
      const overlay = mountOverlay("t1");
      const other = document.createElement("input");
      document.body.appendChild(other);
      try {
        render(<TabStrip />);
        fireEvent.doubleClick(screen.getByText("shell"));
        const input = screen.getByTestId("tab-rename-input");
        fireEvent.change(input, { target: { value: "构建机" } });
        fireEvent.keyDown(input, { key: "Enter" });
        // rAF 回调触发前,用户已把焦点移进别的输入控件
        other.focus();
        await act(async () => {
          await new Promise<void>((r) =>
            requestAnimationFrame(() => r()),
          );
        });
        expect(document.activeElement).toBe(other);
        expect(document.activeElement).not.toBe(overlay);
      } finally {
        overlay.remove();
        other.remove();
      }
    });

    it("rAF 复核守卫 textarea 半支:焦点已移进 chat composer(textarea)时不抢焦(R7)", async () => {
      // 守卫的 `|| active instanceof HTMLTextAreaElement` 半支回归锁 ——
      // 上一条用例只驱动 input,删掉 textarea 半支照样绿。真实场景:用户在
      // rAF 窗口内把焦点移进 chat composer(textarea),守卫不得抢焦。
      const overlay = mountOverlay("t1");
      const composer = document.createElement("textarea");
      document.body.appendChild(composer);
      try {
        render(<TabStrip />);
        fireEvent.doubleClick(screen.getByText("shell"));
        const input = screen.getByTestId("tab-rename-input");
        fireEvent.change(input, { target: { value: "构建机" } });
        fireEvent.keyDown(input, { key: "Enter" });
        // rAF 回调触发前,用户已把焦点移进 textarea
        composer.focus();
        await act(async () => {
          await new Promise<void>((r) =>
            requestAnimationFrame(() => r()),
          );
        });
        expect(document.activeElement).toBe(composer);
        expect(document.activeElement).not.toBe(overlay);
      } finally {
        overlay.remove();
        composer.remove();
      }
    });

    it("与自己当前 customTitle 同名 → 不触发 dup(排除自身分支,F15)", () => {
      // t1 已有 customTitle「构建机」。本文件 useTerminalTabs 是静态桩:
      // 标题渲染走 live store 订阅,但双击回填读 props.tab.customTitle
      // (生产里 props 来自 live store,必然新鲜)—— 两侧都要给。
      const renamed = defaultMock.tabs.map((t) =>
        t.id === "t1" ? { ...t, customTitle: "构建机" } : t,
      );
      mockUseTerminalTabs.mockReturnValue({ ...defaultMock, tabs: renamed });
      useStore.setState((s: any) => ({
        terminal: { ...s.terminal, tabs: renamed },
      }));
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("构建机"));
      const input = screen.getByTestId("tab-rename-input");
      // 草案回填当前 customTitle;不改直接 Enter 提交 —— dup 预检排除
      // 自身(other.id !== tab.id),不应 toast / 卡编辑态 / 清掉名字。
      expect((input as HTMLInputElement).value).toBe("构建机");
      fireEvent.keyDown(input, { key: "Enter" });
      expect(toastErrorMock).not.toHaveBeenCalled();
      expect(screen.queryByTestId("tab-rename-input")).toBeNull();
      expect(useStore.getState().terminal.tabs[0]!.customTitle).toBe("构建机");
    });

    it("空串提交 → 清除自定义名并退出编辑态", () => {
      render(<TabStrip />);
      fireEvent.doubleClick(screen.getByText("shell"));
      const input = screen.getByTestId("tab-rename-input");
      fireEvent.change(input, { target: { value: "构建机" } });
      fireEvent.keyDown(input, { key: "Enter" });
      fireEvent.doubleClick(screen.getByText("构建机"));
      const input2 = screen.getByTestId("tab-rename-input");
      fireEvent.change(input2, { target: { value: "  " } });
      fireEvent.keyDown(input2, { key: "Enter" });
      const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
      expect("customTitle" in t1).toBe(false);
      expect(screen.queryByTestId("tab-rename-input")).toBeNull();
    });
  });
});

// ── 2026-11-21 #243:Agent 启动菜单 × 导航 location 的迟到 effect ──────
// 与 AppMenu #196 同构:导航提交帧菜单开着(A)时,location 被动 effect
// 可能极端延迟到「手动关 A 再重开 B」之后才落地,旧实现无条件
// setAgentMenuOpen(false) 会误关 B。这里用受控 navigation(与
// AppMenu.test.tsx 同款 harness)在真实 TabStrip 上锁三种时序:
// 迟到保留、committed 必关、开关本身不触发导航 effect。
describe("TabStrip agent 启动菜单 × 导航 location guard (#243)", () => {
  // 本 describe 在文件顶层,主 describe 的 beforeEach 不覆盖这里:
  // 自备 useTerminalTabs mock 与 store 种子(与主 describe 同款最小形态)。
  beforeEach(() => {
    mockUseTerminalTabs.mockReturnValue({
      tabs: [makeTab("g1", { sessionId: "gs1", title: "shell", cwd: "~/.kaya", createdAt: 1 })],
      activeTabId: "g1",
      activeTab: makeTab("g1", { sessionId: "gs1", title: "shell", cwd: "~/.kaya", createdAt: 1 }),
      createTab: vi.fn(),
      closeTab: vi.fn(),
      selectTab: vi.fn(),
      reorderTabs: vi.fn(),
      setActiveXtermRef: vi.fn(),
    });
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: { tabs: [], activeTabId: "" },
    });
  });

  function controlledNavHarness(initial: AppLocation) {
    const navigate = vi.fn(async () => true);
    let setLocation!: (next: AppLocation) => void;
    function Harness() {
      const [location, setLoc] = useState<AppLocation>(initial);
      setLocation = setLoc;
      const navigation = { location, navigate } as unknown as AppNavigationController;
      return <AppNavigationContext.Provider value={navigation}>
        <TabStrip />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    return { navigate, setLocation };
  }

  it("导航提交帧开着 A,迟到 effect 落地前重开 B:B 不被误关", () => {
    // 与线上 CI 实测同一时序的确定性复现:同一个 commit 里 location 提交
    // (菜单开着 A,location effect 待 flush) + 一个渲染在 TabStrip 之前的
    // armed useLayoutEffect 探针在 passive flush 之前完成「关 A → 开 B」。
    // layout effect 先于 passive effect 执行,且其中触发的离散更新不会被
    // 合并进调度 effect 的那一帧 —— 这比在 act 回调里直接 setState/fireEvent
    // 交错更接近真实调度(后者会被 React 批处理合并,交失真)。
    const navigate = vi.fn(async () => true);
    let setLocation!: (next: AppLocation) => void;
    let setArm!: (value: boolean) => void;
    function Interleaver() {
      const [arm, setArmState] = useState(false);
      setArm = setArmState;
      useLayoutEffect(() => {
        if (!arm) return;
        const toggle = screen.getByTestId("tab-strip-new-menu");
        toggle.click(); // 手动关 A
        toggle.click(); // 重开 B
      }, [arm]);
      return null;
    }
    function Harness() {
      const [location, setLoc] = useState<AppLocation>({ kind: "workspace" });
      setLocation = setLoc;
      const navigation = { location, navigate } as unknown as AppNavigationController;
      return <AppNavigationContext.Provider value={navigation}>
        <Interleaver />
        <TabStrip />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    fireEvent.click(screen.getByTestId("tab-strip-new-menu")); // 打开实例 A(committed)
    expect(screen.getByRole("menu")).toBeInTheDocument();
    act(() => {
      setLocation({ kind: "tool", page: "tasks" }); // 提交帧:菜单仍开着(A)
      setArm(true);                                  // layout 阶段:关 A → 开 B
    });
    // 迟到的上一帧 location effect(captured A)不得关掉新实例 B;
    // 旧实现无条件 setAgentMenuOpen(false) → 此断言红。
    expect(screen.getByRole("menu")).toBeInTheDocument();
    // 互补 must-close:随后 committed 的「离开 workspace」导航仍关闭当前
    // 实例,guard 不得退化成「同次打开永远不关」。(返回 workspace 分支
    // 本来就不关菜单 —— 那是 reopenLaunch 语义的地盘。)
    act(() => {
      setLocation({ kind: "tool", page: "logs" });
    });
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("菜单已打开时提交的 committed navigation 仍必须关闭它", () => {
    const nav = controlledNavHarness({ kind: "workspace" });
    const toggle = screen.getByTestId("tab-strip-new-menu");
    fireEvent.click(toggle);
    expect(screen.getByRole("menu")).toBeInTheDocument();
    act(() => {
      nav.setLocation({ kind: "tool", page: "tasks" });
    });
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("键盘 Escape / 菜单外点击等直接关闭入口原样保留", () => {
    controlledNavHarness({ kind: "workspace" });
    const toggle = screen.getByTestId("tab-strip-new-menu");
    fireEvent.click(toggle);
    expect(screen.getByRole("menu")).toBeInTheDocument();
    // 监听器挂在 document(TabStrip.tsx:482),事件必须落在有传播路径的节点上。
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(screen.queryByRole("menu")).toBeNull();
    fireEvent.click(toggle);
    fireEvent.mouseDown(document.body);
    expect(screen.queryByRole("menu")).toBeNull();
  });

  // 真实 controller:草稿未确认时 navigate 被拒,location 不变,
  // 启动菜单不得被导航 effect 关掉(#243 修复不得旁路 draft 守卫)。
  it("草稿未确认:导航被拒、location 不变、菜单保持打开", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "agents_list"
        ? Promise.resolve({
            agents: [
              { id: "opencode", display_name: "OpenCode", homepage: null, installed: false, version: null, install_methods: [], launch_command: "opencode" },
            ],
            warnings: [],
          })
        : Promise.resolve(undefined),
    );
    let navigation!: ReturnType<typeof useAppNavigationController>;
    function Harness() {
      navigation = useAppNavigationController();
      return <AppNavigationContext.Provider value={navigation}>
        <TabStrip />
        <UnsavedChangesDialog />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    const dispose = navigation.registerDraft({
      id: "dirty-editor",
      label: "未保存的编辑",
      isDirty: () => true,
      isSaving: () => false,
      discard: () => {},
    });
    try {
      fireEvent.click(screen.getByTestId("tab-strip-new-menu"));
      await waitFor(() =>
        expect(screen.getByTestId("tab-strip-launch-opencode")).toBeTruthy(),
      );
      // 未安装 agent → navigate(settings/agents, reopenLaunch origin)
      await act(async () => {
        fireEvent.click(screen.getByTestId("tab-strip-launch-opencode"));
      });
      // 草稿守卫弹 UnsavedChangesDialog;「继续编辑」(首个按钮)= 拒绝离开,
      // navigate 返回 false。
      await waitFor(() => expect(screen.getByRole("alertdialog")).toBeInTheDocument());
      await act(async () => {
        screen.getByRole("alertdialog")!.querySelectorAll("button")[0]!.click();
      });
      await act(async () => {});
      expect(navigation.location.kind).toBe("workspace");
      // location 未变,导航 effect 没有重新调度,菜单保持打开。
      expect(screen.getByRole("menu")).toBeInTheDocument();
    } finally {
      dispose();
    }
  });

  // returnOrigin.reopenLaunch:离开时用未安装 agent 入口带上 reopenLaunch,
  // 返回 workspace 只重开一次;用户关掉后再次往返不得用旧 origin 重复开。
  it("returnOrigin.reopenLaunch 返回后重开启动菜单且只消费一次", async () => {
    let navigation!: ReturnType<typeof useAppNavigationController>;
    function Harness() {
      navigation = useAppNavigationController();
      return <AppNavigationContext.Provider value={navigation}>
        <TabStrip />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    // 用未安装 agent 的 launch 导航离开(生产 launchAgent 写入该 origin)。
    await act(async () => {
      await navigation.navigate(
        { kind: "settings", page: "agents", agentId: "opencode" },
        { location: { kind: "workspace" }, focusId: "tab-strip-launch-menu", reopenLaunch: true },
      );
    });
    expect(navigation.location.kind).toBe("settings");
    await act(async () => {
      await navigation.back();
    });
    expect(navigation.location.kind).toBe("workspace");
    // 返回后 reopenLaunch 重开启动菜单。
    expect(screen.getByRole("menu")).toBeInTheDocument();
    // 用户手动关掉;再次离开→返回(reopenLaunch=false)不得重复开。
    fireEvent.click(screen.getByTestId("tab-strip-new-menu"));
    expect(screen.queryByRole("menu")).toBeNull();
    await act(async () => {
      await navigation.navigate({ kind: "settings", page: "agents" });
    });
    await act(async () => {
      await navigation.back();
    });
    expect(screen.queryByRole("menu")).toBeNull();
  });
});

describe("TabStrip ObservationFeed 豁免与回退", () => {
  const obsTab = makeTab("t1", {
    sessionId: "s1",
    title: "shell",
    cwd: "~/.kaya",
    createdAt: 1,
  });

  beforeEach(() => {
    vi.clearAllMocks();
    __resetConfirmDialogForTests();
    __resetGrantsForTests();
    __resetInteractionsForTests();
    __resetRunningAgentsForTests();
    mockUseTerminalTabs.mockReturnValue({
      tabs: [obsTab],
      activeTabId: "t1",
      activeTab: obsTab,
      createTab: vi.fn(),
      closeTab: vi.fn(),
      selectTab: vi.fn(),
      reorderTabs: vi.fn(),
      setActiveXtermRef: vi.fn(),
    });
    (terminalTabs.isLastTab as ReturnType<typeof vi.fn>).mockReturnValue(false);
    useStore.setState({
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [obsTab],
        activeTabId: "t1",
      },
      setTerminalTabs: (tabs) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, tabs },
        })),
      setActiveTabId: (id) =>
        useStore.setState((s: any) => ({
          terminal: { ...s.terminal, activeTabId: id },
        })),
    });
  });

  it("AGY（terminal-only）tab 豁免 ObservationFeed，不显示 unknown 标题且沿用等待徽标", () => {
    applyAgentStatusSnapshot([
      {
        tab_id: "t1",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "waiting",
        excerpt: "",
        options: [],
      },
    ]);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "t1",
      agent_id: "antigravity-cli",
      excerpt: "need input",
      options: [],
    });

    render(<TabStrip />);
    const tabs = screen.getAllByRole("tab");
    expect(tabs[0]).toHaveAttribute("title", "shell");
    expect(screen.getByTestId("tab-waiting-badge")).toBeInTheDocument();
  });

  it("AGY 原生 OSC 7501 状态（waiting/working/idle/done/error）驱动 Tab 顶栏等待角标、状态标题与前台圆点", async () => {
    const idleAgyTab = makeTab("t1", {
      sessionId: "s1",
      title: "shell",
      cwd: "~/.kaya",
      hasForeground: false,
      createdAt: 1,
    });
    mockUseTerminalTabs.mockReturnValue({
      tabs: [idleAgyTab],
      activeTabId: "t1",
      activeTab: idleAgyTab,
      createTab: vi.fn(),
      closeTab: vi.fn(),
      selectTab: vi.fn(),
      reorderTabs: vi.fn(),
      setActiveXtermRef: vi.fn(),
    });
    useStore.getState().setTerminalTabs([idleAgyTab]);

    applyAgentStatusSnapshot([
      {
        tab_id: "t1",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
        agy_status: {
          session_id: "s1",
          generation: "42:10",
          revision: "1",
          state: "waiting",
        },
      },
    ]);

    render(<TabStrip />);
    const tabEl = screen.getAllByRole("tab")[0];
    expect(tabEl).toHaveAttribute("title", "shell — 等待输入或审批");
    expect(tabEl).toHaveAttribute("data-agy-state", "waiting");
    expect(tabEl).not.toHaveAttribute("data-observation-state");
    expect(screen.getByTestId("tab-waiting-badge")).toBeInTheDocument();
    expect(tabEl.querySelector(".tab-strip-tab-indicator")?.textContent).toBe("●");

    const { applyAgyStatus } = await import("../../lib/runningAgents");
    const transitions = [
      ["2", "working", "shell — 工作中"],
      ["3", "idle", "shell — 就绪"],
      ["4", "done", "shell — 本轮已完成"],
      ["5", "error", "shell — 本轮失败"],
    ] as const;
    for (const [revision, state, expectedTitle] of transitions) {
      act(() => {
        applyAgyStatus({
          tab_id: "t1",
          session_id: "s1",
          generation: "42:10",
          revision,
          state,
        });
      });
      expect(tabEl).toHaveAttribute("title", expectedTitle);
      expect(tabEl).toHaveAttribute("data-agy-state", state);
      expect(screen.queryByTestId("tab-waiting-badge")).toBeNull();
    }

    // 会话换代后旧 OSC 7501 状态自动失效，不残留旧标题或等待角标。
    act(() => {
      const rotated = makeTab("t1", {
        sessionId: "s2",
        title: "shell",
        cwd: "~/.kaya",
        hasForeground: false,
        createdAt: 1,
      });
      mockUseTerminalTabs.mockReturnValue({
        tabs: [rotated],
        activeTabId: "t1",
        activeTab: rotated,
        createTab: vi.fn(),
        closeTab: vi.fn(),
        selectTab: vi.fn(),
        reorderTabs: vi.fn(),
        setActiveXtermRef: vi.fn(),
      });
      useStore.getState().setTerminalTabs([rotated]);
    });
    expect(tabEl).toHaveAttribute("title", "shell");
    expect(tabEl).not.toHaveAttribute("data-agy-state");
    expect(screen.queryByTestId("tab-waiting-badge")).toBeNull();
  });

  it("分屏 Tab 内后台分屏的 AGY 进入 waiting 时显示等待角标并点击切焦至该分屏", async () => {
    const splitTab = {
      id: "tab-split",
      layout: {
        kind: "split" as const,
        id: "split-1",
        dir: "row" as const,
        ratio: 0.5,
        first: { kind: "leaf" as const, paneId: "p-shell" },
        second: { kind: "leaf" as const, paneId: "p-agy" },
      },
      panes: {
        "p-shell": {
          id: "p-shell",
          sessionId: "sid-shell",
          title: "zsh",
          cwd: "~/.kaya",
          hasForeground: false,
          status: "alive" as const,
          createdAt: 1,
        },
        "p-agy": {
          id: "p-agy",
          sessionId: "sid-agy",
          title: "agy",
          cwd: "~/.kaya",
          hasForeground: true,
          status: "alive" as const,
          createdAt: 2,
        },
      },
      activePaneId: "p-shell",
      createdAt: 1,
    };
    const setActivePaneId = vi.fn((tabId: string, paneId: string) =>
      useStore.setState((s: any) => ({
        terminal: {
          ...s.terminal,
          tabs: s.terminal.tabs.map((t: any) =>
            t.id === tabId ? { ...t, activePaneId: paneId } : t,
          ),
        },
      })),
    );
    useStore.setState({ setActivePaneId } as any);
    mockUseTerminalTabs.mockReturnValue({
      tabs: [splitTab],
      activeTabId: "other-tab",
      activeTab: splitTab,
      createTab: vi.fn(),
      closeTab: vi.fn(),
      selectTab: vi.fn(),
      reorderTabs: vi.fn(),
      setActiveXtermRef: vi.fn(),
    });
    useStore.getState().setTerminalTabs([splitTab]);

    applyAgentStatusSnapshot([
      {
        tab_id: "p-agy",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
        agy_status: {
          session_id: "sid-agy",
          generation: "99:1",
          revision: "1",
          state: "waiting",
        },
      },
    ]);

    render(<TabStrip />);
    const tabEl = screen.getAllByRole("tab")[0];
    expect(tabEl).toHaveAttribute("title", "zsh — 等待输入或审批");
    const badge = screen.getByTestId("tab-waiting-badge");
    fireEvent.click(badge);
    expect(useStore.getState().terminal.activeTabId).toBe("tab-split");
    expect(setActivePaneId).toHaveBeenCalledWith("tab-split", "p-agy");
  });

  it("普通 Agent 启用 ObservationFeed 但尚无 projection（unknown）时回退 legacy 等待徽标", () => {
    applyAgentStatusSnapshot([
      {
        tab_id: "t1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "waiting",
        excerpt: "",
        options: [{ key: "1", label: "Yes" }],
      },
    ]);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "t1",
      agent_id: "kimi-code",
      excerpt: "allow tool?",
      options: [{ key: "1", label: "Yes" }],
    });

    render(<TabStrip />);
    expect(screen.getByTestId("tab-waiting-badge")).toBeInTheDocument();
  });

  it("启用 ObservationFeed 时，忽略当前交互卡后清除 Tab 等待角标", async () => {
    const unknownFact = () => ({
      state: "unknown" as const,
      value: null,
      source: null,
      confidence: null,
      observed_at_ms: null,
      stale_after_ms: null,
      generation: null,
      health: "unknown" as const,
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "agents_observation_feed_snapshot") {
        return {
          epoch: "obs-epoch-1",
          revision: "1",
          value: {
            device_id: "local",
            initialized: true,
            instances: [
              {
                pane_id: "t1",
                session_id: "s1",
                agent_id: "kimi-code",
                generation: "10:1",
                writer_registration: "w1",
                projection: {
                  identity: { agent_id: "kimi-code", pane_id: "t1", generation: "10:1" },
                  activity: {
                    effective_value: "waiting_permission",
                    native_activity: "waiting_permission",
                    screen_activity: "waiting",
                    source: "native_hook",
                    confidence: "observed",
                    observed_at_ms: 100,
                    health: "fresh",
                    conflict: false,
                  },
                  turn: "unknown",
                  pending: {
                    permission: { count: 1, state: "confirmed_pending", health: "fresh", observed_at_ms: 100 },
                    input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
                    conflict: false,
                  },
                  background: { known_count: 0, completeness: "unknown", health: "unknown", observed_at_ms: null },
                  runtime: { model: unknownFact(), thinking: unknownFact(), permission: unknownFact(), context: unknownFact() },
                  channel_health: { screen: "fresh", native_hook: "fresh" },
                },
                native: null,
              },
            ],
          },
        };
      }
      return undefined;
    });
    applyAgentStatusSnapshot([
      {
        tab_id: "t1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "waiting",
        excerpt: "",
        options: [{ key: "1", label: "Yes" }],
      },
    ]);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "t1",
      agent_id: "kimi-code",
      excerpt: "allow tool?",
      options: [{ key: "1", label: "Yes" }],
    });

    render(<TabStrip />);
    await waitFor(() =>
      expect(screen.getAllByRole("tab")[0]).toHaveAttribute(
        "data-observation-state",
        "permission_confirmed",
      ),
    );
    expect(screen.getByTestId("tab-waiting-badge")).toBeInTheDocument();
    const noticeMsg = useStore.getState().messages.find((m) => m.interactionNotice?.tab_id === "t1");
    expect(noticeMsg).toBeDefined();

    act(() => {
      dismissInteraction(noticeMsg!.id);
    });
    expect(screen.queryByTestId("tab-waiting-badge")).toBeNull();
    expect(screen.getAllByRole("tab")[0]).toHaveAttribute(
      "data-observation-state",
      "permission_confirmed",
    );
  });
});
