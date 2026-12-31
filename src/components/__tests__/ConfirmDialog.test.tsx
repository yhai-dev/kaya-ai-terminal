// Round-90c review: tests for the custom ConfirmDialog component itself
// (not just the confirmDialog singleton). Covers:
//   - renders via portal when askConfirm is called
//   - OK / Cancel button click handlers
//   - Esc key handler (with IME composition guard)
//   - Backdrop click handler
//   - Focus trap (Tab cycles between OK and Cancel)
//   - Position prop (app-center vs shell-pane-center) → CSS class + inline style
//   - aria attributes
//   - subscribeConfirm snapshot safety (subscribers that unsubscribe during
//     dispatch don't break the iteration — verified via mock fn that calls
//     its own unsubscribe inside the callback)

import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { render, screen, act, fireEvent, waitFor } from "@testing-library/react";
import { ConfirmDialog } from "../ConfirmDialog";
import {
  askConfirm,
  resolveConfirm,
  getCurrentConfirm,
  __resetConfirmDialogForTests,
  subscribeConfirm,
} from "../../lib/confirmDialog";

// Round-96 (2026-07-09): dark-app palette lock. Read the CSS source
// as text (vite's jsdom env doesn't expose .css-as-stylesheet for
// source imports) and assert the pre-round-96 `--color-*` variables
// + light fallback hex codes do NOT appear in any **rule body**.
// (Comments documenting the round-96 fix mention the old tokens by
// name, so we strip `/* ... */` blocks first to avoid false-positives
// on doc references.)
const CONFIRM_CSS_RAW = readFileSync(
  resolve(__dirname, "../ConfirmDialog.css"),
  "utf8",
);
const CONFIRM_CSS = CONFIRM_CSS_RAW.replace(/\/\*[\s\S]*?\*\//g, "");

describe("ConfirmDialog component", () => {
  beforeEach(() => {
    __resetConfirmDialogForTests();
  });

  afterEach(() => {
    __resetConfirmDialogForTests();
  });

  it("renders nothing when no dialog is pending", () => {
    render(<ConfirmDialog />);
    expect(screen.queryByTestId("confirm-dialog")).toBeNull();
  });

  it("renders the dialog when askConfirm is called (via Portal)", async () => {
    render(<ConfirmDialog />);
    act(() => {
      // Don't await — let the modal stay open so we can inspect the DOM.
      void askConfirm({ message: "test message" });
    });
    await waitFor(() =>
      expect(screen.getByTestId("confirm-dialog")).toBeInTheDocument(),
    );
    expect(screen.getByText("test message")).toBeInTheDocument();
    // Cleanup: dismiss so the next test starts clean.
    act(() => {
      resolveConfirm(true);
    });
  });

  it("OK button click resolves the promise as true", async () => {
    render(<ConfirmDialog />);
    let result: boolean | null = null;
    act(() => {
      void askConfirm({ message: "test" }).then((ok) => {
        result = ok;
      });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog-ok"));
    act(() => {
      fireEvent.click(screen.getByTestId("confirm-dialog-ok"));
    });
    await waitFor(() => expect(result).toBe(true));
  });

  it("Cancel button click resolves the promise as false", async () => {
    render(<ConfirmDialog />);
    let result: boolean | null = null;
    act(() => {
      void askConfirm({ message: "test" }).then((ok) => {
        result = ok;
      });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog-cancel"));
    act(() => {
      fireEvent.click(screen.getByTestId("confirm-dialog-cancel"));
    });
    await waitFor(() => expect(result).toBe(false));
  });

  it("Escape key resolves the promise as false", async () => {
    render(<ConfirmDialog />);
    let result: boolean | null = null;
    act(() => {
      void askConfirm({ message: "test" }).then((ok) => {
        result = ok;
      });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog"));
    act(() => {
      fireEvent.keyDown(window, { key: "Escape" });
    });
    await waitFor(() => expect(result).toBe(false));
  });

  it("Escape during IME composition (isComposing) does NOT resolve", async () => {
    render(<ConfirmDialog />);
    let result: boolean | null = null;
    act(() => {
      void askConfirm({ message: "test" }).then((ok) => {
        result = ok;
      });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog"));
    // Esc with isComposing=true → IME cancel (should NOT resolve dialog)
    act(() => {
      fireEvent.keyDown(window, {
        key: "Escape",
        isComposing: true,
        keyCode: 229,
      });
    });
    // Give microtasks a chance to run.
    await act(async () => {});
    expect(result).toBeNull();
    // Cleanup: cancel for real so the test doesn't leak.
    act(() => {
      fireEvent.keyDown(window, { key: "Escape" });
    });
  });

  it("Backdrop click resolves the promise as false", async () => {
    render(<ConfirmDialog />);
    let result: boolean | null = null;
    act(() => {
      void askConfirm({ message: "test" }).then((ok) => {
        result = ok;
      });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog-overlay"));
    act(() => {
      fireEvent.mouseDown(screen.getByTestId("confirm-dialog-overlay"));
    });
    await waitFor(() => expect(result).toBe(false));
  });

  it("uses shell-pane-center CSS class when position='shell-pane-center'", async () => {
    render(<ConfirmDialog />);
    act(() => {
      void askConfirm({
        message: "test",
        title: "tab1",
        position: "shell-pane-center",
      });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog"));
    const dialog = screen.getByTestId("confirm-dialog");
    expect(dialog.className).toContain("confirm-dialog--shell-pane");
    expect(dialog.className).not.toContain("confirm-dialog--app-center");
  });

  it("uses app-center CSS class when position='app-center'", async () => {
    render(<ConfirmDialog />);
    act(() => {
      void askConfirm({ message: "test", title: "x", position: "app-center" });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog"));
    const dialog = screen.getByTestId("confirm-dialog");
    expect(dialog.className).toContain("confirm-dialog--app-center");
    expect(dialog.className).not.toContain("confirm-dialog--shell-pane");
  });

  it("has correct aria attributes for accessibility", async () => {
    render(<ConfirmDialog />);
    act(() => {
      void askConfirm({ message: "msg", title: "ttl" });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog"));
    const dialog = screen.getByTestId("confirm-dialog");
    expect(dialog.getAttribute("role")).toBe("alertdialog");
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect(dialog.getAttribute("aria-labelledby")).toBe(
      "confirm-dialog-title",
    );
    expect(dialog.getAttribute("aria-describedby")).toBe(
      "confirm-dialog-message",
    );
  });

  it("Tab from Cancel wraps focus to OK (focus trap)", async () => {
    render(<ConfirmDialog />);
    act(() => {
      void askConfirm({ message: "test" });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog-cancel"));
    const cancelBtn = screen.getByTestId("confirm-dialog-cancel");
    const okBtn = screen.getByTestId("confirm-dialog-ok");
    cancelBtn.focus();
    expect(document.activeElement).toBe(cancelBtn);
    act(() => {
      fireEvent.keyDown(window, { key: "Tab" });
    });
    expect(document.activeElement).toBe(okBtn);
  });

  it("Shift+Tab from OK wraps focus to Cancel (focus trap)", async () => {
    render(<ConfirmDialog />);
    act(() => {
      void askConfirm({ message: "test" });
    });
    await waitFor(() => screen.getByTestId("confirm-dialog-ok"));
    const cancelBtn = screen.getByTestId("confirm-dialog-cancel");
    const okBtn = screen.getByTestId("confirm-dialog-ok");
    okBtn.focus();
    expect(document.activeElement).toBe(okBtn);
    act(() => {
      fireEvent.keyDown(window, { key: "Tab", shiftKey: true });
    });
    expect(document.activeElement).toBe(cancelBtn);
  });
});

describe("confirmDialog singleton — subscribeConfirm snapshot safety", () => {
  beforeEach(() => {
    __resetConfirmDialogForTests();
  });

  afterEach(() => {
    __resetConfirmDialogForTests();
  });

  it("subscribers that unsubscribe during dispatch don't break iteration", () => {
    // Two subscribers. First one unsubscribes itself inside its callback.
    // Second one should still fire on EVERY notify. notify() fires twice
    // per dialog (once on askConfirm, once on resolveConfirm), so we
    // expect both subscribers to fire on the first notify, then only
    // the SECOND one on the second notify (since first already unsubscribed).
    // Without the snapshot, V8's Set iterator could skip elements.
    const calls: string[] = [];
    let secondUnsub: (() => void) | null = null;
    const firstUnsub = subscribeConfirm(() => {
      calls.push("first");
      firstUnsub(); // unsubscribe self
    });
    secondUnsub = subscribeConfirm(() => {
      calls.push("second");
    });

    const promise = askConfirm({ message: "x" });
    resolveConfirm(true);
    return promise.then(() => {
      // First notify: both fire (first then unsubscribes).
      // Second notify: only second fires.
      expect(calls).toEqual(["first", "second", "second"]);
      // Cleanup
      firstUnsub();
      secondUnsub?.();
    });
  });

  // Round-91 覆盖率补:confirmDialog.ts:55-57 (新 askConfirm 取消
  // 前一个 pending 路径)。语义:同一时刻只允许一个 pending dialog,
  // 新 askConfirm 进来时前一个 Promise resolve(false),这样前一个
  // caller 的 \`if (ok) closeTab(...)\` 分支不会跑(避免 stale
  // close 越过新 dialog 的用户选择)。
  it("new askConfirm cancels prior pending dialog (resolves it false)", async () => {
    let firstResolveValue: boolean | null = null;
    let secondResolveValue: boolean | null = null;
    const firstPromise = askConfirm({ message: "first" }).then((ok) => {
      firstResolveValue = ok;
    });
    // 第一个 askConfirm 没 resolve,第二个进来 → 第一个 resolve(false)
    const secondPromise = askConfirm({ message: "second" }).then((ok) => {
      secondResolveValue = ok;
    });
    // 第一个 askConfirm 的 .then 是 microtask,需要 await flush
    await Promise.resolve();
    // 第一个 Promise 已经被 resolve(false)
    expect(firstResolveValue).toBe(false);
    // 第二个还 pending
    expect(secondResolveValue).toBeNull();
    // resolve 第二个
    resolveConfirm(true);
    await Promise.all([firstPromise, secondPromise]);
    expect(secondResolveValue).toBe(true);
  });

  // Round-91 覆盖率补:confirmDialog.ts:89 (resolveConfirm 在
  // 没有 pending dialog 时 early-return,no-op 静默)。这条之前
  // 没被显式单测(没 dialog 时调 resolveConfirm 是 silent noop,
  // 没有任何副作用 → 测试也只能断言"没 throw 没 panic")。
  it("resolveConfirm with no pending dialog is a no-op (no throw, no state change)", () => {
    // 没 askConfirm 调过,直接 resolveConfirm
    expect(() => resolveConfirm(true)).not.toThrow();
    expect(() => resolveConfirm(false)).not.toThrow();
    // 仍然没 currentState
    expect(getCurrentConfirm()).toBeNull();
  });
});

// Round-96 (2026-07-09): palette regression lock. Pre-round-96
// ConfirmDialog used a `--color-bg-elevated / --color-text /
// --color-bg-button / --color-border` naming (a different design
// system) with light-mode hex fallbacks (#fff / #1a1a1a / #f3f4f6 /
// #e5e7eb) AND a blue OK button (#4f8cff). On our dark-app surface,
// the dialog rendered as a stark white card with light-gray buttons
// and a foreign blue OK — even in OS dark mode the override block
// only covered part of the dialog box.
//
// The round-96 fix swaps all references to App.css tokens
// (--bg-soft / --text / --accent / --border / --text-dim) so the
// dialog sits in the same F1-yellow/red dark palette as every
// other surface in the app. Locks below grep the CSS source for
// the pre-round-96 patterns.
describe("ConfirmDialog palette alignment (round-96 lock)", () => {
  it("does NOT use the pre-round-96 --color-* foreign design-system tokens", () => {
    const FOREIGN_TOKENS = [
      "--color-bg-elevated",
      "--color-text",
      "--color-text-muted",
      "--color-bg-button",
      "--color-bg-button-hover",
      "--color-border",
    ];
    for (const token of FOREIGN_TOKENS) {
      expect(CONFIRM_CSS).not.toContain(token);
    }
  });

  it("does NOT use the pre-round-96 light-mode hex fallbacks", () => {
    // Pre-round-96 fallbacks: #fff / #666 / #f3f4f6 / #e5e7eb were
    // the dialog-body background and Cancel-button surface — the
    // visible "stark white card on dark app" bug. App.css tokens
    // are dark-aligned so these should all be gone.
    //
    // EXCEPTION: `#1a1a1a` (very-dark gray) still appears ONCE as
    // the OK-button *text* color on top of the `--accent` (#f8b400
    // yellow) background — this is the inverse-pair of the App.css
    // `.primary-btn` rule (line 186-188: `color: #1a1a1a; background:
    // var(--accent)`). Dark text on yellow IS readable and matches
    // the rest of the app. This test asserts the BAD light hexes
    // are gone (the visual regressions) without false-positiving
    // on the legitimate single occurrence for the OK button text.
    const BAD_LIGHT_HEXES_BODY_OR_CANCEL = [
      "#ffffff",
      "#666",
      "#666666",
      "#f3f4f6",
      "#e5e7eb",
    ];
    for (const hex of BAD_LIGHT_HEXES_BODY_OR_CANCEL) {
      expect(CONFIRM_CSS).not.toContain(hex);
    }
    // `#1a1a1a` may appear AT MOST once — for the OK button text on
    // accent (acceptable, matches .primary-btn pattern).
    const count = CONFIRM_CSS.split("#1a1a1a").length - 1;
    expect(count).toBeLessThanOrEqual(1);
  });

  it("does NOT use the pre-round-96 foreign blue OK-button color #4f8cff", () => {
    expect(CONFIRM_CSS).not.toContain("#4f8cff");
    expect(CONFIRM_CSS).not.toContain("#3d7bf0");
  });

  it("uses App.css tokens (--bg-soft / --text / --accent / --border)", () => {
    // Locks the substitution: round-96 replaced the foreign palette
    // with our dark-app palette. These tokens MUST appear (they're
    // the whole point of the fix).
    expect(CONFIRM_CSS).toContain("var(--bg-soft");
    expect(CONFIRM_CSS).toContain("var(--text,");
    expect(CONFIRM_CSS).toContain("var(--accent,");
    expect(CONFIRM_CSS).toContain("var(--border,");
  });

  it("does NOT need a prefers-color-scheme: dark override (palette is dark-only)", () => {
    // Pre-round-96 had a `@media (prefers-color-scheme: dark)` block
    // patching the dialog to dark colors in OS dark mode. Post-fix
    // the dialog uses App.css tokens that always render dark — no
    // media query needed.
    expect(CONFIRM_CSS).not.toContain("prefers-color-scheme: dark");
  });

  it("does NOT start overlay/dialog animations from opacity: 0 (WKWebView occluded freeze bug)", () => {
    const cssWithoutComments = CONFIRM_CSS.replace(/\/\*[\s\S]*?\*\//g, "");
    expect(cssWithoutComments).not.toMatch(/opacity:\s*0\b/);
  });
});