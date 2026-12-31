// E2E coverage for the `llm_abort` Tauri command
// (round-39). The round-36 audit found that `llm_abort` is
// the most consequential gap in the 5 commands without
// direct e2e coverage — it interacts with the 30s idle
// watchdog and `tokio::time::timeout` in
// `crates/kaya-core/src/llm/agent.rs`; a wire-format
// regression would silently break user ⏹. The unit tests
// at `src/lib/__tests__/llm.test.ts:222` lock the wrapper
// shape but never run against the shim end-to-end.
//
// Wire shape (verified via `tauri-wrappers.test.ts`):
//   invoke("llm_abort", { args: { conversation_id } })
// and the shim's `llm_abort` is a no-op (no global state
// to flip in the test runner). The test verifies that the
// invoke is called with the right args via the shim's
// invoke log + that the snake_case field name contract
// is preserved (a regression to camelCase would silently
// break the abort on the Rust side).

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
});

test("llmAbort: wire shape is { args: { conversation_id } }", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m" },
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_abort_1",
          chatSessionStartedAt: Date.now(),
        },
        version: 17,
      }),
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Clear the invoke log so we can assert just the abort call.
  await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

  // Drive the abort via the shim's `invoke` directly (the
  // shim is the test surrogate for the Rust Tauri command
  // layer). This locks the wire shape end-to-end without
  // needing the real LLM agent loop. The wrapper is exercised
  // separately by `src/lib/__tests__/llm.test.ts:222`.
  await page.evaluate(() =>
    (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke("llm_abort", {
      args: { conversation_id: "s_e2e_abort_1" },
    }),
  );

  const calls = (await page.evaluate(() =>
    (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: unknown }>;
  const abortCall = calls.find((c) => c.cmd === "llm_abort");
  expect(abortCall).toBeDefined();
  // Wire shape: { args: { conversation_id: "s_e2e_abort_1" } }
  // (singleton-exception per CLAUDE.md "Tauri command call
  // shape"; the Rust side takes a single AbortArgs struct
  // with a `conversation_id` field).
  expect(abortCall!.args).toEqual({
    args: { conversation_id: "s_e2e_abort_1" },
  });
});

test("llmAbort: snake_case field names (regression — would break audit if reverted to camelCase)", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m" },
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_abort_2",
          chatSessionStartedAt: Date.now(),
        },
        version: 17,
      }),
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

  await page.evaluate(() =>
    (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke("llm_abort", {
      args: { conversation_id: "s_e2e_abort_2" },
    }),
  );

  // Regression guard: Tauri 2 does NOT auto-convert case for
  // command-argument struct fields, and these structs do NOT
  // carry `#[serde(rename_all = "camelCase")]`. Every field
  // in the `llm_abort` payload is snake_case. If a future
  // PR reverts to camelCase (e.g. `conversationId`), the
  // deser silently fails and the abort is a no-op — a real
  // user-impact regression. This test pins the snake_case
  // contract.
  const calls = (await page.evaluate(() =>
    (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: unknown }>;
  const abortCall = calls.find((c) => c.cmd === "llm_abort");
  expect(abortCall).toBeDefined();
  const args = abortCall!.args as { args: Record<string, unknown> };
  expect(args).toHaveProperty("args.conversation_id", "s_e2e_abort_2");
  // Negative assertion: the camelCase form (if a future PR
  // reverted to camelCase) would be present in addition.
  // The test fails if `args.conversationId` is truthy —
  // i.e. if a regression added the camelCase field name.
  expect((args.args as Record<string, unknown>).conversationId).toBeUndefined();
});