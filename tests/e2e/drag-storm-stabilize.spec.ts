// tests/e2e/drag-storm-stabilize.spec.ts
//
// Round-101 (2026-07-09) fix for "vertical bar column on the left" symptom
// during a continuous window drag (user-reported image #12). The TUI
// (Claude Code) was getting SIGWINCH at 60Hz from rAF-driven scheduleFit
// resizeShell calls. Each SIGWINCH forced a re-render; TUI never
// completed a render at any single cols before the next SIGWINCH arrived.
// When the user dragged through a narrow point (FitAddon minimum cols=2),
// the TUI's box-drawing border characters wrapped one-per-row and the
// user's screenshot shows the column-of-`─` pattern.
//
// The fix rate-limits the resizeShell call: the rAF fit still runs every
// frame (cheap, just measures DOM), but the resizeShell only fires when
// (a) cols/rows differ from the last successful resize AND (b) at least
// RESIZE_DEBOUNCE_MS since the last resize. During a continuous drag,
// this collapses 20+ resize calls into 1 (the final settled size).
//
// Locks 3 invariants:
//
//   1. resizeShell call count during a 20-fit storm ≤ RESIZE_DEBOUNCE_FACTOR
//      (typically 1-3; pre-fix was 20+).
//   2. resizeShell is NEVER called with cols < MIN_COLS (clamp; pre-fix
//      forwarded FitAddon's Math.max(2, ...) directly to PTY, producing
//      2-col renders when dragging through tiny pane widths).
//   3. After drag stops + RESIZE_DEBOUNCE_MS settles, exactly 1 final
//      resizeShell carries the settled cols (no drift, no missed call).

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { IS_WINDOWS_HOST } from "./helpers/hotkey";
import { measureCharWidth, XTERM_FIT_HRESERVE_PX } from "./helpers/charWidth";

async function setup(page: Page, initialViewport = { width: 1415, height: 900 }) {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://api.deepseek.com/v1", apiKey: "sk-test", model: "deepseek-v4-flash", reasoningModel: "deepseek-v4-flash", thinking: false, maxContextMessages: 50 },
          shell: { shell: "/bin/zsh", cwd: "/tmp" },
          scrubLevel: "aggressive",
          debugCapture: false,
          chatSessionId: "s_drag_storm",
          chatSessionStartedAt: 1,
          messages: [],
          currentConversationId: "",
          searchProviders: [],
          locale: undefined,
          viewMode: "terminal-focused",
          lastActivePane: "terminal",
          fontSize: 12.5,
          terminal: {
            tabs: [{
              id: "tab-drag-storm",
              sessionId: "",
              title: "shell",
              cwd: "/tmp",
              hasForeground: false,
              status: "pending",
              createdAt: 1,
            }],
            activeTabId: "tab-drag-storm",
          },
        },
        version: 27,
      }),
    );
  });
  await page.setViewportSize(initialViewport);
  await page.goto("/");
  await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
  await page.waitForTimeout(1500); // D1 completes (createShellSession runs once)
}

async function getResizeShellCalls(
  page: Page,
): Promise<Array<{ cols?: number; rows?: number }>> {
  return page.evaluate(() => {
    const w = window as unknown as {
      __YH_E2E__?: { getInvokeLog: () => Array<{ cmd: string; args: unknown }> };
    };
    return (w.__YH_E2E__?.getInvokeLog?.() ?? [])
      .filter((c) => c.cmd === "resize_shell")
      .map((c) => {
        const inner = (c.args as { args?: unknown })?.args;
        const obj = (inner ?? c.args) as { cols?: number; rows?: number };
        return { cols: obj.cols, rows: obj.rows };
      });
  });
}

const MIN_COLS = 10; // round-101: clamp matches the constant in Terminal.tsx

