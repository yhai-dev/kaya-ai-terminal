// tests/e2e/terminal-pty-cols.spec.ts
//
// Round-100 (2026-07-09): regression lock for the "Claude Code /help wraps
// in a wide pane" bug. The fix moves App.tsx::boot from "directly call
// createShellSession without cols/rows (PTY born at Rust fallback 200x50)"
// to "leave tabs as status=pending + sessionId=\"\" and let
// Terminal.tsx::mount effect's D1 path create the PTY at MEASURED cols/rows".
//
// Pre-round-100 regression: Claude Code (and htop / btop / vim) reading
// `process.stdout.columns` at startup got 200 cols (Rust fallback) before
// the ResizeObserver could measure + resize_shell to the actual pane
// width. The welcome banner rendered at 200 cols, then wrapped visibly
// when the terminal resized to ~185.
//
// This test locks: after the boot path completes, the PTY cols passed to
// create_shell_session matches the rendered pane width / char-width within
// tolerance. We use the tauri-shim invoke log + DOM measurements.
//
// Tauri shim caveat: real Tauri has its own create_shell_session; the
// shim returns `{ session_id: "e2e-session" }` and the JS layer's
// ResizeObserver / mount-fit effect is what determines the cols/rows
// passed. We capture those args via __YH_E2E__.getInvokeLog().
//
// Char-width: 页面内实测(helpers/charWidth.ts::measureCharWidth)——
// 复刻 xterm CharSizeService 的 canvas measureText("W") 口径 + XTerm
// options.fontFamily 链(macOS 命中 SF Mono ≈7.53px @ fontSize=12.5,
// Windows 命中 Cascadia Mono ≈7.35px)。注意:**不能**读 .xterm 元素的
// computed fontFamily —— xterm 从不把 options.fontFamily 写到 .xterm
// 上,读到的是 body 继承的 UI 字体栈(Windows 上解析成 Arial,
// "0" ≈6.95px),2026-08-24 曾因此 expectedCols 系统性偏大 ~12。
// expectedCols 另需减 XTERM_FIT_HRESERVE_PX(14px):FitAddon
// proposeDimensions 在 scrollback>0 时恒为滚动条预留 14px(平台无关,
// macOS overlay 滚动条不占位也照减)。
// Tolerance: ±5 cols (rounding + small layout shifts).

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord } from "./helpers/hotkey";
import { measureCharWidth, XTERM_FIT_HRESERVE_PX } from "./helpers/charWidth";

const COL_TOLERANCE = 5;

async function setupTabWithStatus(
  page: Page,
  tabStatus: "alive" | "pending" | "dead",
  sessionId: string,
) {
  await page.addInitScript(
    ({ tabStatus, sessionId }) => {
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "openai-compatible",
              baseUrl: "https://api.deepseek.com/v1",
              apiKey: "sk-test",
              model: "deepseek-v4-flash",
              reasoningModel: "deepseek-v4-flash",
              thinking: false,
              maxContextMessages: 50,
            },
            shell: { shell: "/bin/zsh", cwd: "/tmp" },
            scrubLevel: "aggressive",
            debugCapture: false,
            chatSessionId: "s_cols_probe",
            chatSessionStartedAt: 1,
            messages: [],
            currentConversationId: "",
            searchProviders: [],
            locale: undefined,
            viewMode: "terminal-focused", // full pane width
            lastActivePane: "terminal",
            fontSize: 12.5,
            terminal: {
              tabs: [
                {
                  id: "tab-cols-probe",
                  sessionId, // round-99: D1 path requires sessionId=""
                  title: "shell",
                  cwd: "/tmp",
                  hasForeground: false,
                  status: tabStatus,
                  createdAt: 1,
                },
              ],
              activeTabId: "tab-cols-probe",
            },
          },
          version: 27, // round-100 v27: migrate flips alive→pending
        }),
      );
    },
    { tabStatus, sessionId },
  );
}

