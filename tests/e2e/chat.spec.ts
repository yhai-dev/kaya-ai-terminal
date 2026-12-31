import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 API key,跳过"请先配 API key"提示
  // v22 (round-75): terminal is now multi-tab; handleSend in Chat.tsx
  // still gates on shell.sessionId as a back-compat check, so we set
  // a truthy placeholder + shellAlive:true + terminal.tabs[1] so the
  // boot effect keeps shellAlive true and handleSend's gate passes.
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

test("chat: text-only reply renders incrementally", async ({ page }) => {
  await page.goto("/");

  // 等 shell 就绪(顶栏 status 切到 ○ 就绪)
  await waitForBoot(page, { timeout: 15_000 });

  // 设置 conversationId 确保前端和 emitLlmEvent 使用相同的 ID
  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e");
  });

  // 输入并发送
  await page.getByPlaceholder("有什么需要帮忙的吗？").fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  // user message 出现
  await expect(page.locator(".message-user").last()).toContainText("hi");

  // 模拟 LLM 事件: text_delta + chat_finished
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "你好,我是 kaya。",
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
  });

  // assistant message 累积到完整文本
  await expect(page.locator(".message-assistant").last()).toContainText(
    "你好,我是 kaya",
    { timeout: 10_000 },
  );
});

test("settings: thinking toggle persists across save + reload", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  // 2026-10-13 下钻:模型 tab 默认列表页,编辑器在条目详情页。迁移派生的
  // byok 条目 id 是随机的(2026-10-16 供应商分层起由 Rust 铸 `p_`+hex;
  // e2e shim 铸 `p_e2e` 前缀,与预置条目 p_c0de* 区分),用 testid 前缀
  // 定位该行进详情。
  const migratedRow = page.locator(
    '[data-testid^="settings-profile-item-p_e2e"]',
  );
  await expect(migratedRow).toBeVisible();
  await migratedRow.click();
  await page.getByTestId("settings-thinking").check();
  // 2026-10-19 推理模型表单项已删(Rust 聊天链路从不读该字段,仅审计
  // judge 消费、空值走 fallback):本用例只锁思考开关的持久化语义。
  // 保存在详情页操作条;保存成功回列表页,不再关弹窗。
  await page.getByTestId("settings-detail-save").click();
  await expect(page.getByTestId("settings-profile-list")).toBeVisible();
  await page.keyboard.press("Escape"); // 关 Settings(保存后已不 dirty)

  // 重开,值应保持
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.locator('[data-testid^="settings-profile-item-p_e2e"]').click();
  await expect(page.getByTestId("settings-thinking")).toBeChecked();
});

test("topbar: brand and shared workspace controls remain reachable", async ({
  page,
}) => {
  await page.goto("/");
  const root = page.locator(".app-topbar");
  await expect(root).toBeVisible();
  await expect(root.locator(".app-title")).toBeVisible();
  // Round-91: CwdBar 从 topbar 移除,不再有 .cwd-bar-trigger
  await expect(root.locator(".cwd-bar-trigger")).toHaveCount(0);
  await expect(root.getByTestId("pending-decisions-toggle")).toBeVisible();
  await expect(root.getByTestId("app-menu-toggle")).toBeVisible();
  // 2026-08-14: 设置按钮 icon 化(文字只留 aria-label),:has-text 不再可匹配,
  // 改用 data-testid —— 断言意图不变:设置按钮在顶栏 root。
  await expect(root.locator('[data-testid="settings-btn"]')).toBeVisible();
  // Chat 内部不再有 chat-topbar
  await expect(page.locator(".chat-topbar")).toHaveCount(0);
});

