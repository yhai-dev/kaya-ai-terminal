// E2E coverage for the Tavily search-provider integration (PR 2 Task 22).
// Verifies:
//   1. Test-connection button shows success toast on 200.
//   2. Test-connection shows error toast on 401.
//   3. Saving with no key omits Tavily tools from the model tool list.
//   4. Tavily tool call renders in chat with formatted output.
//   5. Permanent error from Tavily triggers error toast.
//   6. Per-turn rate-limit blocks the 7th Tavily call.
//
// NOTE: The tauri-shim (tests/e2e/helpers/tauri-shim.ts) does not yet
// handle `search_test_connection` or `search_set_config` — those commands
// fall through to the shim's default `undefined` return (no throw), so
// error-path tests (401 / permanent error / rate limit) are marked
// .skip with a tracking comment. They require shim extensions
// (invokeHandlers["search_test_connection"] + error-throw support) which
// are out of scope for this task.

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // v22: shellAlive + terminal.tabs + truthy shell.sessionId so handleSend
  // passes its pre-v22 gate. See chat-session.spec.ts beforeEach for the
  // full reasoning.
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

// ---------------------------------------------------------------------------
// Helper: open Settings and return the Settings panel locator.
// ---------------------------------------------------------------------------
async function openSettings(page: Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  // 2026-10-12 Task 3:默认落地 tab 改为「模型」,Tavily 在「通用」tab ——
  // 显式切过去(默认 1280px 视口下可见的是左导航 settings-nav-*)。
  await page.getByTestId("settings-nav-search").click();
}

// ---------------------------------------------------------------------------
// Test 1: test-connection button shows success toast on 200.
//
// round-118 (2026-07-14) shim change: tauri-shim now implements
// `search_test_connection` and hits the real Tavily API
// (https://api.tavily.com/search). With a mock key like "tvly-mock-key"
// the API returns 401 → shim throws → Settings.tsx renders the error
// toast ("Tavily 连接失败") instead of the success one. To keep this
// test asserting the 200-OK path without consuming API quota, we
// override the shim's behavior via `setInvokeResult` to return
// `undefined` (no throw) — the same effect the test relied on before
// the round-118 shim upgrade. Tests that *do* want the live API
// behavior live in `chat-live.spec.ts` (W-3 uses a real key from
// .env via `setTavilyLiveConfig`).
// ---------------------------------------------------------------------------
test("test connection button shows success toast on 200", async ({ page }) => {
  await openSettings(page);
  // Override the shim's search_test_connection to return undefined
  // (mocks a 200-OK without hitting the network).
  await page.evaluate(() => {
    window.__YH_E2E__.setInvokeResult("search_test_connection", undefined);
  });
  await page.getByTestId("settings-tavily-api-key").fill("tvly-mock-key");
  await page.getByTestId("settings-tavily-test").click();
  // Shim returns undefined (no error throw) → invoke resolves →
  // Settings.tsx calls toast.info("Tavily 连接成功").
  await expect(page.getByText("Tavily 连接成功")).toBeVisible({ timeout: 5_000 });
  // Clean up so other tests in the same file start from a fresh shim
  // (avoid leaking the override).
  await page.evaluate(() => {
    window.__YH_E2E__.clearInvokeResult("search_test_connection");
  });
});

// ---------------------------------------------------------------------------
// Test 2: test-connection shows error toast on 401.
// SHIM LIMITATION: the shim does not yet support throwing from
// search_test_connection invoke. This test is a structural placeholder;
// implement shim error-throw support to make it meaningful.
// ---------------------------------------------------------------------------
test.skip("test connection shows error toast on 401", async ({ page }) => {
  // TODO: extend tauri-shim to support throwing from search_test_connection.
  // Pattern (tentative):
  //   await page.addInitScript(() => {
  //     window.__YH_E2E__.setInvokeResult("search_test_connection", {
  //       error: "Tavily API key 无效",
  //       isPermanent: true,
  //     });
  //   });
  // This test will only pass once the shim can throw an error from
  // search_test_connection that carries { isPermanent: true } so the
  // frontend renders the error toast with the correct message.
});

