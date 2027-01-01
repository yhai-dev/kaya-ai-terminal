import { describe, it, expect, beforeEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { ToastContainer } from "../Toast";
import { toast, clearAllToasts } from "../../lib/toast";

// Read the CSS source at test-time (vite's jsdom env doesn't load
// .css-as-stylesheet for source imports, but vitest is happy to
// read the file as text). This is a unit-level lock for the
// round-96 palette fix; the visual assertion is the manual-run
// confirm that the new tokens look right against the dark app.
const TOAST_CSS_SOURCE = readFileSync(
  resolve(__dirname, "../Toast.css"),
  "utf8",
);

describe("ToastContainer", () => {
  beforeEach(() => clearAllToasts());

  it("renders toast when toast.error called", () => {
    render(<ToastContainer />);
    act(() => { toast.error("key 无效"); });
    expect(screen.getByText("key 无效")).toBeInTheDocument();
  });

  it("dismisses toast on × click", () => {
    render(<ToastContainer />);
    act(() => { toast.info("hi"); });
    const btn = screen.getByLabelText("关闭");
    fireEvent.click(btn);
    expect(screen.queryByText("hi")).not.toBeInTheDocument();
  });

  // Round-96 (2026-07-09): dark-theme palette lock. Pre-round-96 the
  // .toast-error / -warning / -info rules used hardcoded light-mode
  // colors (#fee / #ffd / #eff backgrounds + #800 / #640 / #024 text)
  // that popped as a bright pastel slab against the app's
  // #0b0d10 dark surface. The fix switches to the same
  // `rgba(255,93,93,…)` tokens that App.css uses for .tc-error,
  // .persist-error-banner, .message-kind-warning, and the toast
  // text uses `var(--red)` / `var(--accent)` so it sits in the
  // existing palette.
  //
  // UI 审计批 3(2026-07-31):进一步收敛 —— rgba 字面量全部换成
  // App.css :root 语义 token(error=--red-bg / warning=--orange-bg /
  // info=--info-bg),与 .tc-badge-* / .message-kind-info 同族,
  // 消除"同一语义各写一套 rgba"的漂移。锁定更新为断言 token 引用;
  // 暗色 pastel 防护(LIGHT_HEXES)保持不变。
  //
  // vite's jsdom env does NOT expose the CSS-as-stylesheet in
  // document.styleSheets, so we read the CSS source directly via
  // `readFileSync` and substring-assert on it. The visual
  // consequence (token renders correctly in real WKWebView) is
  // covered by manual `npm run tauri:dev` smoke + the e2e probe
  // at tests/e2e/adaptation-probe.spec.ts::"toasts render within
  // viewport bounds".
  it.each([
    ["error", "var(--red-bg)"],
    ["warning", "var(--orange-bg)"],
    ["info", "var(--info-bg)"],
  ] as const)(
    "toast-%s uses dark-app palette (round-96 lock)",
    (kind, expectedBgToken) => {
      // Build the rule block by extracting from \`.toast-{kind} {\`
      // through the matching closing `}` — naive split is fine for
      // our tiny CSS file (no nested rules / no `}` inside strings).
      const re = new RegExp(
        `\\.toast-${kind}\\s*\\{[^}]*\\}`,
        "m",
      );
      const match = TOAST_CSS_SOURCE.match(re);
      expect(match).not.toBeNull();
      const block = match![0];
      const LIGHT_HEXES = [
        "#fee",
        "#ffd",
        "#eff",
        "#c33",
        "#c84",
        "#48c",
        "#800",
        "#640",
        "#024",
      ];
      for (const hex of LIGHT_HEXES) {
        expect(block).not.toContain(hex);
      }
      expect(block).toContain(expectedBgToken);
      // Sanity: ToastContainer renders + the toast text is in DOM.
      render(<ToastContainer />);
      act(() => { toast[kind]("round-96 palette test"); });
      expect(screen.getByText("round-96 palette test")).toBeInTheDocument();
    },
  );

  it("positions .toast-container below the 48px app topbar so toolbar buttons are never occluded", () => {
    const match = TOAST_CSS_SOURCE.match(/\.toast-container\s*\{[^}]*\}/m);
    expect(match).not.toBeNull();
    const topMatch = match![0].match(/\btop:\s*(\d+)px\s*;/);
    expect(topMatch).not.toBeNull();
    expect(Number(topMatch![1])).toBeGreaterThanOrEqual(52);
  });
});