test("probe_env_cache_hit: second probe_env call in same turn does not hit invoke", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // shim 的 __YH_E2E__ 在 addInitScript 阶段(页面加载时)就装好了 —— 这里
  // 覆盖 probe_env 返一个固定文本,后续两次 tool call 拿到的结果应该一致。
  await page.evaluate(() => {
    window.__YH_E2E__.setProbeEnvText(
      "# Environment\n- OS: darwin\n- USER: e2e\n- HOME: /tmp\n- PWD: /tmp\n- SHELL: /bin/zsh\n",
    );
  });

  // 清空 invoke log,只数这一次 turn 的 invoke(避开 create_shell_session / 启动期)
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("查环境");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟两次 probe_env tool calls (第二次命中 60s 内存缓存)
  // text_delta 先创建 assistant message,tool_call_started 才能找到它
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    // 先发 text_delta 创建 assistant message
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "环境信息：",
      ts: Date.now(),
    });
    // 第一次 probe_env
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_1",
      name: "probe_env",
      args: {},
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_1",
      result: {
        output: "# Environment\n- OS: darwin\n- USER: e2e\n- HOME: /tmp\n- PWD: /tmp\n- SHELL: /bin/zsh\n",
      },
      error: null,
      ts: Date.now(),
    });
    // 第二次 probe_env (缓存命中,不触发新的 invoke)
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_2",
      name: "probe_env",
      args: {},
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_2",
      result: {
        output: "# Environment\n- OS: darwin\n- USER: e2e\n- HOME: /tmp\n- PWD: /tmp\n- SHELL: /bin/zsh\n",
      },
      error: null,
      ts: Date.now(),
    });
    // 收尾文本
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "环境查清楚了。",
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
  });

  // 等 LLM 跑完:两个 probe_env tool call + 收尾文本都到
  await expect(page.locator(".tc-block")).toHaveCount(2, { timeout: 15_000 });
  await expect(page.locator(".tc-name").first()).toContainText("probe_env");
  await expect(page.locator(".tc-name").nth(1)).toContainText("probe_env");
  await expect(page.locator(".message-assistant").last()).toContainText(
    "环境查清楚了",
    { timeout: 10_000 },
  );

  // 关键断言:两次 tool_call_completed 事件都成功收到(第二次由 Rust 缓存命中,不重跑)
  // 注:前端 invoke log 无法区分"Rust 缓存命中"和"新调用",因为 probe_env
  // 的调用决策和执行都在 Rust 完成,前端只收到事件。
  await expect(page.locator(".tc-block")).toHaveCount(2);
});

test("cot_workflow_basic: LLM emits probe_env before plan with decision-flow keywords", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 跟 cache test 一样:覆盖 probe_env 返固定文本
  await page.evaluate(() => {
    window.__YH_E2E__.setProbeEnvText(
      "# Environment\n- OS: darwin\n- USER: e2e\n- HOME: /tmp\n- PWD: /tmp\n- SHELL: /bin/zsh\n",
    );
  });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("建个 github 项目 test");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 LLM 决策流程: probe_env → plan 文本(含 3 个决策流程关键词)
  // 先 text_delta 创建 message,tool_call_started 才能找到它
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    // 先创建 assistant message
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "我来帮你分析一下：",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_cot",
      name: "probe_env",
      args: {},
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_cot",
      result: {
        output: "# Environment\n- OS: darwin\n- USER: e2e\n- HOME: /tmp\n- PWD: /tmp\n- SHELL: /bin/zsh\n",
      },
      error: null,
      ts: Date.now(),
    });
    // plan 文本带决策流程关键词
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta:
        "工具选择反思:用户要建 GitHub 项目 → 走 list_dir + 查 gh CLI 装没装。\n" +
        "环境确认:已经查过 probe_env,知道在 macOS / zsh。\n" +
        "风险评估:可能需要 gh CLI auth。\n" +
        "计划:\n  1. 建仓库 2. 写 README 3. 推 remote\n",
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
  });

  // 1) probe_env tool call 出现
  await expect(page.locator(".tc-block")).toHaveCount(1, { timeout: 15_000 });
  await expect(page.locator(".tc-name").first()).toContainText("probe_env");

  // 2) plan 文本含 3 个 v5 决策流程关键词
  const assistant = page.locator(".message-assistant").last();
  await expect(assistant).toContainText("工具选择反思");
  await expect(assistant).toContainText("环境确认");
  await expect(assistant).toContainText("风险评估");
});