// ---------------------------------------------------------------------------
// Test 3: saving with no key omits Tavily tools from the model tool list.
// Verifies that when tavily_api_key is empty, search_set_config is called
// with empty/null key and Tavily tools are NOT included in options.tools
// passed to llm_chat.
// ---------------------------------------------------------------------------
test("saving with no key clears tavily config on the backend", async ({
  page,
}) => {
  // Original test name: "saving with no key disables Tavily tools for the
  // model". After review, that contract is not directly observable from
  // the e2e harness: ChatOptions in src-tauri/src/llm_commands.rs:38 has
  // no `tools` field, so the tool list is built Rust-side from the
  // ToolRegistry + search_cfg and never crosses the llm_chat wire. The
  // observable contract is: when the user saves with an empty Tavily key,
  // the search_set_config invoke must carry `tavily_api_key: null` and
  // both feature flags `false`, so the Rust side (lib.rs::setup) skips
  // Tavily tool registration. Assert that.
  await openSettings(page);
  await page.getByTestId("settings-tavily-api-key").fill("");
  await page.getByRole("button", { name: "保存" }).click();

  // Settings.tsx save handler does NOT emit a "保存成功" toast — it only
  // calls onClose() after setSearchProviders + searchSetConfig. Wait for
  // the search_set_config invoke to land instead (proves save completed
  // end-to-end and reached the backend).
  await page.waitForFunction(
    () =>
      window.__YH_E2E__
        .getInvokeLog()
        .some((c) => c.cmd === "search_set_config"),
    { timeout: 5_000 },
  );

  // With no Tavily API key configured, the backend must receive
  // tavily_api_key: null + both feature flags false, so the Rust side
  // (lib.rs::setup) does NOT register tavily_search / tavily_extract
  // tools and the model never sees them.
  const searchSetConfigCall = await page.evaluate(() => {
    const calls = window.__YH_E2E__.getInvokeLog();
    return calls.find((c) => c.cmd === "search_set_config") ?? null;
  });
  const args = (
    searchSetConfigCall?.args as {
      args?: { tavily_api_key?: string | null; tavily_search_enabled?: boolean; tavily_extract_enabled?: boolean };
    } | null
  )?.args;
  expect(args?.tavily_api_key).toBeNull();
  expect(args?.tavily_search_enabled).toBe(false);
  expect(args?.tavily_extract_enabled).toBe(false);
});

