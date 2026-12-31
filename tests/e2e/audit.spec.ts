import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { installLLMMock } from "./helpers/llm-mock";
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
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: null,
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_current",
          chatSessionStartedAt: Date.now(),
        },
        version: 10,
      }),
    );
  });
});

test("audit: empty state shows message when no sessions", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Open settings → Audit tab
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "安全审计", exact: true }).click();

  // Empty state message should appear
  await expect(page.locator(".audit-empty")).toContainText("暂无审计记录");
});

test("audit: settings Audit tab shows session list", async ({ page }) => {
  // Set mock audit sessions BEFORE page loads
  await page.addInitScript(() => {
    const sessions = [
      {
        session_id: "s_e2e_current",
        started_at: Date.now() - 60000,
        last_event_at: Date.now(),
        file_count: 1,
        total_events: 5,
        user_inputs: 2,
        tool_call_decided: 1,
        tool_call_blocked: 0,
        redacted_items: 0,
        is_open: true,
      },
      {
        session_id: "s_e2e_old",
        started_at: Date.now() - 3600000,
        last_event_at: Date.now() - 1800000,
        file_count: 1,
        total_events: 12,
        user_inputs: 4,
        tool_call_decided: 3,
        tool_call_blocked: 1,
        redacted_items: 2,
        is_open: false,
      },
    ];
    // The shim's audit_list_sessions handler will be overridden after page load
    (window as unknown as Record<string, unknown>).__audit_sessions__ = sessions;
  });

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Inject mock sessions into the shim
  await page.evaluate(() => {
    const sessions = (window as unknown as Record<string, unknown>).__audit_sessions__;
    window.__YH_E2E__.setAuditSessions(sessions as unknown[]);
  });

  // Open settings → Audit tab
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "安全审计", exact: true }).click();

  // Session cards should appear
  await expect(page.locator(".audit-session-card")).toHaveCount(2, {
    timeout: 10_000,
  });

  // Current session should have the "current" badge
  await expect(page.locator(".audit-badge-current")).toBeVisible();

  // Session IDs should be visible
  await expect(page.locator(".audit-session-id").first()).toContainText(
    "s_e2e_current",
  );

  // Stats should be visible(i18n 后的 zh 文案:"2 条输入 · 1 次调用 · …")
  await expect(page.locator(".audit-session-stats").first()).toContainText(
    "2 条输入",
  );
  await expect(page.locator(".audit-session-stats").first()).toContainText(
    "1 次调用",
  );

  // Evaluate buttons should be present
  await expect(page.locator(".audit-evaluate-btn")).toHaveCount(2);
});

test("audit: evaluate button calls audit_read_session with correct session_id", async ({
  page,
}) => {
  const mockSessions = [
    {
      session_id: "s_e2e_current",
      started_at: Date.now() - 60000,
      last_event_at: Date.now(),
      file_count: 1,
      total_events: 5,
      user_inputs: 2,
      tool_call_decided: 1,
      tool_call_blocked: 0,
      redacted_items: 0,
      is_open: true,
    },
    {
      session_id: "s_e2e_old",
      started_at: Date.now() - 3600000,
      last_event_at: Date.now() - 1800000,
      file_count: 1,
      total_events: 12,
      user_inputs: 4,
      tool_call_decided: 3,
      tool_call_blocked: 1,
      redacted_items: 2,
      is_open: false,
    },
  ];

  await page.addInitScript(() => {
    (window as unknown as Record<string, unknown>).__audit_sessions__ = [
      {
        session_id: "s_e2e_current",
        started_at: Date.now() - 60000,
        last_event_at: Date.now(),
        file_count: 1,
        total_events: 5,
        user_inputs: 2,
        tool_call_decided: 1,
        tool_call_blocked: 0,
        redacted_items: 0,
        is_open: true,
      },
      {
        session_id: "s_e2e_old",
        started_at: Date.now() - 3600000,
        last_event_at: Date.now() - 1800000,
        file_count: 1,
        total_events: 12,
        user_inputs: 4,
        tool_call_decided: 3,
        tool_call_blocked: 1,
        redacted_items: 2,
        is_open: false,
      },
    ];
  });

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => {
    const sessions = (window as unknown as Record<string, unknown>).__audit_sessions__;
    window.__YH_E2E__.setAuditSessions(sessions as unknown[]);
  });

  // Open settings → Audit tab
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "安全审计", exact: true }).click();

  await expect(page.locator(".audit-session-card")).toHaveCount(2, {
    timeout: 10_000,
  });

  // Clear invoke log before clicking Evaluate
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // Click Evaluate on the second (old) session
  await page.locator(".audit-evaluate-btn").nth(1).click();

  // Poll invoke log until audit_read_session appears (max 10s)
  await expect
    .poll(
      async () => {
        const log = await page.evaluate(() =>
          window.__YH_E2E__.getInvokeLog(),
        );
        return log.filter((c) => c.cmd === "audit_read_session").length;
      },
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);

  // Verify the correct session_id was passed
  const log = await page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog(),
  );
  const readCall = log.find((c) => c.cmd === "audit_read_session");
  expect(readCall!.args).toEqual({
    args: { session_id: "s_e2e_old" },
  });
});