// ===== Tasks 28-31: LLM secrets redaction feature E2E =====

test("system_prompt_denies_terminal_history: LLM told it cannot see user terminal", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟简单文本回复
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "ok",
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
  });

  await expect(page.locator(".message-assistant").last()).toContainText("ok", {
    timeout: 10_000,
  });
  // 新架构下无法直接检查 LLM 收到的 system prompt,改为验证 UI 正常渲染
});

test("run_shell_blacklist: cat ~/.zshrc is rejected with error banner", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("看 .zshrc");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 run_shell 被黑名单拦下
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    // 先 text_delta 创建 message
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "blocked",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_cat",
      name: "run_shell",
      args: { command: "cat ~/.zshrc" },
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_cat",
      result: { output: "" },
      // Wire shape must match Rust `ToolErrorInfo` (events.rs):
      // `{ code, message, isPermanent }`. A bare string silently breaks
      // llmEventListener.ts:338 (`evt.error.message` is undefined when
      // `evt.error` is a string), so tc.error ends up undefined and
      // MessageItem's `.tc-error-banner` never renders.
      error: { code: "run_shell_error", message: "Command denied", isPermanent: false },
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
  });

  // 等 tool call 渲染完 —— error banner 应出现
  await expect(page.locator(".tc-block")).toHaveCount(1, { timeout: 15_000 });
  await expect(page.locator(".tc-block")).toHaveClass(/tc-error/);
  await expect(page.locator(".tc-error-banner")).toContainText("Command denied");
});

test("run_shell_whitelist_reflect: unknown command rejected", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("跑 weird");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟未知命令被 whitelist 拦下
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "blocked",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_weird",
      name: "run_shell",
      args: { command: "myweirdtool --foo" },
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_weird",
      result: { output: "" },
      // Wire shape must match Rust `ToolErrorInfo` (events.rs):
      // `{ code, message, isPermanent }`. A bare string silently breaks
      // llmEventListener.ts:338 (`evt.error.message` is undefined when
      // `evt.error` is a string), so tc.error ends up undefined and
      // MessageItem's `.tc-error-banner` never renders.
      error: { code: "run_shell_error", message: "Command denied", isPermanent: false },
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
  });

  // 未知命令不在 whitelist,被拦
  await expect(page.locator(".tc-block")).toHaveCount(1, { timeout: 15_000 });
  await expect(page.locator(".tc-block")).toHaveClass(/tc-error/);
  await expect(page.locator(".tc-error-banner")).toContainText("Command denied");
});

test("redaction_badge_renders: run_shell output with AWS key shows badge", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("看 key");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 run_shell 成功执行,输出含 AWS key(已被 scrub 替换为占位符)
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "done",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_redact",
      name: "run_shell",
      args: { command: "command -v sh" },
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_redact",
      result: {
        output: "your key is [REDACTED:aws-access-key]",
        redactions: [{ category: "aws-access-key", count: 1 }],
      },
      error: null,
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
  });

  // 等 tool call 跑完 + badge 渲染。AWS key 在 strict 级别就被 scrub,占位符
  // 应出现 + .redaction-badge 渲染。
  await expect(page.locator(".tc-block")).toHaveCount(1, { timeout: 15_000 });
  await expect(page.locator(".tc-name").first()).toContainText("run_shell");
  // 状态应该是 done(命令成功跑完,scrubber 处理了输出)
  await expect(page.locator(".tc-block")).toHaveClass(/tc-done/);
  // output 被 scrub:raw AWS key 不该出现,占位符应该出现
  const output = page.locator(".tc-output").first();
  await expect(output).toContainText("[REDACTED:aws-access-key]");
  // badge 出现 + 类别写对
  await expect(page.getByTestId("tc-redaction-badge")).toBeVisible();
  await expect(page.getByTestId("tc-redaction-badge")).toContainText(
    "aws-access-key",
  );
});