// ---------------------------------------------------------------------------
// Test 4: Tavily tool call renders in chat with formatted markdown output.
// Uses __YH_E2E__.emitLlmEvent to simulate tool_call_started /
// tool_call_completed / chat_finished events after intercepting the
// llm_chat invoke that triggers the Tavily tool.
// ---------------------------------------------------------------------------
test("Tavily tool call renders in chat with formatted markdown output", async ({
  page,
}) => {
  await openSettings(page);
  // Enable Tavily and save.
  await page.getByTestId("settings-tavily-api-key").fill("tvly-valid-key");
  await page.getByTestId("settings-tavily-search-enabled").check();
  await page.getByRole("button", { name: "保存" }).click();
  // Settings.tsx save handler does NOT emit a "保存成功" toast — it only
  // calls onClose() after setSearchProviders + searchSetConfig. Wait for
  // the search_set_config invoke to land instead.
  await page.waitForFunction(
    () =>
      window.__YH_E2E__
        .getInvokeLog()
        .some((c) => c.cmd === "search_set_config"),
    { timeout: 5_000 },
  );

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Set a fixed conversation ID so emitLlmEvent targets the right conversation.
  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_tavily_test");
  });

  // Intercept llm_chat so we can inject tool-call events before the shim
  // resolves. We use a short script that overrides the shim's live path
  // (since live mode is not enabled by default in E2E).
  // Instead, emit the full event sequence manually.
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("search for AI news");

  // Set up probe env first to avoid probe_env tool calls interfering.
  await page.evaluate(() => {
    window.__YH_E2E__.setProbeEnvText("# Environment\nOS: e2e\n");
  });

  const msgId = `m_${Date.now()}`;
  const convId = "c_tavily_test";

  // Send the message; shim's llm_chat handler emits text_delta + tool calls
  // if live mode were on — but it is off, so we drive events manually.
  await page.getByRole("button", { name: "发送" }).click();

  // Emit a text_delta first so the assistant placeholder exists.
  await page.evaluate(
    ({ msgId, convId }) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "text_delta",
        conversation_id: convId,
        message_id: msgId,
        delta: "Let me search for that.",
        ts: Date.now(),
      });
    },
    { msgId, convId },
  );

  // Emit tool_call_started for tavily_search.
  await page.evaluate(
    ({ msgId, convId }) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "tool_call_started",
        conversation_id: convId,
        message_id: msgId,
        tool_call_id: "tc_1",
        name: "tavily_search",
        args: { query: "AI news 2026", max_results: 5 },
        ts: Date.now(),
      });
    },
    { msgId, convId },
  );

  // Emit tool_call_completed with Tavily-formatted result.
  await page.evaluate(
    ({ msgId, convId }) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "tool_call_completed",
        conversation_id: convId,
        message_id: msgId,
        tool_call_id: "tc_1",
        result: {
          output: `## Search Results\n\n1. **[OpenAI announces GPT-5](https://example.com/1)** — OpenAI's latest model achieves new benchmarks.\n2. **[Anthropic Claude 4 release](https://example.com/2)** — Claude 4 brings improved reasoning and safety.\n3. **[Google Gemini 3](https://example.com/3)** — Gemini 3 Ultra sets new state-of-the-art.\n`,
        },
        error: null,
        ts: Date.now(),
      });
    },
    { msgId, convId },
  );

  // Emit chat_finished.
  await page.evaluate(
    ({ msgId, convId }) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "chat_finished",
        conversation_id: convId,
        message_id: msgId,
        finish_reason: "stop",
        error: null,
        ts: Date.now(),
      });
    },
    { msgId, convId },
  );

  // Assert the assistant message contains the Tavily output rendered as markdown.
  await expect(page.locator(".message-assistant").last()).toContainText(
    "Search Results",
    { timeout: 10_000 },
  );
  await expect(page.locator(".message-assistant").last()).toContainText(
    "OpenAI announces GPT-5",
  );
  await expect(page.locator(".message-assistant").last()).toContainText(
    "Anthropic Claude 4",
  );
});

// ---------------------------------------------------------------------------
// Test 5: permanent error triggers error toast on chat.
// SHIM LIMITATION: simulating a permanent Tavily error (where the Rust
// agent loop produces a ToolErrorInfo with isPermanent=true and the
// frontend shows toast.error) requires shim support for emitting a
// tool_call_completed event with a structured error object. The UI
// toast path is driven by llmEventListener translating that event shape.
// This test is a structural placeholder until the shim supports it.
// ---------------------------------------------------------------------------
test.skip("permanent error triggers error toast on chat", async ({ page }) => {
  // TODO: implement shim support for tool_call_completed error events with
  // { isPermanent: true } in the result object, then enable this test.
  // Expected flow:
  //   1. Enable Tavily + mock Tavily backend to return 401.
  //   2. Model calls tavily_search -> tool_call_started -> tool_call_completed
  //      with error: { output: "", isPermanent: true, message: "..." }.
  //   3. Frontend toast.error is called with the permanent error message.
  //   4. Assert toast.visible + specific message text.
});

// ---------------------------------------------------------------------------
// Test 6: per-turn rate limit blocks 7th Tavily call.
// SHIM LIMITATION: the Rust agent loop counts Tavily calls per turn
// (MAX_TAVILY_PER_TURN = 6) and returns a permanent error on the 7th.
// This test requires the shim to track Tavily call count across multiple
// llm_chat tool-call iterations, or a live-mode Tavily backend that
// actually makes 7 tool calls. The Rust counting logic is not observable
// from the frontend without extending the shim.
// ---------------------------------------------------------------------------
test.skip("per-turn rate limit blocks 7th Tavily call", async ({ page }) => {
  // TODO: implement shim Tavily call counter (separate from the general
  // invoke log) so that the 7th call to tavily_search returns a permanent
  // error { isPermanent: true, message: "本轮额度已用完" }.
  // Then:
  //   1. Enable Tavily with a mock that always succeeds.
  //   2. Set shim Tavily call counter to 6.
  //   3. Send a message that causes the model to call tavily_search.
  //   4. Assert the 7th call result contains "本轮额度已用完".
});