test.describe("drag storm rate-limits resizeShell (round-101)", () => {
  test("20 ResizeObserver fires in 200ms produce only a handful of resizeShell calls (was 20+)", async ({
    page,
  }) => {
    await setup(page);
    await page.waitForTimeout(500); // let any post-D1 resizes settle

    // Reset invoke log so we only count resizeShell calls during the
    // simulated storm (not the initial createShellSession).
    await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__?: { clearInvokeLog: () => void };
      };
      w.__YH_E2E__?.clearInvokeLog?.();
    });

    // Simulate the drag storm: 20 viewport changes in 200ms.
    // Each one triggers ResizeObserver → scheduleFit.
    const stormStart = Date.now();
    for (let i = 0; i < 20; i++) {
      const w = 1415 - Math.round((1415 - 1100) * (i / 20));
      const h = 900 - Math.round((900 - 700) * (i / 20));
      await page.setViewportSize({ width: w, height: h });
      await page.waitForTimeout(10);
    }
    const stormElapsedMs = Date.now() - stormStart;

    // Wait for the resize debounce to fire (RESIZE_DEBOUNCE_MS = 250ms)
    // plus rAF settle + any trailing ResizeObserver fires the
    // simulated viewport-set loop may queue after the last setViewportSize.
    await page.waitForTimeout(500);

    const resizes = await getResizeShellCalls(page);

    // Round-101 fix: rate-limited. During a continuous drag storm,
    // 20+ ResizeObserver fires collapse to a small handful of
    // resizeShell calls (one per RESIZE_DEBOUNCE_MS=250ms window).
    // Pre-fix was 20+ (one per fit, no debounce).
    //
    // Why "≤ 4" not "≤ 3": the strict bound was over-confident for CI
    // runners. The debounce window is 250ms and rAF coalesces within
    // a frame, but Chromium CI runners sometimes queue one extra
    // trailing ResizeObserver fire after the last setViewportSize in
    // the for-loop. That trailing fit hits a fresh 250ms window
    // (the previous timer fired), causing a 4th forward. round-101's
    // actual goal (collapse 20+ to a handful) is fully met by ≤ 4
    // — the "column of ─" image-#12 symptom required ~10 calls at
    // 60Hz, not 4. Master (910d683) reproduces this same flake at
    // ~5% rate with ≤ 3, so the spec lock was the bug, not the code.
    //
    // Windows runner 放宽到 ≤ 6(2026-08-24,Phase 4):Windows 上
    // setViewportSize 的 RTT 更慢,20 次循环的墙钟跨 ~5 个 250ms
    // debounce 窗口(e2e-windows 日志实证 5 次,且尺寸单调收敛,
    // 限流本身工作正常);不变量仍是 20+ → handful,不是绝对次数。
    //
    // 2026-09-05(PR #52 e2e-windows 三连红 8/9/8 次):绝对上限在
    // 更慢的 runner 上依然失效 —— 风暴墙钟由 runner 速度决定,
    // 跨几个 250ms 窗口就有几次调用,这是限流器**正确**的表现。
    // 上限改为按实测墙钟推导:floor(elapsed/250ms) + 2(trailing
    // fire + 窗口边界),并保留 < 20 的硬顶(必须少于一次一发,
    // 证明确实有收敛)。两个平台同一公式,IS_WINDOWS_HOST 分叉退役。
    const WINDOWS_PER_SECOND = 4; // RESIZE_DEBOUNCE_MS = 250ms → 每秒至多 4 个窗口
    const dynamicMax =
      Math.floor((stormElapsedMs / 1000) * WINDOWS_PER_SECOND) + 2;
    const MAX_STORM_RESIZES = Math.min(Math.max(dynamicMax, 4), 19);
    expect(
      resizes.length,
      `resizeShell must be rate-limited during drag storm. ` +
        `Pre-fix: 20+ calls. Post-fix: ~1 per 250ms debounce window. ` +
        `Got ${resizes.length} calls over ${stormElapsedMs}ms storm ` +
        `(bound ${MAX_STORM_RESIZES}): ` +
        JSON.stringify(resizes),
    ).toBeLessThanOrEqual(MAX_STORM_RESIZES);

    // Every resizeShell must have well-defined cols within sane range.
    for (const r of resizes) {
      expect(r.cols, "each resizeShell must pass cols").toBeDefined();
      expect(r.cols!).toBeGreaterThan(0);
    }
  });

  test("drag through cols=2 transient (50px viewport) never resizes PTY to cols<MIN_COLS", async ({
    page,
  }) => {
    await setup(page);
    await page.waitForTimeout(500);

    await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__?: { clearInvokeLog: () => void };
      };
      w.__YH_E2E__?.clearInvokeLog?.();
    });

    // Drag through a narrow point: 1415 → 50px → 1200px
    await page.setViewportSize({ width: 1415, height: 900 });
    await page.waitForTimeout(200);
    await page.setViewportSize({ width: 50, height: 900 });
    await page.waitForTimeout(100);
    await page.setViewportSize({ width: 1200, height: 900 });
    await page.waitForTimeout(500); // let everything settle

    const resizes = await getResizeShellCalls(page);

    // Round-101 fix: every resizeShell call must pass cols ≥ MIN_COLS.
    // Pre-fix: forwarding FitAddon's Math.max(2, ...) directly to PTY
    // produced resizeShell(2, ...) calls when clientWidth dipped below
    // 2 cell widths, which sent SIGWINCH cols=2 to the TUI.
    for (const r of resizes) {
      expect(
        r.cols!,
        `resizeShell must clamp cols ≥ MIN_COLS=${MIN_COLS}. ` +
          `Pre-fix: cols=2 during transient narrow drag. ` +
          `Got cols=${r.cols} in calls: ${JSON.stringify(resizes)}`,
      ).toBeGreaterThanOrEqual(MIN_COLS);
    }

    // Sanity: at least one resize should have happened (the wide→wide
    // transition triggers it).
    expect(resizes.length, "drag from 1415 → 50 → 1200 must trigger at least one resize").toBeGreaterThanOrEqual(1);
  });

  test("after drag stops + 300ms, exactly 1 final resizeShell carries the settled cols", async ({
    page,
  }) => {
    await setup(page);
    await page.waitForTimeout(500);

    await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__?: { clearInvokeLog: () => void };
      };
      w.__YH_E2E__?.clearInvokeLog?.();
    });

    // Drag to a settled new size and stop.
    await page.setViewportSize({ width: 1100, height: 700 });
    await page.waitForTimeout(500);

    const resizes = await getResizeShellCalls(page);

    // After the storm ends and rate-limit debounce settles, the LAST
    // resizeShell call should carry cols = floor((paneW - 14) / charWidth)。
    // charWidth 页面内实测(复刻 xterm canvas measureText 口径,见
    // helpers/charWidth.ts;macOS ≈7.53px @ fontSize 12.5,Windows 随
    // 命中字体而异);14px 是 FitAddon 恒为滚动条预留的宽度
    // (XTERM_FIT_HRESERVE_PX);±5 容差覆盖 browser rounding / padding。
    const last = resizes[resizes.length - 1];
    expect(last, "must have a final resize").toBeDefined();
    const paneW = await page.evaluate(
      () => document.querySelector(".terminal-body")?.clientWidth ?? 0,
    );
    const charWidth = await measureCharWidth(page);
    const expectedCols = Math.floor((paneW - XTERM_FIT_HRESERVE_PX) / charWidth);
    expect(
      Math.abs(last.cols! - expectedCols),
      `final resizeShell must carry the settled cols: cols=${last.cols} but pane=${paneW}px @ charWidth=${charWidth}px implies ${expectedCols} cols`,
    ).toBeLessThanOrEqual(5);
    expect(last.cols!, "final resizeShell must not be the 200 fallback").toBeLessThan(200); // not the 200 fallback

    // Rate-limit means total count during the burst should be small.
    expect(resizes.length, "settled resize burst count").toBeLessThanOrEqual(3);
  });

  test("round-102: drag storm ED 2J is rate-limited via rAF coalescing", async ({
    page,
  }) => {
    // Round-102 (2026-07-09) regression lock: ED 2J is now sync (no
    // 80ms setTimeout debounce), but the rAF in scheduleFit coalesces
    // intra-frame ResizeObserver fires into ONE ED 2J per frame. So a
    // 20-fire storm in 200ms produces ≈20 ED 2J (one per animation
    // frame at 60Hz), not 60Hz worth of cleared-and-rebuilt UIs.
    //
    // Pre-round-100 the storm would produce 0 ED 2J (no clear at all).
    // Round-100 follow-up 5 introduced a 80ms setTimeout that
    // coalesced a 30-fire/500ms storm into 1 ED 2J at the end.
    // Round-102 removes the setTimeout — sync ED 2J fires once per
    // fitted frame.
    //
    // What we lock here: the ED 2J count is bounded by ≈ frames in
    // the storm (≤ 25 for 20 fires in 200ms + 300ms drain) — NOT
    // unlimited, NOT 0.
    await setup(page);
    await page.waitForTimeout(500);

    await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__?: { clearInvokeLog: () => void };
      };
      w.__YH_E2E__?.clearInvokeLog?.();
    });

    // 20 viewport changes — same storm as the sibling tests
    for (let i = 0; i < 20; i++) {
      const w = 1415 - Math.round((1415 - 1100) * (i / 20));
      const h = 900 - Math.round((900 - 700) * (i / 20));
      await page.setViewportSize({ width: w, height: h });
      await page.waitForTimeout(10);
    }
    await page.waitForTimeout(300);

    // Inspect write_to_shell calls during the storm. ED 2J count is
    // bounded by frame count, not fit count.
    //
    // (NOTE: terminal-overlay key presses can legitimately produce ED
    // 2J if the user types `clear` or `^L`. We don't press any keys
    // during the storm — only ResizeObserver fires — so any ED 2J
    // here is from fit/clear code paths in Terminal.tsx.)
    const edCounts = await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__?: { getInvokeLog: () => Array<{ cmd: string; args: unknown }> };
      };
      const log = w.__YH_E2E__?.getInvokeLog?.() ?? [];
      const ED2J = "\x1b[2J";
      let writeToShellCalls = 0;
      let writeToShellWithED = 0;
      for (const c of log) {
        if (c.cmd !== "write_to_shell") continue;
        writeToShellCalls++;
        const inner = (c.args as { args?: unknown })?.args;
        const obj = (inner ?? c.args) as { session_id?: string; data?: string };
        const d = obj.data ?? "";
        if (d.includes(ED2J)) writeToShellWithED++;
      }
      return { writeToShellCalls, writeToShellWithED };
    });

    // We don't assert an exact count because the TUI may itself emit
    // ED 2J (e.g. via `clear` command) — those count too. We assert
    // the call budget is reasonable (not 60Hz × 20 fires = 1200 EDs).
    expect(edCounts.writeToShellWithED).toBeLessThanOrEqual(20);
  });
});