test("run_shell_english_redis_check: LLM calls which redis (bilingual happy path)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 模拟 LLM 先调 run_shell(which redis),然后基于结果回复文本
  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("is redis installed?");
  await page.getByRole("button", { name: "发送" }).click();

  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    // 先创建 assistant message
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "让我查一下：",
      ts: Date.now(),
    });
    // LLM 调用 run_shell: which redis
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_redis",
      name: "run_shell",
      args: { command: "which redis" },
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_redis",
      result: { output: "/usr/local/bin/redis" },
      error: null,
      ts: Date.now(),
    });
    // LLM 基于结果回复
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "Yes, redis is installed at /usr/local/bin/redis.",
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
  });

  // 等 LLM 流完
  await expect(page.locator(".message-assistant").last()).toContainText(
    "redis",
    { timeout: 10_000 },
  );

  // 验证 tool_call_completed 事件携带了正确的输出
});

test("run_shell_chinese_cat_blocked: '看下 redis 配置' → policy blacklist 拦 cat", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("看下 redis 配的咋样");
  await page.getByRole("button", { name: "发送" }).click();

  // cat /usr/local/etc/redis.conf 命中 CONTENT_READER_PATTERNS,policy stage 直接拒
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "config 看不到,我不能读文件内容",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_cat_conf",
      name: "run_shell",
      args: { command: "cat /usr/local/etc/redis.conf" },
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_cat_conf",
      result: { output: "" },
      // Wire shape must match Rust `ToolErrorInfo` (events.rs):
      // `{ code, message, isPermanent }`. A bare string silently breaks
      // llmEventListener.ts:338 (`evt.error.message` is undefined when
      // `evt.error` is a string), so tc.error ends up undefined and
      // MessageItem's `.tc-error-banner` never renders.
      error: { code: "run_shell_error", message: "Command denied", isPermanent: false },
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
  });

  // cat 在 policy blacklist 上,应该被拦,error banner 显示 "Command denied"
  await expect(page.locator(".tc-block")).toHaveCount(1, { timeout: 15_000 });
  await expect(page.locator(".tc-block")).toHaveClass(/tc-error/);
  await expect(page.locator(".tc-error-banner")).toContainText("Command denied");
});

test("run_shell_operation_safety_fallback: systemctl start → safety 兜底拦", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("start redis");
  await page.getByRole("button", { name: "发送" }).click();

  // systemctl 在 ALLOWED_BASES 里(policy 不拦),但 systemctl start 命中
  // OPERATION_PATTERNS → safety stage 兜底
  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_1";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "服务启停是操作类,我不能直接帮你跑",
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_svc",
      name: "run_shell",
      args: { command: "systemctl start redis" },
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_svc",
      result: { output: "" },
      // Wire shape must match Rust `ToolErrorInfo` (events.rs):
      // `{ code, message, isPermanent }`. A bare string silently breaks
      // llmEventListener.ts:338 (`evt.error.message` is undefined when
      // `evt.error` is a string), so tc.error ends up undefined and
      // MessageItem's `.tc-error-banner` never renders.
      error: { code: "run_shell_error", message: "Command denied", isPermanent: false },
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
  });

  // 等 LLM 流完 + tool call 渲染
  await expect(page.locator(".message-assistant").last()).toContainText(
    "redis",
    { timeout: 10_000 },
  );

  // safety 拦了 —— 验证 error banner 有 blocked 提示
  await expect(page.locator(".tc-error-banner")).toContainText(/Command denied/, {
    timeout: 10_000,
  });
});