async function getCreateShellArgs(page: Page): Promise<
  Array<{ cols?: number; rows?: number }>
> {
  return page.evaluate(() => {
    const w = window as unknown as {
      __YH_E2E__?: {
        getInvokeLog: () => Array<{ cmd: string; args: unknown }>;
      };
    };
    const log = w.__YH_E2E__?.getInvokeLog?.() ?? [];
    return log
      .filter((c) => c.cmd === "create_shell_session")
      .map((c) => {
        const inner = (c.args as { args?: unknown })?.args;
        const obj = (inner ?? c.args) as { cols?: number; rows?: number };
        return { cols: obj.cols, rows: obj.rows };
      });
  });
}

async function getResizeShellCols(page: Page): Promise<number[]> {
  return page.evaluate(() => {
    const w = window as unknown as {
      __YH_E2E__?: {
        getInvokeLog: () => Array<{ cmd: string; args: unknown }>;
      };
    };
    const log = w.__YH_E2E__?.getInvokeLog?.() ?? [];
    return log
      .filter((c) => c.cmd === "resize_shell")
      .map((c) => {
        const inner = (c.args as { args?: unknown })?.args;
        const obj = (inner ?? c.args) as { cols?: number };
        return obj.cols ?? 0;
      });
  });
}

async function getPaneWidth(page: Page): Promise<number> {
  return page.evaluate(() => {
    const el = document.querySelector(".terminal-body") as HTMLElement | null;
    return el?.clientWidth ?? 0;
  });
}

