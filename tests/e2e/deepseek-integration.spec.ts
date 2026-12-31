import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { createByokProvider } from "./helpers/byokProvider";
import { waitForBoot } from "./helpers/boot";

// Skip unless TEST_MODE=live (real API calls, uses quota)
const integrationFlag = process.env.TEST_MODE === "live";
const describeOrSkip = integrationFlag ? test.describe : test.describe.skip;

// API key from .env (loaded by playwright.config.ts).
// `DEEPSEEK_API_KEY` is the name set in .env.example; the test is
// DeepSeek-specific (uses api.deepseek.com/v1), so the OpenAI-named
// `OPENAI_API_KEY` was misleading. Renamed in lockstep with .env.example.
const API_KEY = process.env.DEEPSEEK_API_KEY ?? "";

describeOrSkip("DeepSeek real integration", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
    // Minimal localStorage so the app boots (no API key — Settings UI will configure it)
    await page.addInitScript(() => {
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "openai-compatible",
              baseUrl: "",
              apiKey: "",
              model: "",
              reasoningModel: "",
              thinking: false,
              maxContextMessages: 50,
            },
            shell: { sessionId: null, shell: "/bin/zsh" },
          },
          version: 4,
        }),
      );
    });
  });

  test.afterEach(async ({ page }) => {
    await page.evaluate(() => window.__YH_E2E__.clearLiveConfig());
  });

  /** Open Settings, configure LLM, save. Full user flow. */
  async function configureLLM(
    page: import("@playwright/test").Page,
    opts: {
      apiKey: string;
      baseUrl: string;
      model: string;
      thinking?: boolean;
    },
  ) {
    // 2026-10-20(#112 评审 I-1):当前 UI 的添加流程是「+ 添加供应商」→ 目录
    // 选择器 → 选中条目才实例化编辑器(v39 旧形态已随 #105 退役,旧选择器
    // settings-model 是死选择器)。流程收口在 helpers/byokProvider.ts,
    // live spec 与 mock spec 共用同一份实现 —— live 只在 TEST_MODE=live
    // 下跑,共用才能让这段 UI 步骤在普通 CI 里也被验证。
    await createByokProvider(page, opts);
    // 显式关掉 Settings(保存后已不 dirty,Escape 守卫直接放行),再继续对话。
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("settings-profile-list")).toHaveCount(0);
  }

  /** live shim 需要 key + base_url 才能打真 API。
   *
   *  base_url 从 store 投影读(照常落 localStorage);**key 只能来自 env** ——
   *  store 的 partialize 自 v30 起把 llm.apiKey scrub 成 ""(key 只在 OS
   *  keychain `llm_api_key_<provider_id>`)—— 旧写法从 localStorage 读
   *  llm.apiKey,拿到的永远是空串。 */
  async function enableLiveMode(page: import("@playwright/test").Page) {
    const baseUrl = await page.evaluate(() => {
      const state = (
        JSON.parse(localStorage.getItem("kaya") ?? "{}") as {
          state?: { llm?: { baseUrl?: string } };
        }
      ).state;
      return state?.llm?.baseUrl ?? "";
    });
    await page.evaluate(
      (cfg) => {
        window.__YH_E2E__.setLiveConfig(cfg);
      },
      { apiKey: API_KEY, baseUrl },
    );
  }

  test("single-turn text streaming via Settings UI", async ({ page }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });

    // Step 1: Configure LLM through Settings UI (full user flow)
    await configureLLM(page, {
      apiKey: API_KEY,
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-chat",
    });

    // Step 2: Enable live API mode in the shim (so llm_chat calls real API)
    await enableLiveMode(page);

    // Step 3: Send a message — the full user path
    const composer = page.locator(".composer-input, [placeholder*=帮忙]");
    await composer.fill("What is 2+2?");
    await composer.press("Enter");

    // Step 4: Verify assistant responds (real API call)
    const assistant = page.locator(".message-assistant").last();
    await expect(assistant).toBeVisible({ timeout: 60_000 });
    const text = await assistant.textContent();
    expect(text!.length).toBeGreaterThan(0);
  });

  test("reasoning content via Settings UI with thinking mode", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });

    // Step 1: Configure LLM with thinking mode enabled
    await configureLLM(page, {
      apiKey: API_KEY,
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-chat",
      thinking: true,
    });

    // Step 2: Enable live API mode
    await enableLiveMode(page);

    // Step 3: Send a message
    const composer = page.locator(".composer-input, [placeholder*=帮忙]");
    await composer.fill("Why is the sky blue?");
    await composer.press("Enter");

    // Step 4: Verify reasoning block appears (thinking 开启返回 reasoning_content;
    // reasoning_model 已不在 Settings 配置,为空时 live shim 兜底 deepseek-reasoner)
    const reasoningBlock = page.locator(".reasoning-block").last();
    await expect(reasoningBlock).toBeVisible({ timeout: 60_000 });
  });

  test("tool call: run_shell via Settings UI", async ({ page }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });

    // Step 1: Configure LLM
    await configureLLM(page, {
      apiKey: API_KEY,
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-chat",
    });

    // Step 2: Enable live API mode
    await enableLiveMode(page);

    // Step 3: Send a message that should trigger a tool call
    const composer = page.locator(".composer-input, [placeholder*=帮忙]");
    await composer.fill("Run: echo hello");
    await composer.press("Enter");

    // Step 4: Verify tool call badge appears (LLM uses run_shell tool)
    const toolBadge = page.locator(".tc-block, .tool-call-badge").first();
    await expect(toolBadge).toBeVisible({ timeout: 30_000 });
  });
});