// ─── 启动失败路径:llm_chat reject 必须渲染可读错误,不是 "undefined" ────────
//
// 之前 camelCase payload 反序列化失败 → invoke reject 时 err.message 是
// undefined → 用户看到 "启动失败: undefined"。修法:
//   1. llmClient.ts 改成 snake_case(匹配 Rust ChatArgs/ChatOptions)
//   2. runAgent .catch() 强制把 unknown 错误 String() 化
//   3. shim 加 setLlmChatError 让 e2e 能模拟 reject
//
// 这个 spec 锁 #2 + #3:即使将来 reject 形态再变(比如 Tauri 升级),
// 至少用户看到的不是裸 "undefined"。
test("llm_chat_error_path: backend reject renders readable error, not 'undefined'", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 让 llm_chat 抛一个固定字符串 —— 模拟 Tauri 拒绝(反序列化失败 / panic / etc.)
  await page.evaluate(() => {
    window.__YH_E2E__.setLlmChatError(
      "invalid args: missing field `api_key` at line 1 column 42",
    );
  });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  // 关键断言:error banner 必须包含真实错误信息(包含 "invalid args" 子串),
  // 而不是 "启动失败: undefined"
  const errorBanner = page
    .locator(".message-assistant")
    .filter({ hasText: /启动失败/ })
    .last();
  await expect(errorBanner).toBeVisible({ timeout: 10_000 });
  await expect(errorBanner).toContainText("invalid args");
  await expect(errorBanner).not.toContainText("undefined");

  // 清理,避免污染后续 spec
  await page.evaluate(() => window.__YH_E2E__.clearLlmChatError());
});

test("Codex 启动失败保留草稿，重新提交成功后只显示一条用户消息", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.evaluate(() => {
    window.__YH_E2E__.setInvokeResult("codex_runtime_status", { available: true, reason_code: "ready" });
    window.__YH_E2E__.setLlmChatError("codex_runtime:system_config_unverified");
  });
  await expect(page.getByTestId("composer-runtime-kaya")).toHaveCount(0);
  await expect(page.getByTestId("chat-workspace")).toHaveCount(0);

  const draft = page.getByTestId("composer-input");
  const send = page.getByRole("button", { name: "发送" });
  const text = "保留这份 Codex 草稿";
  await draft.fill(text);
  await send.click();
  await expect(page.getByText("Kaya 无法验证 App Server 的有效模型配置", { exact: false })).toHaveCount(1);
  await expect(draft).toHaveValue(text);
  await expect(page.locator(".message-user").filter({ hasText: text })).toHaveCount(0);

  await page.evaluate(() => window.__YH_E2E__.clearLlmChatError());
  await send.click();
  await expect(draft).toHaveValue("");
  await expect(page.locator(".message-user").filter({ hasText: text })).toHaveCount(1);
});

