// E2E coverage for the user-input guard pipeline (scrub + truncate).
// See docs/superpowers/specs/2026-06-18-user-input-truncation-and-scrub-design.md §5.3
//
// What we assert:
//   1. A 33 KB input yields a user message ≤32 KiB + a system "已截断" notice
//   2. A bearer-token input yields a user message with [REDACTED:...] AND a [已脱敏]
//      badge, and the raw token never reaches the DOM
//   3. The llm_chat invoke receives the SCRUBBED + TRUNCATED text (no raw token)

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // Pre-set API key so the chat doesn't bounce off the "configure API key" gate.
  // v22 (round-75): handleSend gates on shell.sessionId (back-compat).
  // We set a truthy placeholder + shellAlive:true + terminal.tabs[1] so
  // the boot effect keeps shellAlive true and handleSend's gate passes.
  // Tests assert scrub/truncate behavior on top of the seeded state —
  // they don't exercise the migration path itself.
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

async function waitForShellReady(page: import("@playwright/test").Page) {
  await waitForBoot(page, { timeout: 15_000 });
}

async function dismissLlmErrorIfAny(page: import("@playwright/test").Page) {
  // If the LLM shim throws, the assistant renders "启动失败: ..." — that's OK
  // for these specs, we don't care about the reply, just the user message + audit.
}

test.describe("user-input-guard", () => {
  test("truncates a 33KB input and shows the system notice", async ({ page }) => {
    test.setTimeout(90_000);
    await page.goto("/");
    await waitForShellReady(page);

    const big = "a".repeat(33_000);
    await page.getByPlaceholder("有什么需要帮忙的吗？").fill(big);
    // 33KB 受控输入与消息渲染在 4x CPU 限速下会长时间占住主线程;
    // 点击与整个用例不能共用默认 30s 预算,否则结果已生成仍会在断言前超时。
    await page.getByRole("button", { name: "发送" }).click({ timeout: 60_000 });

    // The user message's text should be exactly 32768 chars (32 KiB) of 'a's.
    const userMsg = page.locator(".message-user").last();
    await expect(userMsg).toBeVisible({ timeout: 5_000 });
    const userText = await userMsg.locator(".message-text").innerText();
    expect(userText.length).toBe(32768);

    // A system message containing "已截断" should appear.
    const sysMsg = page.locator(".message-system").last();
    await expect(sysMsg).toBeVisible({ timeout: 5_000 });
    await expect(sysMsg).toContainText("已截断");
  });

  test("redacts a bearer token and shows the badge", async ({ page }) => {
    await page.goto("/");
    await waitForShellReady(page);

    const secret = "my token: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature";
    await page.getByPlaceholder("有什么需要帮忙的吗？").fill(secret);
    await page.getByRole("button", { name: "发送" }).click();

    const userMsg = page.locator(".message-user").last();
    await expect(userMsg).toBeVisible({ timeout: 5_000 });

    // The user message contains the redaction marker.
    await expect(userMsg).toContainText("[REDACTED:");

    // The badge is visible and contains the "已脱敏" label.
    const badge = userMsg.locator('[data-testid="user-redaction-badge"]');
    await expect(badge).toBeVisible();
    await expect(badge).toContainText("已脱敏");

    // The raw token must NOT leak into the DOM anywhere.
    const html = await page.content();
    expect(html).not.toContain("eyJhbGciOiJIUzI1NiI");

    // Audit JSONL records the SCRUBBED text, not the raw input.
    // spec §5.3 explicitly requires this assertion.
    const audit = await page.evaluate(() => {
      const w = window as unknown as {
        __YH_E2E__: {
          getAuditEvents: () => Array<{
            sessionId: string;
            event: { kind: string; text?: string; redactions?: unknown };
          }>;
        };
      };
      return w.__YH_E2E__.getAuditEvents();
    });
    const ui = audit.find((e) => e.event.kind === "user-input");
    expect(ui).toBeDefined();
    expect(ui!.event.text).toBeDefined();
    expect(ui!.event.text).not.toContain("eyJhbGciOiJIUzI1NiI");
    expect(ui!.event.text).toContain("[REDACTED:");
  });

  test("llm_chat invoke receives scrubbed text (no raw token)", async ({ page }) => {
    await page.goto("/");
    await waitForShellReady(page);

    await page
      .getByPlaceholder("有什么需要帮忙的吗？")
      .fill("my key is AKIAIOSFODNN7EXAMPLE");
    await page.getByRole("button", { name: "发送" }).click();

    // Wait for the user message to render so llm_chat has been invoked.
    await expect(page.locator(".message-user").last()).toBeVisible({ timeout: 5_000 });

    const llmCall = await page.evaluate(() => {
      const log = (
        window as unknown as {
          __YH_E2E__: {
            getInvokeLog: () => Array<{
              cmd: string;
              args: { args?: { user_text?: string } };
            }>;
          };
        }
      ).__YH_E2E__.getInvokeLog();
      return log.find((c) => c.cmd === "llm_chat");
    });

    expect(llmCall).toBeDefined();
    const userText = llmCall!.args.args?.user_text;
    expect(userText).toBeDefined();
    expect(userText).not.toContain("AKIAIOSFODNN7EXAMPLE");
    expect(userText).toContain("[REDACTED:aws-access-key]");
  });
});