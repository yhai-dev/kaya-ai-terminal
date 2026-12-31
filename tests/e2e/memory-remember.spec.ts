import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 API key + shell 会话,跳过配置引导(与 chat.spec.ts 同种子)。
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
          terminal: {
            tabs: [
              {
                id: "tab_seed_1",
                sessionId: "",
                title: "shell",
                cwd: "~/.kaya",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            ],
            activeTabId: "tab_seed_1",
          },
          shellAlive: true,
          viewMode: "split",
          lastActivePane: "terminal",
        },
        version: 22,
      }),
    );
  });
});

for (const text of ["记住:我喜欢 vim", "别忘记 我偏好简体中文", "记住:规则:提交前跑测试",
  "记住我喜欢 vim，然后帮我看看配置", "这个偏好你记住，然后继续"]) {
  test("记忆请求由 Codex 处理一次且不伪造保存结果 — "+text, async ({page}) => {
    await page.goto("/");
    await waitForBoot(page);
    const input = page.getByTestId("composer-input");
    await input.fill(text);
    await input.press("Enter");
    await expect(input).toHaveValue("");
    const calls = await page.evaluate(()=>window.__YH_E2E__.getLlmChatCalls());
    expect(calls).toHaveLength(1);
    expect(calls[0].args).toMatchObject({args:{user_text:text,options:{runtime:"codex"}}});
    expect(JSON.stringify(calls[0].args)).not.toContain("Synthetic shared preference");
    const log = await page.evaluate(()=> window.__YH_E2E__.getInvokeLog().map(c=>c.cmd));
    expect(log.filter(cmd => cmd.startsWith("memory_"))).toEqual([]);
    expect(log).not.toContain("codex_shared_memory");
    await expect(page.getByText(/已记住|已归档/)).toHaveCount(0);
  });
}

test("记忆请求在送入 Codex 前脱敏", async ({page}) => {
  await page.goto("/");
  await waitForBoot(page);
  const key = "sk-0123456789abcdef0123456789abcdef";
  const input=page.getByTestId("composer-input");
  await input.fill("记住:我的 key 是 "+key);
  await input.press("Enter");
  await expect(input).toHaveValue("");
  const calls=await page.evaluate(()=>window.__YH_E2E__.getLlmChatCalls());
  expect(calls).toHaveLength(1);
  expect(JSON.stringify(calls[0])).not.toContain(key);
  await expect(page.locator(".message-user").last()).not.toContainText(key);
});