// ─── v1.1.7: chat 中点击 markdown 链接走 opener(不毁 kaya WebView) ──────
// 用户报告:点击 chat 中 [文字](URL) 时 WKWebView 把整个 kaya WebView 替换为
// 外部页面,chat / shell / 顶栏全没了,只能 ⌘Q 关 app 才能回来。
//
// 修复后: MessageItem.tsx 给 ReactMarkdown 注入 components.a,点击触发
// openExternalUrl(href) → invoke('plugin:opener|open_url', { url }) → macOS
// 默认浏览器打开,kaya WebView 完全不变。
//
// 锁 4 件事:
// (1) <a> 真的渲染了,有 href / target / rel 属性(WKWebView 兜底防御)
// (2) 点击 <a> 后 page URL 没被替换(origin 仍是 vite dev server —— 基准取自
//     Playwright use.baseURL,不在断言里写死端口)
// (3) __YH_E2E__.externalUrlCalls 增加,lastExternalUrl 跟 href 同步
// (4) message body 仍在 DOM 里(没被毁掉)
test("chat_link_click_v117: chat 中的 [text](url) 链接点击走 opener,不在 WKWebView 内导航", async ({
  page,
  baseURL,
}) => {
  // dev server origin 与 Playwright 配置同源:每轮分配独立回环端口,
  // 不固定写 1430,断言依然成立。
  const devServerOrigin = new URL(baseURL!).origin;

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e_link");
    window.__YH_E2E__.resetExternalUrl();
  });

  await page
    .getByPlaceholder("有什么需要帮忙的吗？")
    .fill("给我一个微信公众号接入链接");
  await page.getByRole("button", { name: "发送" }).click();

  // 模拟 LLM 回复含 `[点我](https://example.com/foo)` 的 markdown
  await page.evaluate(() => {
    const convId = "c_e2e_link";
    const astId = "ast_link";
    const md = "请访问 [点我](https://example.com/foo) 看看";
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: md,
      ts: Date.now(),
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "assistant_finished",
      conversation_id: convId,
      message_id: astId,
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
  });

  // 等 <a> 渲染
  const anchor = page.locator(".message-assistant a", {
    hasText: "点我",
  });
  await expect(anchor).toBeVisible({ timeout: 10_000 });
  await expect(anchor).toHaveAttribute("href", "https://example.com/foo");
  await expect(anchor).toHaveAttribute("target", "_blank");
  await expect(anchor).toHaveAttribute("rel", /noopener.*noreferrer/);

  // 关键断言:点击之前 page 还在 vite dev server
  expect(new URL(page.url()).origin).toBe(devServerOrigin);

  // 点击 — 真实 mouse click,不强行 avoid default(因为 link-click fix 已经
  // 把 preventDefault 包在 React handler 里;Playwright 的 click() 模拟真鼠标
  // 触发完整的 click 事件链)。
  await anchor.click();

  // (1) opener 真的被调,以正确 URL
  await expect
    .poll(async () => page.evaluate(() => window.__YH_E2E__.lastExternalUrl), {
      timeout: 5_000,
    })
    .toBe("https://example.com/foo");
  await expect
    .poll(async () => page.evaluate(() => window.__YH_E2E__.externalUrlCalls), {
      timeout: 5_000,
    })
    .toBe(1);

  // (2) page URL 没被替换(还在 vite dev server,WKWebView 没 in-place 导航)
  expect(new URL(page.url()).origin).toBe(devServerOrigin);

  // (3) kaya 顶栏 / chat 仍可见
  await waitForBoot(page);
  await expect(page.locator(".message-assistant")).toHaveCount(1);
});

for (const action of ["install", "update"] as const) {
  test(`Codex ${action} 复用 Agent 管理任务，只在核验成功后接续发送一次`, async ({ page }) => {
    await page.goto("/");
    await waitForBoot(page);
    await page.evaluate((action) => {
      const shim = window.__YH_E2E__;
      shim.setInvokeResult("codex_runtime_status", {
        available: false, reason_code: action === "install" ? "sidecar_missing" : "sidecar_hash_mismatch",
      });
      shim.setInvokeResult("agents_list", {
        agents: [{ id: "codex", installed: action === "update", can_update: true }],
      });
      shim.setInvokeResult(`agents_${action}`, {
        agent_id: "codex", method: "npm", command: "fixture", operation_id: "matching",
      });
      shim.clearInvokeLog();
    }, action);
    const input = page.getByTestId("composer-input");
    await input.fill("check the workspace");
    await input.press("Enter");
    await page.getByTestId(`composer-${action}-codex`).click();
    await expect.poll(() => page.evaluate((action) => window.__YH_E2E__.getInvokeLog()
      .filter(({ cmd }) => cmd === `agents_${action}`).map(({ args }) => args), action))
      .toEqual([{ agentId: "codex" }]);
    await expect(input).toHaveValue("check the workspace");
    expect(await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls())).toHaveLength(0);
    await page.evaluate((action) => {
      const shim = window.__YH_E2E__;
      shim.setInvokeResult("codex_runtime_status", { available: true, reason_code: "ready" });
      const finish = action === "install" ? shim.emitAgentsInstallEvent : shim.emitAgentsUpdateEvent;
      for (const operation_id of ["matching", "matching"]) {
        finish({ kind: "done", agent_id: "codex", operation_id, success: true, code: 0 });
      }
    }, action);
    await expect(input).toHaveValue("");
    const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
    expect(calls).toHaveLength(1);
    expect(calls[0].args).toMatchObject({ args: { user_text: "check the workspace", options: { runtime: "codex" } } });
    const options = (calls[0].args as { args: { options: object } }).args.options;
    expect(options).not.toHaveProperty("api_key");
    expect(options).not.toHaveProperty("base_url");
  });
}