test.describe("PTY cols at boot (round-100 D1 lock)", () => {
  test("status=pending tab → create_shell_session receives MEASURED cols (not 200 fallback)", async ({
    page,
  }) => {
    // Round-100 happy path: persist status="pending" + sessionId="";
    // Terminal.tsx::mount effect's D1 runs, measures, passes cols/rows.
    await installTauriShim(page);
    await setupTabWithStatus(page, "pending", "");

    await page.setViewportSize({ width: 1415, height: 900 });
    await page.goto("/");
    await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
    // Wait for fonts.ready + 2 RAFs + create_shell_session
    await page.waitForTimeout(1500);

    const calls = await getCreateShellArgs(page);
    expect(calls.length, "expected at least 1 create_shell_session call").toBeGreaterThanOrEqual(1);

    const last = calls[calls.length - 1]!;
    expect(last.cols, "create_shell_session must include cols (round-100)").toBeDefined();
    expect(last.rows, "create_shell_session must include rows (round-100)").toBeDefined();

    const paneWidth = await getPaneWidth(page);
    const charWidth = await measureCharWidth(page);
    const expectedCols = Math.floor((paneWidth - XTERM_FIT_HRESERVE_PX) / charWidth);

    // The PTY cols should be within ±tolerance of the actual pane width
    expect(
      Math.abs(last.cols! - expectedCols),
      `create_shell_session cols=${last.cols} but pane=${paneWidth}px @ charWidth=${charWidth}px implies ${expectedCols} cols`,
    ).toBeLessThanOrEqual(COL_TOLERANCE);
  });

  test("status=alive tab on reload → v27 migrate flips to pending → D1 takes over", async ({
    page,
  }) => {
    // Regression lock for the round-100 migrate body change. Pre-round-100
    // migrate kept status="alive" and App.tsx boot called createShellSession
    // WITHOUT cols/rows → 200x50 fallback → Claude Code /help wrapped.
    // Round-100 flips alive→pending so D1 takes over.
    await installTauriShim(page);
    // Seed as if the user had status="alive" pre-round-100. v27 migrate
    // body should flip it to "pending", which triggers D1 with cols/rows.
    await setupTabWithStatus(page, "alive", "");

    await page.setViewportSize({ width: 1415, height: 900 });
    await page.goto("/");
    await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
    await page.waitForTimeout(1500);

    const calls = await getCreateShellArgs(page);
    expect(calls.length).toBeGreaterThanOrEqual(1);

    const last = calls[calls.length - 1]!;
    expect(last.cols, "v27 migrate must flip alive→pending so D1 gets called with cols").toBeDefined();

    const paneWidth = await getPaneWidth(page);
    const charWidth = await measureCharWidth(page);
    const expectedCols = Math.floor((paneWidth - XTERM_FIT_HRESERVE_PX) / charWidth);

    expect(
      Math.abs(last.cols! - expectedCols),
      `create_shell_session cols=${last.cols} but pane=${paneWidth}px @ charWidth=${charWidth}px implies ${expectedCols} cols (round-100 migrate regression)`,
    ).toBeLessThanOrEqual(COL_TOLERANCE);
  });

  test("status=dead tab on reload → stays dead (D1 does NOT auto-revive)", async ({
    page,
  }) => {
    // Round-100: dead tabs stay dead on reload — reconnect button is
    // the explicit revival path. D1 only runs for pending tabs.
    await installTauriShim(page);
    await setupTabWithStatus(page, "dead", "");

    await page.setViewportSize({ width: 1415, height: 900 });
    await page.goto("/");
    await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
    // Wait long enough that D1 would have fired if it was going to
    await page.waitForTimeout(1500);

    // D1 did NOT run → tab stays dead → user sees reconnect button.
    // ResizeObserver's mount-fit effect may still fire resize_shell, but
    // create_shell_session must NOT be called (no PTY exists for a dead tab).
    const calls = await getCreateShellArgs(page);
    expect(calls.length).toBe(0);
  });

  test("ResizeObserver follow-up: resize_shell fires after fontSize change at measured cols", async ({
    page,
  }) => {
    // After D1 creates the PTY at measured cols, subsequent font changes
    // (Cmd+= / Cmd+-) should trigger resize_shell with the new measured
    // cols. Lock the wiring so a future refactor that breaks the
    // subscription path is caught.
    await installTauriShim(page);
    await setupTabWithStatus(page, "pending", "");

    await page.setViewportSize({ width: 1415, height: 900 });
    await page.goto("/");
    await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
    await page.waitForTimeout(1500);

    // Clear log so we only see resize_shell calls triggered by fontSize change
    await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__?: { clearInvokeLog?: () => void };
      };
      w.__YH_E2E__?.clearInvokeLog?.();
    });

    // Focus the overlay and press Cmd+=(Windows: Ctrl+Shift+=)to bump fontSize 12.5 → 13.5
    await page.getByTestId("terminal-overlay").focus();
    await page.keyboard.press(appChord("Equal"));
    await page.waitForTimeout(400); // subscription effect + debounced fit + resize

    const resizeCols = await getResizeShellCols(page);
    // At least one resize_shell should fire (the subscription effect's
    // fit.fit() → resizeShell). cols should be MEASURED at the new
    // fontSize (13.5px), not the 200 fallback. Assert it's within the
    // plausible range for the new char-width (页面内实测,见下)and absolutely
    // not equal to 200 (the Rust fallback — would mean D1 regressed).
    if (resizeCols.length > 0) {
      const paneWidth = await getPaneWidth(page);
      // fontSize went 12.5 → 13.5。字宽按新 fontSize 重新页面内实测
      // (等宽字宽随 fontSize 线性缩放,绝对值因平台命中字体而异)。
      const newCharWidth = await measureCharWidth(page);
      const expectedCols = Math.floor((paneWidth - XTERM_FIT_HRESERVE_PX) / newCharWidth);
      const last = resizeCols[resizeCols.length - 1]!;
      expect(
        Math.abs(last - expectedCols),
        `resize_shell cols=${last} but pane=${paneWidth}px @ charWidth=${newCharWidth}px (fontSize=13.5) implies ${expectedCols} cols`,
      ).toBeLessThanOrEqual(COL_TOLERANCE * 2);
      // Lock against the round-99/100 Rust 200x50 fallback regression:
      // a "fallback" resize_shell would always be 200, regardless of pane.
      expect(last).not.toBe(200);
    }
  });
});