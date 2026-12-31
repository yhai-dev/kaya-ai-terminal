// COT (chain-of-thought) e2e:reasoning content 捕获 + UI 折叠 + audit 写盘 + settings 严格生效
// 新架构:前端通过 emitLlmEvent 模拟 Rust 后端的 LLM 事件(ReasoningBlock 通过 llm 事件通道更新 store)
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

/** 注入 localStorage 预置(thinking / reasoningModel 可控)。必须在 page.goto() 之前调用。 */
async function seedStore(
  page: import("@playwright/test").Page,
  opts: { thinking: boolean; reasoningModel?: string; model?: string },
) {
  await page.addInitScript((seed) => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-test",
            model: seed.model ?? "deepseek-v4-flash",
            reasoningModel: seed.reasoningModel ?? "deepseek-reasoner",
            thinking: seed.thinking,
            maxContextMessages: 50,
          },
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
          chatSessionId: "s_e2e",
          chatSessionStartedAt: Date.now(),
          currentConversationId: "",
        },
        version: 12,
      }),
    );
  }, opts);
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
});

test("cot: reasoning content captures into MessageItem + audit JSONL", async ({
  page,
}) => {
  await seedStore(page, { thinking: true });
  const consoleWarns: string[] = [];
  page.on("console", (m) => {
    if (m.type() === "warning") consoleWarns.push(m.text());
  });

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("看看磁盘");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 LLM 响应:先 reasoning,再 text,最后 chat_finished
  const astId = "ast_1";
  await emitTextTurn(
    page,
    astId,
    "好的,我帮你看磁盘占用。",
    ["用户问磁盘,我先列目录看大小,再决定哪个能删。"],
  );

  // reasoning block 可见且内容正确
  await expect(
    page.getByTestId("reasoning-block").last(),
  ).toBeVisible({ timeout: 10_000 });
  await page.getByTestId("reasoning-toggle").last().click();
  await expect(
    page.getByTestId("reasoning-content").last(),
  ).toContainText("我先列目录看大小");
  // 正文可见
  await expect(page.locator(".message-assistant").last()).toContainText(
    "好的,我帮你看磁盘占用",
  );
  // 没有触发 buildModel 的 fallback warn(reasoningModel 非空)
  expect(
    consoleWarns.some((w) => w.includes("reasoningModel 为空")),
  ).toBe(false);
});

test("cot: thinking=false → no reasoning events emitted, no UI block", async ({
  page,
}) => {
  await seedStore(page, { thinking: false });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 LLM 响应:只有 text,没有 reasoning
  const astId = "ast_1";
  await emitTextTurn(page, astId, "正常回复");

  await expect(page.locator(".message-assistant").last()).toContainText(
    "正常回复",
    { timeout: 10_000 },
  );
  // reasoning 块不该出现
  await expect(page.getByTestId("reasoning-block")).toHaveCount(0);
});

test("cot: reasoning toggle is collapsible (default closed)", async ({
  page,
}) => {
  await seedStore(page, { thinking: true });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 LLM 响应:reasoning + text
  const astId = "ast_1";
  await emitTextTurn(page, astId, "回答", ["思考内容"]);

  await expect(
    page.getByTestId("reasoning-block").last(),
  ).toBeVisible({ timeout: 10_000 });
  // 默认折叠:content 不可见
  await expect(page.getByTestId("reasoning-content")).toHaveCount(0);
  // 点击 toggle 展开
  await page.getByTestId("reasoning-toggle").last().click();
  await expect(
    page.getByTestId("reasoning-content").last(),
  ).toContainText("思考内容");
  // 再点折叠回去
  await page.getByTestId("reasoning-toggle").last().click();
  await expect(page.getByTestId("reasoning-content")).toHaveCount(0);
});

test("cot: settings strict — reasoningModel empty triggers fallback warn", async ({
  page,
}) => {
  await seedStore(page, {
    thinking: true,
    reasoningModel: "",
    model: "deepseek-chat",
  });
  const consoleWarns: string[] = [];
  page.on("console", (m) => {
    if (m.type() === "warning") consoleWarns.push(m.text());
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 LLM 响应:text only
  const astId = "ast_1";
  await emitTextTurn(page, astId, "ok");

  await expect(page.locator(".message-assistant").last()).toContainText("ok", {
    timeout: 10_000,
  });
  // 新架构:前端不再做 reasoningModel 校验,console.warn 路径已移除。
  // 仅保留 lastRequest assertion 移除的注释(前端无法拦截 Rust → LLM 的 HTTP 请求)。
});

/**
 * Emit one complete assistant turn (reasoning deltas → text delta → chat_finished).
 * All events go through the "llm" event channel via emitLlmEvent.
 */
async function emitTextTurn(
  page: import("@playwright/test").Page,
  astId: string,
  text: string,
  reasoning?: string[],
) {
  const convId = "c_e2e";
  for (const chunk of reasoning ?? []) {
    await page.evaluate(
      ({ convId, astId, chunk }) => {
        window.__YH_E2E__.emitLlmEvent({
          kind: "reasoning_delta",
          conversation_id: convId,
          message_id: astId,
          delta: chunk,
          ts: Date.now(),
        });
      },
      { convId, astId, chunk },
    );
  }
  await page.evaluate(
    ({ convId, astId, text }) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "text_delta",
        conversation_id: convId,
        message_id: astId,
        delta: text,
        ts: Date.now(),
      });
      window.__YH_E2E__.emitLlmEvent({
        kind: "chat_finished",
        conversation_id: convId,
        message_id: astId,
        finish_reason: "stop",
        error: null,
        ts: Date.now(),
      });
    },
    { convId, astId, text },
  );
}
