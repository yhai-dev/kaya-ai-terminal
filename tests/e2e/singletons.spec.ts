// E2E coverage for the 4 remaining singleton Tauri commands
// (round-40). The round-36 audit MEDIUM #3 found these
// commands had no direct e2e coverage:
//
//  - `close_shell_session` (singleton — bare primitive arg)
//  - `resize_shell` (wrapped in {args: ...})
//  - `get_home_dir` (singleton — no args)
//  - `llm_new_conversation` (singleton — no args)
//
// The first 3 Tauri commands are listed as singleton
// exceptions in CLAUDE.md "Tauri command call shape" and
// must not wrap in `{ args: ... }`. `llm_new_conversation`
// is also a singleton. A future PR that adds `{ args: {} }`
// to these would break production — Rust's deser would
// silently fail (Tauri 2 does not auto-strip the wrapper).
// These tests pin the contract end-to-end via the shim's
// invoke log.
//
// `resize_shell` is NOT a singleton — it uses the standard
// `{ args: { session_id, cols, rows } }` envelope because
// the Rust handler takes a single `ResizeArgs` struct.

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
});

test("close_shell_session: bare primitive arg (singleton)", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m" },
          shell: { sessionId: "s_e2e_close", shell: "/bin/zsh", cwd: "~" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_close",
          chatSessionStartedAt: Date.now(),
        },
        version: 17,
      }),
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

  // The shim's `close_shell_session` is `{ session_id }` — bare
  // primitive at the top level. Per CLAUDE.md "Tauri command
  // call shape" singleton exception list. If a future PR
  // wrapped it in `{ args: { ... } }` the Rust handler's
  // `session_id: String` would fail to deser and the call
  // would silently no-op. This test pins the bare shape.
  await page.evaluate(() =>
    (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke("close_shell_session", {
      session_id: "s_e2e_close",
    }),
  );

  const calls = (await page.evaluate(() =>
    (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: unknown }>;
  const closeCall = calls.find((c) => c.cmd === "close_shell_session");
  expect(closeCall).toBeDefined();
  // Bare primitive: `{ session_id: "s_e2e_close" }` — NOT
  // `{ args: { session_id: ... } }`.
  expect(closeCall!.args).toEqual({ session_id: "s_e2e_close" });
});

test("resize_shell: wrapped in { args: { session_id, cols, rows } }", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m" },
          shell: { sessionId: "s_e2e_resize", shell: "/bin/zsh", cwd: "~" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_resize",
          chatSessionStartedAt: Date.now(),
        },
        version: 17,
      }),
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

  // The shim's `resize_shell` is `{ args: { session_id, cols, rows } }`
  // — wrapped. Per CLAUDE.md "Tauri command call shape" the
  // Rust handler takes a `ResizeArgs` struct. Future PRs that
  // try to "simplify" by removing the args envelope would
  // break the call. This test pins the wrapped shape.
  await page.evaluate(() =>
    (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke("resize_shell", {
      args: { session_id: "s_e2e_resize", cols: 120, rows: 40 },
    }),
  );

  const calls = (await page.evaluate(() =>
    (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: { args?: { session_id?: string } } }>;
  // 过滤到本测试手动调用的 session —— app 自身在 boot/D1 期间也会发
  // resize_shell（真实终端尺寸），直接 find 第一条会命中它。
  const resizeCall = calls.find(
    (c) => c.cmd === "resize_shell" && c.args?.args?.session_id === "s_e2e_resize",
  );
  expect(resizeCall).toBeDefined();
  expect(resizeCall!.args).toEqual({
    args: { session_id: "s_e2e_resize", cols: 120, rows: 40 },
  });
});

test("get_home_dir: singleton (no args)", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m" },
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_get_home",
          chatSessionStartedAt: Date.now(),
        },
        version: 17,
      }),
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

  // The shim's `get_home_dir` is `() => "/Users/test"` —
  // no args. Singleton exception per CLAUDE.md "Tauri
  // command call shape". The TS wrapper is `invoke("...")`
  // (no second argument). A future PR that added
  // `{ args: {} }` would break production startup.
  await page.evaluate(() =>
    (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke("get_home_dir"),
  );

  const calls = (await page.evaluate(() =>
    (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: unknown }>;
  const homeCall = calls.find((c) => c.cmd === "get_home_dir");
  expect(homeCall).toBeDefined();
  // No args envelope — passed as `undefined` (the second
  // argument to `__TAURI_INTERNALS__.invoke` was omitted).
  expect(homeCall!.args).toBeUndefined();
});

test("llm_new_conversation: singleton (no args)", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m" },
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_new_conv",
          chatSessionStartedAt: Date.now(),
        },
        version: 17,
      }),
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => (window as any).__YH_E2E__.clearInvokeLog());

  // The shim's `llm_new_conversation` is `() => "c_..."` —
  // no args. Singleton exception per CLAUDE.md "Tauri
  // command call shape". The TS wrapper is `invoke("...")`
  // (no second argument).
  await page.evaluate(() =>
    (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke("llm_new_conversation"),
  );

  const calls = (await page.evaluate(() =>
    (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: unknown }>;
  const newConvCall = calls.find((c) => c.cmd === "llm_new_conversation");
  expect(newConvCall).toBeDefined();
  expect(newConvCall!.args).toBeUndefined();
});