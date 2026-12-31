import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord, seedStore } from "./helpers/hotkey";

const SEEDED_TAB_ID = "e2e-tab-history";
const SEEDED_STORE = {
  llm: {
    provider: "openai-compatible",
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "sk-test",
    model: "deepseek-v4-flash",
    reasoningModel: "deepseek-reasoner",
    thinking: false,
    maxContextMessages: 50,
  },
  shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
  terminal: {
    tabs: [
      {
        id: SEEDED_TAB_ID,
        sessionId: "",
        title: "shell",
        cwd: "~/.kaya",
        hasForeground: false,
        status: "alive" as const,
        createdAt: 1,
      },
    ],
    activeTabId: SEEDED_TAB_ID,
  },
  viewMode: "split",
  lastActivePane: "terminal",
};

test.describe("History persistence (round-111)", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
    await seedStore(page, SEEDED_STORE);
    await page.goto("/");
    await page.waitForSelector(".xterm", { timeout: 10000 });
  });

  test("⌘T creates a new tab → copy_global_to_tab invoked with new tab id", async ({ page }) => {
    await page.waitForFunction(() => {
      const log = (window as any).__YH_E2E__.getInvokeLog();
      return log.some((c: any) => c.cmd === "create_shell_session");
    });
    await page.waitForTimeout(200);
    await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

    // Create a new tab via ⌘T(Windows: Ctrl+Shift+T)。
    await page.keyboard.press(appChord("KeyT"));
    await page.waitForTimeout(300);

    const log = await page.evaluate(() =>
      (window as any).__YH_E2E__.getInvokeLog(),
    );
    const copyCall = log.find(
      (c: { cmd: string }) => c.cmd === "copy_global_to_tab",
    );
    expect(copyCall).toBeDefined();
    expect(copyCall.args.args.tab_id).toBeTruthy();
    expect(copyCall.args.args.tab_id).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/,
    );
  });

  test("closing a tab → append_history_to_global invoked", async ({ page }) => {
    // Wait for initial tab to be created.
    await page.waitForFunction(() => {
      const log = (window as any).__YH_E2E__.getInvokeLog();
      return log.some((c: any) => c.cmd === "create_shell_session");
    });
    await page.waitForTimeout(200);
    await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

    // Close the active tab via ⌘W. Round-91 requires terminal-overlay focus
    // for ⌘W to mean "close tab" instead of "close app".
    await page.locator(".terminal-overlay:visible").first().click();
    await expect(page.locator(".terminal-overlay:visible").first()).toBeFocused();
    await page.keyboard.press(appChord("KeyW"));
    await page.getByTestId("confirm-dialog-ok").click();
    await page.waitForTimeout(300);

    const log = await page.evaluate(() =>
      (window as any).__YH_E2E__.getInvokeLog(),
    );
    const appendCalls = log.filter(
      (c: { cmd: string }) => c.cmd === "append_history_to_global",
    );
    expect(appendCalls.length).toBeGreaterThan(0);
  });
});
