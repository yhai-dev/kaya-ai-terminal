import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";

const SEEDED_TAB_ID = "e2e-tab-cwd";
const SEEDED_STORE = {
  locale: "zh-CN",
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

test.describe("CWD restoration (round-111)", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
    await seedStore(page, SEEDED_STORE);
    await page.goto("/");
    await page.waitForSelector(".xterm", { timeout: 10000 });
  });

  test("OSC 7 in shell:output → set_tab_cwd invoked → store updated", async ({ page }) => {
    // Wait for the active tab's session_id to be assigned
    await page.waitForFunction(() => {
      const log = (window as any).__YH_E2E__.getInvokeLog();
      return log.some((c: any) => c.cmd === "create_shell_session");
    });
    await page.waitForTimeout(200);
    await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

    // Inject OSC 7 via the shim's sendShellOutput
    await page.evaluate(() => {
      const osc7 = "\x1b]7;file://host/Users/me/projects\x07";
      (window as any).__YH_E2E__.sendShellOutput("e2e-session", osc7, "stdout");
    });
    await page.waitForTimeout(200);

    const log = await page.evaluate(() =>
      (window as any).__YH_E2E__.getInvokeLog(),
    );
    const setTabCwdCall = log.find(
      (c: { cmd: string }) => c.cmd === "set_tab_cwd",
    );
    expect(setTabCwdCall).toBeDefined();
    expect(setTabCwdCall.args.args.cwd).toBe("/Users/me/projects");
  });

  test("OSC 7 目录回退显示本地化提示并更新窗格 cwd，不写入 stdin", async ({ page }) => {
    await page.waitForFunction((tabId) => {
      const tab = window.__zustandStore__.getState().terminal.tabs.find((t) => t.id === tabId);
      return tab?.panes[tabId]?.sessionId === "e2e-session";
    }, SEEDED_TAB_ID);

    await page.evaluate(() => {
      const tauri = window.__YH_E2E__;
      tauri.setInvokeResult("set_tab_cwd", {
        cwd: "/home",
        fell_back: true,
        original_cwd: "/Users/me/deleted",
      });
      tauri.clearInvokeLog();
      tauri.sendShellOutput("e2e-session", "\x1b]7;file://host/Users/me/deleted\x07", "stdout");
    });

    await expect(page.locator(".toast-info")).toContainText(
      "无法使用目录 /Users/me/deleted，Kaya 记录的工作目录已改为 /home。",
    );
    await expect.poll(() => page.evaluate((tabId) => {
      const tab = window.__zustandStore__.getState().terminal.tabs.find((t) => t.id === tabId);
      return tab?.panes[tabId]?.cwd;
    }, SEEDED_TAB_ID)).toBe("/home");
    const writes = await page.evaluate(() =>
      window.__YH_E2E__.getInvokeLog().filter((call) => call.cmd === "write_to_shell"),
    );
    expect(writes).toEqual([]);
  });

  test("OSC 7 split across chunks → still resolved", async ({ page }) => {
    await page.waitForFunction(() => {
      const log = (window as any).__YH_E2E__.getInvokeLog();
      return log.some((c: any) => c.cmd === "create_shell_session");
    });
    await page.waitForTimeout(200);
    await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

    // Send the sentinel in one chunk, the rest in another.
    await page.evaluate(() => {
      (window as any).__YH_E2E__.sendShellOutput(
        "e2e-session",
        "\x1b]7;",
        "stdout",
      );
    });
    await page.waitForTimeout(50);
    await page.evaluate(() => {
      (window as any).__YH_E2E__.sendShellOutput(
        "e2e-session",
        "file://host/split-path\x07",
        "stdout",
      );
    });
    await page.waitForTimeout(200);

    const log = await page.evaluate(() =>
      (window as any).__YH_E2E__.getInvokeLog(),
    );
    const setTabCwdCall = log.find(
      (c: { cmd: string }) => c.cmd === "set_tab_cwd",
    );
    expect(setTabCwdCall).toBeDefined();
    expect(setTabCwdCall.args.args.cwd).toBe("/split-path");
  });
});
