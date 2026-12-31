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
            // 内置模式:目录展开只对 provider=yunhou 有意义
            provider: "yunhou",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-v4-flash",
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

test("内置模型可直接走 Codex 对话，也可在模型选择器中与模型库模型双向切换", async ({page}) => {
  await page.goto("/");
  await waitForBoot(page);
  const input = page.getByTestId("composer-input");
  await expect(page.getByTestId("model-switcher-btn")).toContainText("内置模型");

  // 1. 直接使用内置模型发起 Codex 对话。
  await input.fill("hello from builtin");
  await page.getByRole("button", { name: "发送" }).click();
  await expect(input).toHaveValue("");
  let calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  expect(calls).toHaveLength(1);
  expect(calls[0].args).toMatchObject({
    args: {
      user_text: "hello from builtin",
      options: { runtime: "codex", use_builtin_chat: true },
    },
  });
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_builtin_1",
      finish_reason: "stop",
      error: null,
      ts: Date.now(),
    });
  });

  // 2. 打开模型选择器：内置模型带 Limited 兼容徽标，也可切换到模型库模型继续对话。
  await page.getByTestId("model-switcher-btn").click();
  const builtinItem = page.getByTestId("model-item-builtin");
  await expect(builtinItem).toBeVisible();
  await expect(builtinItem.getByTestId("model-compat-badge")).toHaveAttribute(
    "data-compat-status",
    "limited",
  );
  await expect(page.getByTestId("model-switcher-manage")).toBeVisible();
  const item = page.getByTestId("model-item-p_c0de0003:gpt-4o-mini");
  await expect(item.getByTestId("model-compat-badge")).toBeVisible();
  await item.click();
  await expect(page.getByTestId("model-switcher-btn")).toContainText("gpt-4o-mini");

  await input.fill("do not lose this");
  await page.getByRole("button",{name:"发送"}).click();
  await expect(input).toHaveValue("");
  calls = await page.evaluate(()=>window.__YH_E2E__.getLlmChatCalls());
  expect(calls).toHaveLength(2);
  expect(calls[1].args).toMatchObject({args:{
    user_text:"do not lose this", options:{runtime:"codex",model:"gpt-4o-mini",provider_id:"p_c0de0003"}
  }});
});

test("网关关闭时保留输入并阻止重复安装与 Native 回退", async ({page}) => {
  await page.goto("/");
  await waitForBoot(page);
  await page.evaluate(() => window.__YH_E2E__.setInvokeResult("codex_runtime_status",{available:false,reason_code:"gateway_unavailable"}));
  const input=page.getByTestId("composer-input");
  await input.fill("waiting");
  await input.press("Enter");
  await expect(page.getByText(/模型网关未运行/)).toBeVisible();
  await expect(input).toHaveValue("waiting");
  await expect(page.getByTestId("composer-install-codex")).toHaveCount(0);
  expect(await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls())).toHaveLength(0);
});