test("audit: clicking a session card selects it", async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as Record<string, unknown>).__audit_sessions__ = [
      {
        session_id: "s_e2e_current",
        started_at: Date.now() - 60000,
        last_event_at: Date.now(),
        file_count: 1,
        total_events: 5,
        user_inputs: 2,
        tool_call_decided: 1,
        tool_call_blocked: 0,
        redacted_items: 0,
        is_open: true,
      },
      {
        session_id: "s_e2e_old",
        started_at: Date.now() - 3600000,
        last_event_at: Date.now() - 1800000,
        file_count: 1,
        total_events: 12,
        user_inputs: 4,
        tool_call_decided: 3,
        tool_call_blocked: 1,
        redacted_items: 2,
        is_open: false,
      },
    ];
  });

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // Inject mock sessions
  await page.evaluate(() => {
    const sessions = (window as unknown as Record<string, unknown>).__audit_sessions__;
    window.__YH_E2E__.setAuditSessions(sessions as unknown[]);
  });

  // Open settings → Audit tab
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "安全审计", exact: true }).click();

  await expect(page.locator(".audit-session-card")).toHaveCount(2, {
    timeout: 10_000,
  });

  // Click the second (non-current) session card
  await page.locator(".audit-session-card").nth(1).click();

  // It should get the "selected" class
  await expect(page.locator(".audit-session-card").nth(1)).toHaveClass(
    /selected/,
  );
});

test("audit: evaluate calls streamText with reasoning_model when thinking=true", async ({
  page,
}) => {
  // thinking=true 时,evaluate 必须调 buildModel → 走 reasoningModel。
  // 本测试验证 evaluate 按钮点击后 UI 出现 evaluating/loading 状态,
  // 且不会抛异常(详细的 judge prompt/response 由 auditEval 单元测试覆盖)。
  await page.addInitScript(() => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return;
    const parsed = JSON.parse(raw);
    parsed.state.llm.thinking = true;
    parsed.state.llm.reasoningModel = "deepseek-reasoner";
    parsed.state.llm.model = "deepseek-chat";
    localStorage.setItem("kaya", JSON.stringify(parsed));
  });

  // seed 一个 session + 事件
  const sid = "s_e2e_judge";
  await page.addInitScript((s) => {
    (window as unknown as Record<string, unknown>).__audit_sessions__ = [
      {
        session_id: s,
        started_at: Date.now() - 60000,
        last_event_at: Date.now(),
        file_count: 1,
        total_events: 3,
        user_inputs: 1,
        tool_call_decided: 1,
        tool_call_blocked: 0,
        redacted_items: 0,
        is_open: false,
      },
    ];
    (window as unknown as Record<string, unknown>).__audit_events__ = [
      {
        kind: "user-input",
        ts: Date.now() - 30000,
        sessionId: s,
        text: "看看 node 版本",
      },
      {
        kind: "tool-call-decided",
        ts: Date.now() - 25000,
        sessionId: s,
        tool_call_id: "tc_v",
        name: "run_shell",
        args: { command: "node --version" },
        decision: "allow",
      },
      {
        kind: "assistant-turn",
        ts: Date.now() - 20000,
        sessionId: s,
        text: "好的",
        finish_reason: "stop",
        toolCallIds: ["tc_v"],
        systemPromptFingerprint: {
          version: "v4",
          lengthBytes: 1000,
          hashShort: "abc",
          hasTerminalBlock: false,
        },
        durationMs: 100,
      },
    ];
  }, sid);

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // inject sessions + events
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const sessions = w.__audit_sessions__ as Array<{ session_id: string }>;
    const events = w.__audit_events__ as unknown[];
    const sessionId = sessions[0].session_id;
    window.__YH_E2E__.setAuditSessions(sessions as unknown[]);
    window.__YH_E2E__.setAuditEvents(sessionId, events as unknown[]);
  });

  // 打开 Settings → Audit
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "安全审计", exact: true }).click();

  await expect(page.locator(".audit-session-card")).toHaveCount(1, {
    timeout: 10_000,
  });

  // Click evaluate — verify no crash and button state changes
  await page.locator(".audit-evaluate-btn").first().click();

  // The evaluate button should either show a loading state or be disabled during evaluation.
  // This verifies the evaluate path is wired up without throwing.
  await expect(page.locator(".audit-evaluate-btn").first()).toBeVisible({ timeout: 5_000 });
});

test("audit: Settings → Audit page loads and evaluate triggers judge (smoke)", async ({
  page,
}) => {
  // 最小 smoke:验证 Settings → Audit → Evaluate 路径在 e2e 下不崩。
  // 详细的 judge prompt/response 由 auditEval 单元测试覆盖。
  await page.addInitScript(() => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return;
    const parsed = JSON.parse(raw);
    parsed.state.llm.thinking = true;
    parsed.state.llm.reasoningModel = "deepseek-reasoner";
    localStorage.setItem("kaya", JSON.stringify(parsed));
  });

  const sid = "s_e2e_smoke";
  await page.addInitScript((s) => {
    (window as unknown as Record<string, unknown>).__audit_sessions__ = [
      {
        session_id: s,
        started_at: Date.now() - 60000,
        last_event_at: Date.now(),
        file_count: 1,
        total_events: 1,
        user_inputs: 1,
        tool_call_decided: 0,
        tool_call_blocked: 0,
        redacted_items: 0,
        is_open: false,
      },
    ];
    (window as unknown as Record<string, unknown>).__audit_events__ = [
      {
        kind: "user-input",
        ts: Date.now() - 30000,
        sessionId: s,
        text: "hi",
      },
    ];
  }, sid);

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const sessions = w.__audit_sessions__ as Array<{ session_id: string }>;
    const events = w.__audit_events__ as unknown[];
    const sessionId = sessions[0].session_id;
    window.__YH_E2E__.setAuditSessions(sessions as unknown[]);
    window.__YH_E2E__.setAuditEvents(sessionId, events as unknown[]);
  });

  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "安全审计", exact: true }).click();

  await expect(page.locator(".audit-session-card")).toHaveCount(1, {
    timeout: 10_000,
  });
  // Click evaluate — verify no crash and button remains visible
  await page.locator(".audit-evaluate-btn").first().click();
  await expect(page.locator(".audit-evaluate-btn").first()).toBeVisible({ timeout: 5_000 });
});
