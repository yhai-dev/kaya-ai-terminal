// 2026-10-30:resize/font 保留活终端字节流，不能用本地清屏破坏 parser。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord } from "./helpers/hotkey";
import { seedForegroundAgent, waitForForegroundTerminalReady } from "./helpers/foregroundAgent";

async function setup(page: Page) {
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
          chatSessionId: "s_font_clear",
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
              id: "tab-font-clear",
              sessionId: "",
              title: "shell",
              cwd: "/tmp",
              hasForeground: false,
              status: "pending",
              createdAt: 1,
            }],
            activeTabId: "tab-font-clear",
          },
        },
        version: 27,
      }),
    );
  });
  await page.setViewportSize({ width: 1415, height: 900 });
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
}

async function bufferText(page: Page) {
  return page.evaluate(() => {
    const terminal = [...window.__YH_XTERMS__!.values()][0];
    return Array.from({ length: terminal.buffer.active.length }, (_, i) =>
      terminal.buffer.active.getLine(i)?.translateToString(true) ?? "",
    ).join("\n");
  });
}
async function currentCols(page: Page) {
  return page.evaluate(() => [...window.__YH_XTERMS__!.values()][0].cols);
}
async function sizesConverged(page: Page, previousCols: number) {
  await expect.poll(() => page.evaluate((before) => {
    const terminal = [...window.__YH_XTERMS__!.values()][0];
    const calls = window.__YH_E2E__.getInvokeLog().filter(c => c.cmd === "resize_shell");
    const size = (calls.at(-1)?.args as { args?: { cols: number; rows: number } })?.args;
    // 必须先看到新格数，不能在旧 ACK 与旧 xterm 相等时提前通过。
    return terminal.cols !== before && !!size && size.cols === terminal.cols && size.rows === terminal.rows;
  }, previousCols)).toBe(true);
}


test("font changes preserve live content and forward the applied grid", async ({ page }) => {
  await setup(page);
  await seedForegroundAgent(page);
  await page.evaluate(() => window.__YH_E2E__.sendShellOutput("e2e-session", "preserve-on-font\r\n"));
  await expect.poll(() => bufferText(page)).toContain("preserve-on-font");
  await page.getByTestId("terminal-overlay").focus();
  const originalCols = await currentCols(page);
  await page.keyboard.press(appChord("Equal"));
  await sizesConverged(page, originalCols);
  await expect.poll(() => bufferText(page)).toContain("preserve-on-font");
  const enlargedFontCols = await currentCols(page);
  await page.keyboard.press(appChord("Minus"));
  await sizesConverged(page, enlargedFontCols);
  await expect.poll(() => bufferText(page)).toContain("preserve-on-font");
});
