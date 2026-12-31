// TerminalPanelMulti — round-76 mount-all-and-hide-inactive behavior.
//
// The user complaint (round-75 follow-up):
//   - Round-75's TerminalPanelWrapper rendered only the active tab's
//     <Terminal>, so a tab switch remounted xterm and wiped scrollback.
//   - The CLAUDE.md spec called this "acceptable per spec §Architecture",
//     but real users find it unusable — switching tabs feels like "the
//     whole xterm restarts every time you look away".
//
// TerminalPanelMulti (round-76) renders one <Terminal> per tab, hiding
// inactive ones via the HTML `hidden` attribute (= `display: none`).
// xterm.js happily keeps its scrollback live while hidden — verified in
// Chromium and WKWebView — so a tab switch is now a single CSS toggle
// instead of an xterm rebuild.
//
// These tests assert the wrapper's structural contract: N tabs ⇒ N panels
// rendered exactly once, with `hidden` correctly toggling which one the
// user sees.  The mock <Terminal> uses a render counter + unmount effect
// so we can verify remount-on-switch stays at zero — the actual invariant
// the scrollback fix relies on (rebuild xterm ⇒ lose scrollback).

import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, cleanup } from "@testing-library/react";
import { TerminalPanelMulti } from "../TerminalPanelMulti";
import type { TerminalPane, TerminalTab } from "../../lib/store";

// Per-tab mount/render tracking.  `mountCount` increments when React runs
// the mount useEffect; `renderCount` increments on every render call (mount
// + every re-render).  When a tab remounts, `mountCount` jumps while
// `renderCount` advances by exactly 1.
const mountCount = new Map<string, number>();
const renderCount = new Map<string, number>();
const unmountCount = new Map<string, number>();

beforeEach(() => {
  mountCount.clear();
  renderCount.clear();
  unmountCount.clear();
  cleanup();
});

vi.mock("../Terminal", () => ({
  Terminal: ({ tabId, pane }: { tabId?: string; pane?: TerminalPane }) => {
    const id = pane?.id ?? tabId ?? "";
    renderCount.set(id, (renderCount.get(id) ?? 0) + 1);
    React.useEffect(() => {
      mountCount.set(id, (mountCount.get(id) ?? 0) + 1);
      return () => {
        unmountCount.set(id, (unmountCount.get(id) ?? 0) + 1);
      };
      // empty deps: counts the mount (and unmount) of THIS Terminal
      // instance, not subsequent re-renders.  This is the discriminator
      // between "remounted" (mountCount jumps) and "re-rendered"
      // (renderCount jumps but mountCount stays).
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);
    return <div data-testid={`terminal-${id}`} data-pane-id={id} />;
  },
}));

// React import shim so the mock's useEffect works.  Required because
// vi.mock is hoisted above this import.
import * as React from "react";
void React;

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

function makeTabs(count: number): TerminalTab[] {
  return Array.from({ length: count }, (_, i) =>
    makeTab(`tab_${i + 1}`, {
      sessionId: `sess_${i + 1}`,
      title: i === 0 ? "shell" : `tab ${i + 1}`,
      cwd: "~/.kaya",
      createdAt: 1000 + i,
    }),
  );
}

describe("TerminalPanelMulti — round-76 mount-all behavior", () => {
  it("renders one panel per tab", () => {
    const tabs = makeTabs(3);
    const { container } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />,
    );
    const panels = container.querySelectorAll('[data-testid="terminal-panel"]');
    expect(panels.length).toBe(3);
  });

  it("hides inactive tabs via the HTML hidden attribute", () => {
    const tabs = makeTabs(3);
    const { container } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_2" />,
    );
    const panels = container.querySelectorAll(
      '[data-testid="terminal-panel"]',
    ) as NodeListOf<HTMLElement>;
    expect(panels[0].hasAttribute("hidden")).toBe(true); // tab_1 inactive
    expect(panels[1].hasAttribute("hidden")).toBe(false); // tab_2 active
    expect(panels[2].hasAttribute("hidden")).toBe(true); // tab_3 inactive
  });

  it("switching active tab does NOT remount any terminal (mount counts stay)", () => {
    const tabs = makeTabs(3);
    const { rerender } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />,
    );
    // After the initial render, each tab has been mounted exactly once.
    expect(mountCount.get("tab_1")).toBe(1);
    expect(mountCount.get("tab_2")).toBe(1);
    expect(mountCount.get("tab_3")).toBe(1);
    expect(unmountCount.get("tab_1")).toBeUndefined();

    // Switch active from tab_1 → tab_2.  This is the critical scrollback
    // invariant: xterms must NOT be destroyed and rebuilt.  mount counts
    // must stay at 1; unmount counts must stay at 0; render counts may
    // advance (re-render is fine, remount is not).
    rerender(<TerminalPanelMulti tabs={tabs} activeTabId="tab_2" />);
    expect(mountCount.get("tab_1")).toBe(1);
    expect(mountCount.get("tab_2")).toBe(1);
    expect(mountCount.get("tab_3")).toBe(1);
    expect(unmountCount.get("tab_1")).toBeUndefined();
    expect(unmountCount.get("tab_2")).toBeUndefined();
    expect(unmountCount.get("tab_3")).toBeUndefined();

    // Switch back to tab_1.  Same invariant.
    rerender(<TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />);
    expect(mountCount.get("tab_1")).toBe(1);
    expect(mountCount.get("tab_2")).toBe(1);
    expect(mountCount.get("tab_3")).toBe(1);
    expect(unmountCount.get("tab_1")).toBeUndefined();
  });

  it("reorder of tabs preserves the same Terminal instances (React key)", () => {
    const tabs = makeTabs(3);
    const { rerender } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />,
    );
    const mountsBefore = new Map(mountCount);

    // Reorder.  The same 3 tabIds appear but in different positions.
    // React's `key={tab.id}` keeps the matching <Terminal> mounted and
    // reassigns the parent's slot — no unmount/remount cycle.
    const reordered = [tabs[2], tabs[0], tabs[1]];
    rerender(<TerminalPanelMulti tabs={reordered} activeTabId="tab_2" />);

    expect(mountCount.get("tab_1")).toBe(mountsBefore.get("tab_1"));
    expect(mountCount.get("tab_2")).toBe(mountsBefore.get("tab_2"));
    expect(mountCount.get("tab_3")).toBe(mountsBefore.get("tab_3"));
    expect(unmountCount.get("tab_1")).toBeUndefined();
    expect(unmountCount.get("tab_2")).toBeUndefined();
    expect(unmountCount.get("tab_3")).toBeUndefined();
  });

  it("renders zero panels when there are zero tabs", () => {
    const { container } = render(
      <TerminalPanelMulti tabs={[]} activeTabId="" />,
    );
    expect(
      container.querySelectorAll('[data-testid="terminal-panel"]').length,
    ).toBe(0);
  });

  it("tags each panel with data-tab-id for E2E targeting", () => {
    const tabs = makeTabs(2);
    const { container } = render(
      <TerminalPanelMulti tabs={tabs} activeTabId="tab_1" />,
    );
    const panels = Array.from(
      container.querySelectorAll('[data-testid="terminal-panel"]'),
    );
    expect((panels[0] as HTMLElement).getAttribute("data-tab-id")).toBe("tab_1");
    expect((panels[1] as HTMLElement).getAttribute("data-tab-id")).toBe("tab_2");
  });
});
