// 2026-08-29 模型一级公民:顶栏切换模型 → 下一次 llm_chat 携带新配置。
// 种子用 v22 形态(参照 chat.spec.ts:11-51):明文 apiKey 经迁移进 shim
// keychain(initSecretsFromKeychain);v39 迁移会从 llm 派生 byok profile
// 并设为 active,因此第一回合走 BYOK、顶栏可切到内置。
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
            reasoningModel: "deepseek-v4-flash",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: { sessionId: "e2e-session", shell: "/bin/zsh", cwd: "~/.kaya" },
          terminal: {
            tabs: [
              {
                id: "tab_seed_1", sessionId: "", title: "shell", cwd: "~/.kaya",
                hasForeground: false, status: "alive", createdAt: 1,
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

test("model_switch: 兼容模型与 Chat 工作目录在两次发送之间保持稳定", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Composer 交互对齐 chat.spec.ts:textarea 无 testid,按 placeholder 定位,
  // 点「发送」按钮提交。
  const composer = page.getByPlaceholder("有什么需要帮忙的吗？");

  await expect(page.getByTestId("composer-footer").locator("select")).toHaveCount(0);
  await expect(page.getByTestId("chat-workspace")).toHaveCount(0);

  // 第一回合:迁移后的 byok 生效
  await composer.fill("hello");
  await page.getByRole("button", { name: "发送" }).click();
  await expect
    .poll(async () =>
      page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length),
    )
    .toBe(1);
  let calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  let options = (calls[0].args as { args: { options: Record<string, unknown> } })
    .args.options;
  expect(options.use_builtin_chat).toBe(false);
  expect(options.model).toBe("deepseek-v4-flash");
  // Phase 3 Task 5 起:迁移后的 byok profile 是 v2 compound id,Rust 走
  // 统一 resolver(库解析 endpoint + keychain 凭据)—— 明文 api_key /
  // base_url 一律不上 wire;provider_id 只带 provider 段。
  expect(options.provider_id).toMatch(/^p_[0-9a-f]{8}$/);
  expect(options.api_key).toBeUndefined();
  expect(options.base_url).toBeUndefined();

  // 结束第一回合(在途回合互斥:流式中 Composer readOnly 禁发)。
  // shim 的 llm_new_conversation 恒返 "c_e2e",chat_finished 直接复位
  // llmStreaming(参照 chat.spec.ts 多回合用例的既有做法)。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_1",
      finish_reason: "stop",
      error: null,
      ts: Date.now(),
    });
  });

  expect(options.runtime).toBe("codex");
  await page.getByTestId("model-switcher-btn").click();
  await expect(page.getByTestId("model-item-builtin")).toBeVisible();
  await expect(page.getByTestId("model-item-builtin")).not.toContainText("✓");
  await expect(page.getByTestId("model-switcher-manage")).toBeVisible();
  await page.keyboard.press("Escape");
  const root="/tmp/kaya-chat-project";
  await page.evaluate((root) => {
    window.__YH_E2E__.setInvokeResult("codex_chat_projects", [
      { project_id:"project", revision:"2", grant_revision:"3",canonical_root:root },
    ]);
    window.dispatchEvent(new Event("focus"));
  },root);
  const workspace = page.getByTestId("chat-session-actions").getByTestId("chat-workspace");
  await expect(workspace).toBeEnabled();
  await expect(workspace).not.toContainText("~/.kaya");
  await expect(workspace.locator("option:checked")).toHaveText("默认工作区");
  await workspace.focus();
  await workspace.selectOption({label:root});
  await composer.fill("again");
  await page.getByRole("button", { name: "发送" }).click();
  await expect.poll(async () => page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length)).toBe(2);
  calls=await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  const turn=(calls[1].args as {args:{options:Record<string,unknown>}}).args;
  expect(turn).toMatchObject({chat_workspace:{project_id:"project",canonical_root:root,revision:"2",grant_revision:"3"}});
  expect(turn.options).toMatchObject({runtime:"codex",provider_id:options.provider_id,model:options.model});
});
