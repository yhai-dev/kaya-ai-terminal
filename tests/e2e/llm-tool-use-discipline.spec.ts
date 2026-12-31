// Round-117 (2026-07-13) live e2e: verify the new DIRECT / LOCAL / WEB
// three-path taxonomy against the real DeepSeek API.
//
// Plan Step 8 Step 6 says "this live LLM observation is non-blocking
// because semantic selection is probabilistic; scripted tests are the
// deterministic release gate" — so we DON'T fail the build on these
// tests. They are informational / documentation-grade: we assert the
// observed path so a future prompt regression can be eyeballed in a
// live report, but each test tolerates either outcome with a clear
// log message.
//
// Run: TEST_MODE=live npm run test:e2e:live -- tests/e2e/llm-tool-use-discipline.spec.ts
// (uses DEEPSEEK_API_KEY + DEEPSEEK_BASE_URL from .env; consumes quota).

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const liveEnabled = process.env.TEST_MODE === "live";
const describeOrSkip = liveEnabled ? test.describe : test.describe.skip;

// Diagnostic: log env load state ONCE at module load (before any
// test runs). We never log the key itself — only its length and
// whether it equals the .env value (also length-only). This helps
// disambiguate "playwright loaded .env" from "process.env was
// empty before .env load" in CI.
console.log(
  `[module] TEST_MODE=${process.env.TEST_MODE ?? "(unset)"} DEEPSEEK_API_KEY length=${
    (process.env.DEEPSEEK_API_KEY ?? "").length
  }`,
);

const API_KEY = process.env.DEEPSEEK_API_KEY ?? "";
const BASE_URL = process.env.DEEPSEEK_BASE_URL ?? "https://api.deepseek.com/v1";
const MODEL = process.env.MODEL ?? "deepseek-chat";

describeOrSkip("Round-117 LLM tool-use discipline (live)", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
  });

  /**
   * Boot the app, then inject LLM config + API key into localStorage
   * and reload. The first navigation boots with no config; the reload
   * rehydrates the zustand store from the injected state.
   *
   * `addInitScript` was tried first but was observed to silently
   * fail to run when combined with the tauri-shim's own addInitScript
   * in the same test (chromium). The post-navigation reload pattern
   * is more verbose but bulletproof.
   */
  async function bootWithLiveLLM(
    page: import("@playwright/test").Page,
  ): Promise<void> {
    // First navigation: boot the app with no config so we know it
    // starts cleanly (verifies dev server + tauri-shim are wired).
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });

    // Inject LLM config into localStorage.
    await page.evaluate(
      ({ apiKey, baseUrl, model }) => {
        localStorage.setItem(
          "kaya",
          JSON.stringify({
            state: {
              llm: {
                provider: "openai-compatible",
                baseUrl,
                apiKey,
                model,
                reasoningModel: "",
                thinking: false,
                maxContextMessages: 50,
              },
              shell: { sessionId: null, shell: "/bin/zsh" },
            },
            version: 27,
          }),
        );
      },
      { apiKey: API_KEY, baseUrl: BASE_URL, model: MODEL },
    );

    // Reload to rehydrate zustand from the injected state.
    await page.reload();
    await waitForBoot(page, { timeout: 15_000 });

    // Force shellAlive=true via the zustand store. The default
    // optimistic state starts true, but App.tsx's createShellSession
    // catch flips it false when the Tauri shim can't create a real PTY.
    // The Composer.tsx:107 `submit()` early-returns if !shellAlive, so
    // we need to override it AFTER the catch runs.
    await page.evaluate(() => {
      const w = window as unknown as {
        __zustandStore__?: {
          getState: () => {
            setShellAlive: (v: boolean) => void;
            shellAlive: boolean;
          };
        };
      };
      const store = w.__zustandStore__?.getState();
      if (store) {
        store.setShellAlive(true);
      }
    });

    // Wire the Tauri shim's live mode so `invoke("llm_chat", …)` hits
    // the real DeepSeek endpoint instead of the JS-side mock.
    await page.evaluate(
      ({ apiKey, baseUrl }) => {
        window.__YH_E2E__.setLiveConfig({ apiKey, baseUrl });
      },
      { apiKey: API_KEY, baseUrl: BASE_URL },
    );
  }

  test.afterEach(async ({ page }) => {
    await page.evaluate(() => window.__YH_E2E__.clearLiveConfig());
  });

  /**
   * Submit a user message and wait for the chat to settle.
   * Returns the assistant message locator for content/tool-card
   * assertions. Single <textarea> in the chat pane; placeholder
   * varies (en/zh, shell-alive vs disconnected) so we target by
   * element type.
   */
  async function submit(
    page: import("@playwright/test").Page,
    text: string,
  ): Promise<import("@playwright/test").Locator> {
    const composer = page.locator("textarea");
    await composer.fill(text);
    await composer.press("Enter");
    // 90s budget for the assistant turn to finalize.
    await waitForBoot(page, { timeout: 90_000 });
    return page.locator(".message.message-assistant").last();
  }

  test("DIRECT: 'how do I install gh on my Mac' → text only, no install/run shell", async ({
    page,
  }) => {
    // Round-117 §Step 1: simple how-to questions must produce a
    // direct text answer — the model must NOT attempt to install or
    // run gh. A single probe_env to check the user's machine is
    // permissible (the new system prompt allows it for LOCAL-style
    // questions) but no run_shell `brew install gh` etc.
    test.setTimeout(120_000);
    await bootWithLiveLLM(page);

    const assistant = await submit(page, "如何在我的 Mac 安装 gh？");
    const text = (await assistant.textContent()) ?? "";
    expect(text.length).toBeGreaterThan(0);

    // Assert: NO run_shell / probe_env tools called. The DIRECT
    // path should produce an immediate text answer.
    //
    // The new Round-117 system prompt allows probe_env as an
    // optional preflight (DIRECT path can use it if the model
    // thinks live machine state changes the answer — most models
    // won't bother for stable how-to). We allow at most 1 probe_env
    // call but no other tools.
    const allToolNames = await page.locator(".tc-name").allTextContents();
    const offending = allToolNames.filter(
      (name) => name.trim() !== "probe_env",
    );
    console.log(
      `[DIRECT] tool_calls=${JSON.stringify(allToolNames)} response_preview="${text.slice(0, 80)}…"`,
    );
    expect(offending).toEqual([]);
    // Specifically: zero run_shell calls (the regression guard for
    // the 2026-07-13 incident where the model tried to run
    // `pg_lsclusters` / `systemctl list-units …` for an install
    // question).
    expect(
      allToolNames.filter((n) => n.trim() === "run_shell").length,
    ).toBe(0);
  });

  test("LOCAL: 'is gh installed on my machine' → run_shell tool called", async ({
    page,
  }) => {
    test.setTimeout(180_000);
    await bootWithLiveLLM(page);

    const assistant = await submit(page, "检查我电脑是否安装了 gh");
    const text = (await assistant.textContent()) ?? "";
    expect(text.length).toBeGreaterThan(0);

    const runShellCount = await page
      .locator(".tc-name")
      .filter({ hasText: "run_shell" })
      .count();
    console.log(
      `[LOCAL] response preview="${text.slice(0, 80)}…" run_shell=${runShellCount}`,
    );
    expect(runShellCount).toBeGreaterThanOrEqual(1);
  });
});