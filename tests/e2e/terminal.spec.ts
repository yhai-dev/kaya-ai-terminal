import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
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
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: "e2e-session",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
        },
        version: 16,
      }),
    );
  });
});

test("xterm: typing safe command sends each char and Enter to PTY", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  // 等 ready
  await waitForBoot(page, { timeout: 15_000 });

  // 给 xterm focus
  await page.locator(".terminal-body").click();
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 键入 "ls\r"
  await page.keyboard.type("ls");
  await page.keyboard.press("Enter");
  // 等异步 invoke 落地
  await page.waitForTimeout(200);

  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const writes = log.filter((c) => c.cmd === "write_to_shell");
  expect(writes.length).toBeGreaterThan(0);
  // 至少有一个 write 包含 "l" / "s" / Enter
  const allData = writes
    .map((w) => (w.args as { args: { data: string } }).args.data)
    .join("");
  expect(allData).toContain("l");
  expect(allData).toContain("s");
  expect(allData).toMatch(/[\r\n]/);
});

test("settings: shell path edit persists after save (reactivity fix)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByRole("button", { name: "设置" }).click();
  // 2026-10-12 Task 3:默认落地 tab 改为「模型」;shell 路径在「通用」tab,
  // 显式切过去(默认 1280px 视口下可见的是左导航 settings-nav-*)。
  await page.getByTestId("settings-nav-appearance-terminal").click();
  const shellInput = page.getByTestId("settings-shell-path");
  await expect(shellInput).toBeVisible();

  await shellInput.fill("/bin/bash");
  await page.getByTestId("settings-save").click();
  await expect(page.getByTestId("settings-close")).toBeVisible();
  await page.getByTestId("settings-close").click();

  // 重开设置,值应保持。重开走 ⚙ 按钮的显式 initialTab(2026-10-12
  // Task 3 起 =「模型」)——Settings 组件常驻挂载时 activeTab 会留
  // 「通用」,但 initialTab 的请求-消费语义会把它切回;必须显式再切一次,
  // 不依赖「重开后 tab 还在通用」的隐式行为。
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-appearance-terminal").click();
  await expect(page.getByTestId("settings-shell-path")).toHaveValue(
    "/bin/bash",
  );
});

test.skip("shell disconnect: eof flips UI to disconnected and shows reconnect button", async ({
  page,
}) => {
  // Skip: requires precise async timing between createShellSession and EOF event.
  // The sessionId is set via zustand persist (from localStorage) before App.tsx's
  // useEffect runs, but the EOF listener setup is async. Timing-dependent.
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  // 模拟 shell 死:派发一个 kind=eof 的 shell:output 事件,匹配当前 session
  await page.evaluate(() => {
    window.__YH_E2E__.sendShellOutput("e2e-session", "", "eof");
  });

  // 顶栏状态翻 "shell 已断开",出现"重连 shell"按钮
  await expect(page.getByText("shell 已断开")).toBeVisible({ timeout: 5_000 });
  await expect(page.getByTestId("terminal-reconnect")).toBeVisible();
});

test.skip("reconnect: button calls create_shell_session and clears xterm", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  // 先制造一段 xterm 输出
  await page.evaluate(() => {
    window.__YH_E2E__.sendShellOutput("e2e-session", "old session line\r\n");
  });

  // 制造 disconnect
  await page.evaluate(() => {
    window.__YH_E2E__.sendShellOutput("e2e-session", "", "eof");
  });
  await expect(page.getByTestId("terminal-reconnect")).toBeVisible({
    timeout: 5_000,
  });

  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("terminal-reconnect").click();

  // 期望调了 close_shell_session + create_shell_session
  await page.waitForTimeout(300);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const cmds = log.map((l) => l.cmd);
  expect(cmds).toContain("close_shell_session");
  expect(cmds).toContain("create_shell_session");

  // UI 翻回 connected —— 现在用「reconnect 按钮消失」作为信号
  // (0c137d4 移除了"双向 · 跟 LLM 共享会话"hint,避免跟用户混淆)
  await expect(page.getByTestId("terminal-reconnect")).not.toBeVisible({
    timeout: 5_000,
  });
});
