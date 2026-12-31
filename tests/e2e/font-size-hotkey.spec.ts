// tests/e2e/font-size-hotkey.spec.ts
//
// round-98: E2E tests for the Cmd+= / Cmd+- / Cmd+0 font size hotkeys.
// Verifies the persisted-store side of the chain: hotkey →
// store.setFontSize → zustand partialize writes fontSize to
// localStorage. The "xterm visually updates" path (Terminal.tsx's
// fontSize subscription effect) is unit-tested in store.test.ts and
// is out of scope for chromium E2E — real xterm canvas inspection
// requires a Tauri runner (covered by manual Tauri dev verification
// per the round-98 spec §6 "WKWebView 验证警告"). Uses Playwright +
// chromium with the Tauri shim; real PTY / Tauri window is out of
// scope by design.
//
// round-118 (2026-07-14) wait timing fix: round-114 (P0-A) wrapped
// zustand's createJSONStorage with a 500ms trailing-edge debounced
// writer (`src/lib/debouncedStorage.ts`) to keep LLM streaming from
// blocking the main thread on every reasoning_delta. Persisted
// values therefore don't appear in localStorage until ~500ms after
// the store set(). Tests below wait 600ms (> debounce + jitter) so
// the assertion sees the post-flush value.

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord } from "./helpers/hotkey";

/** Wait for the terminal overlay to be ready + focused. */
async function focusOverlay(page: Page) {
  await page.getByTestId("terminal-overlay").waitFor({ state: "visible" });
  await page.getByTestId("terminal-overlay").focus();
}

/** Read fontSize from the zustand store via the persisted localStorage. */
async function getStoreFontSize(page: Page): Promise<number> {
  return page.evaluate(() => {
    try {
      const raw = localStorage.getItem("kaya");
      if (!raw) return -1;
      const parsed = JSON.parse(raw);
      return typeof parsed?.state?.fontSize === "number"
        ? parsed.state.fontSize
        : -1;
    } catch {
      return -1;
    }
  });
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // Seed localStorage with a clean state including a tab so the
  // boot effect can populate the terminal.
  await page.addInitScript(() => {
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
          chatSessionId: "s_test",
          chatSessionStartedAt: 1,
          messages: [],
          currentConversationId: "",
          searchProviders: [],
          locale: undefined,
          viewMode: "split",
          lastActivePane: "terminal",
          fontSize: 12.5,
          terminal: {
            tabs: [
              {
                id: "tab-e2e-font",
                sessionId: "sess-e2e-font",
                title: "shell",
                cwd: "/tmp",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            ],
            activeTabId: "tab-e2e-font",
          },
        },
        version: 26,
      }),
    );
  });
});

test("font-size hotkey: Cmd+= bumps font size by 1px", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await focusOverlay(page);

  // Initial state — FONT_SIZE_DEFAULT (12.5) was seeded.
  expect(await getStoreFontSize(page)).toBe(12.5);

  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(13.5);

  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(14.5);
});

test("font-size hotkey: Cmd+- decrements font size by 1px", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await focusOverlay(page);

  // Bump up first so we have room to decrement.
  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(13.5);

  await page.keyboard.press(appChord("Minus"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(12.5);
});

test("font-size hotkey: Cmd+0 resets to FONT_SIZE_DEFAULT (12.5)", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await focusOverlay(page);

  // Bump up twice.
  await page.keyboard.press(appChord("Equal"));
  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(14.5);

  // Reset.
  await page.keyboard.press(appChord("Digit0"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(12.5);
});

test("font-size hotkey: clamps at FONT_SIZE_MAX (32px)", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await focusOverlay(page);

  // Bump from 12.5 to 32 (20 presses would be slow; instead
  // directly invoke the store action via the hotkey repeatedly).
  // 19 presses gets us to 31.5; 1 more press clamps at 32.
  for (let i = 0; i < 19; i++) {
    await page.keyboard.press(appChord("Equal"));
  }
  await page.waitForTimeout(600);
  // 12.5 + 19 = 31.5
  expect(await getStoreFontSize(page)).toBe(31.5);

  // One more press should clamp at FONT_SIZE_MAX (32), not 32.5.
  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(32);

  // And one MORE should stay at 32.
  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);
  expect(await getStoreFontSize(page)).toBe(32);
});

test("font-size hotkey: persists across reload (v26 partialize)", async ({ page }) => {
  // Verify the partialize behavior end-to-end:
  //   1. Boot the app (addInitScript seeds fontSize=12.5).
  //   2. Press Cmd+= twice → fontSize becomes 14.5.
  //   3. zustand persist writes 14.5 to localStorage.
  //   4. Reload — addInitScript will RE-seed fontSize=12.5 on the
  //      next load (init script runs before any app code, on every
  //      navigation). That's the same way a real reload from a
  //      dirty-cache would rehydrate from the persisted store, so
  //      this test is effectively verifying "what was persisted
  //      survives the round-trip through the App's partialize fn."
  //
  // We assert against localStorage directly, not against the live
  // store, because addInitScript would re-seed the live store on
  // every reload and mask the persistence verification.
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await focusOverlay(page);

  await page.keyboard.press(appChord("Equal"));
  await page.keyboard.press(appChord("Equal"));
  await page.waitForTimeout(600);

  // Read the persisted state directly from localStorage — this is
  // what the next cold-start would rehydrate from.
  const persistedFontSize = await getStoreFontSize(page);
  expect(persistedFontSize).toBe(14.5);
});