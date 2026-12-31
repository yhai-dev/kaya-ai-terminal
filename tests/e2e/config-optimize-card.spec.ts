// 通用 Agent 配置优化建议卡 e2e(2026-10-21):
// LLM 提案事件(Rust 校验器已过滤)→ 建议卡渲染(分级徽标 / 值级 diff /
// 手动指引分组)→ 逐条勾选 → 「应用所选」→ 验证报告卡(✓ n/m)。
//
// 本 spec 只驱动真实前端代码:Rust 侧的命令契约由 tauri-shim 模拟
// (agent_config_optimize_grant / agent_config_apply_proposal /
// agent_config_optimize_rollback),建议卡与报告卡的渲染、勾选、状态
// 翻转全部走生产代码路径。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const PROPOSAL = {
  kind: "agent_config_optimize_proposed" as const,
  conversation_id: "c_e2e",
  proposal_id: "p_e2e0001",
  agent_id: "kimi-code",
  path: "/Users/test/.kimi-code/config.toml",
  ts: 1,
  items: [
    {
      key_path: "thinking.effort",
      current: null,
      proposed: "high",
      grade: "doc",
      reason: "该模型支持 high 思考档位",
      source_kind: "doc",
      source_ref: "docs/agents/kimi-code/config-files.md#thinking",
      group: "actionable",
    },
    {
      key_path: "loop_control.reserved_context_size",
      current: 50000,
      proposed: 80000,
      grade: "doc",
      reason: "压缩阈值没有足够依据修改",
      source_kind: "doc",
      source_ref: "docs/agents/kimi-code/config-files.md",
      group: "rejected",
      reject_reason: "read_only_threshold",
    },
    {
      key_path: "hooks",
      current: null,
      proposed: [],
      grade: "kaya",
      reason: "内置项",
      source_kind: "kaya_default",
      source_ref: "hooks",
      group: "manual",
      reject_reason: "denied_key",
    },
  ],
};

test("配置优化建议卡:渲染 diff → 勾选 → 应用 → 验证报告", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, {
    llm: {
      provider: "openai-compatible",
      baseUrl: "https://api.deepseek.com/v1",
      apiKey: "sk-test",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { sessionId: "e2e-session", shell: "/bin/zsh", cwd: "~/.kaya" },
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
    messages: [],
  });
  await page.goto("/");
  await waitForBoot(page);

  // LLM 提案事件 → 建议卡。
  await page.evaluate((evt) => {
    window.__YH_E2E__.emitLlmEvent(evt);
  }, PROPOSAL);

  const card = page.getByTestId("config-optimize-card");
  await expect(card).toBeVisible();
  // 可写建议显示值和出处；只读阈值不提供勾选或手动更改入口。
  await expect(card.getByTestId("config-optimize-actionable")).toContainText("thinking.effort");
  await expect(card.getByTestId("config-optimize-actionable")).toContainText("high");
  await expect(card).toContainText("docs/agents/kimi-code/config-files.md#thinking");
  await card.getByTestId("config-optimize-rejected-toggle").click();
  await expect(card.getByTestId("config-optimize-rejected")).toContainText("loop_control.reserved_context_size");
  await expect(card.getByTestId("config-optimize-rejected")).toContainText("保留现有设置");
  await expect(card.getByTestId("config-optimize-check-loop_control.reserved_context_size")).toHaveCount(0);
  await expect(page.getByTestId("config-optimize-manual")).toContainText("hooks");

  // 默认不勾选 → 应用按钮禁用。
  const applyBtn = page.getByTestId("config-optimize-apply");
  await expect(applyBtn).toBeDisabled();

  // 勾选后点应用 → 验证报告卡。
  await page
    .getByTestId("config-optimize-check-thinking.effort")
    .check();
  await expect(applyBtn).toBeEnabled();
  await applyBtn.click();
  await expect.poll(() => page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter((entry) => entry.cmd === "agent_config_optimize_grant")
    .map((entry) => entry.args))).toEqual([
    { args: { proposal_id: "p_e2e0001", keys: ["thinking.effort"] } },
  ]);

  const report = page.getByTestId("config-optimize-report");
  await expect(report).toBeVisible();
  await expect(report).toContainText("1/1");
  // 撤销按钮在位(写前备份在场)→ 点它 → 卡片翻「已撤销」。
  const undo = page.getByTestId("config-optimize-undo");
  await expect(undo).toBeVisible();
  await undo.click();
  await expect(page.getByTestId("config-optimize-report")).toHaveAttribute(
    "data-status",
    "undone",
  );
});

test("配置优化:状态栏确认事件(Phase 2)把卡片翻成已生效", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, {
    llm: {
      provider: "openai-compatible",
      baseUrl: "https://api.deepseek.com/v1",
      apiKey: "sk-test",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { sessionId: "e2e-session", shell: "/bin/zsh", cwd: "~/.kaya" },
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
    messages: [],
  });
  await page.goto("/");
  await waitForBoot(page);

  await page.evaluate((evt) => {
    window.__YH_E2E__.emitLlmEvent(evt);
  }, PROPOSAL);
  await expect(page.getByTestId("config-optimize-card")).toBeVisible();

  // 先应用(卡片翻报告态),再由状态栏解析确认。
  await page
    .getByTestId("config-optimize-check-thinking.effort")
    .check();
  await page.getByTestId("config-optimize-apply").click();
  await expect(page.getByTestId("config-optimize-report")).toBeVisible();

  // 状态栏解析命中待生效确认 → 卡片翻「已生效」。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "agent_config_optimize_confirmed",
      conversation_id: "c_e2e",
      proposal_id: "p_e2e0001",
      agent_id: "kimi-code",
      dimensions: ["thinking"],
      ts: 2,
    });
  });
  await expect(page.getByTestId("config-optimize-confirmed")).toBeVisible();
});

// 2026-10-22(配置优化内联进设置页):设置页「分析配置」按钮发起的
// inline 回合 —— 进展与建议卡都在「配置优化」卡内呈现,回合消息与
// 建议卡不进 Chat 消息流;聊天入口(直接 emit 提案,无 inline 登记)
// 不受影响(上面两个用例)。
test("设置页入口:分析 → 建议 → 应用 → 报告全程在「配置优化」卡内,不进 Chat 消息流", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedStore(page, {
    llm: {
      provider: "openai-compatible",
      baseUrl: "https://api.deepseek.com/v1",
      apiKey: "sk-test",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { sessionId: "e2e-session", shell: "/bin/zsh", cwd: "~/.kaya" },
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
    messages: [],
  });
  await page.goto("/");
  await waitForBoot(page);

  // 设置 → 编程 Agent → Kimi Code；保留分析入口，不显示空的内置组。
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-kimi-code").click();
  await page.getByTestId("agent-detail-advanced").locator("summary").click();
  await expect(page.getByTestId("config-optimize-panel-apply-kimi-code")).toHaveCount(0);
  await expect(page.getByTestId("agent-tune-kimi-code")).toHaveCount(0);
  await expect(
    page.getByTestId("agent-config-optimize-analyze-kimi-code"),
  ).toBeVisible();

  // 点「分析配置」→ inline 回合发出(llm_chat 被调),卡内进分析中相位。
  await page.getByTestId("agent-config-optimize-analyze-kimi-code").click();
  await expect(
    page.getByTestId("agent-config-optimize-analyzing-kimi-code"),
  ).toBeVisible();
  await expect
    .poll(async () =>
      page.evaluate(() =>
        window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "llm_chat"),
      ),
    )
    .toBe(true);

  // 提案到达(提案事件豁免会话闸门)→ 卡内出建议卡,分析中提示消失。
  await page.evaluate((evt) => {
    window.__YH_E2E__.emitLlmEvent(evt);
  }, { ...PROPOSAL, proposal_id: "p_e2e_settings" });

  // 2026-10-25(PR #131 Task 4):提案身份由 mock 按 `llm_chat` 上行的身份
  // 透传 —— 本用例因此走生产同源的「事件自描述 inline 身份」路径(此前只能
  // 靠「该 agent 有在途 inline 尝试 + 会话一致」兜底,重载 / 窗口淘汰后失效)。
  const inlineIdentity = await page.evaluate(() => {
    const calls = window.__YH_E2E__.getLlmChatCalls();
    const last = calls[calls.length - 1] as {
      args?: {
        args?: { turn_id?: string; inline_optimize_attempt_id?: string };
      };
    };
    return {
      turnId: last?.args?.args?.turn_id ?? "",
      inlineAttemptId: last?.args?.args?.inline_optimize_attempt_id ?? "",
    };
  });
  expect(inlineIdentity.inlineAttemptId).toBeTruthy();
  const proposalWire = await page.evaluate(() =>
    window.__YH_E2E__
      .getEmittedLlmEvents()
      .filter((e) => e.kind === "agent_config_optimize_proposed"),
  );
  expect(proposalWire.length).toBe(1);
  expect(proposalWire[0].inline_optimize_attempt_id).toBe(
    inlineIdentity.inlineAttemptId,
  );
  expect(proposalWire[0].turn_id).toBe(inlineIdentity.turnId);
  expect(proposalWire[0].turn_origin).toBe("desktop");
  const inlineWrap = page.getByTestId("agent-config-optimize-card-kimi-code");
  await expect(
    inlineWrap.getByTestId("config-optimize-panel-card-kimi-code"),
  ).toBeVisible();
  await expect(
    page.getByTestId("agent-config-optimize-analyzing-kimi-code"),
  ).toHaveCount(0);

  // Chat 消息流里**没有**建议卡(整条流程不污染聊天)。
  await expect(
    page.locator(".chat-scroll").getByTestId("config-optimize-card"),
  ).toHaveCount(0);
  // 2026-10-22(review F7):设置页面板与 Chat 侧**不复用同一组
  // data-testid** —— Settings 是叠加在 App 上的弹窗,Chat 面板仍在 DOM
  // 里,同名 testid 会让 Playwright 严格模式命中多元素。设置页侧用
  // `config-optimize-panel-*` 前缀,Chat 侧保持 `config-optimize-*`。
  await expect(page.getByTestId("config-optimize-card")).toHaveCount(0);
  await expect(
    page.getByTestId("config-optimize-panel-card-kimi-code"),
  ).toHaveCount(1);

  // 卡内勾选 → 应用 → 报告卡同样内联。
  // 设置页面板 testid 形状:`config-optimize-panel-<what>-<agentId>`
  // (agentId 恒在末尾;勾选框的 what = `check-<keyPath>`)。
  await expect(inlineWrap.getByTestId("agent-tune-kimi-code")).toHaveCount(0);
  await expect(inlineWrap.getByTestId("config-optimize-panel-check-loop_control.reserved_context_size-kimi-code")).toHaveCount(0);
  await inlineWrap.getByTestId("config-optimize-panel-check-thinking.effort-kimi-code").check();
  await inlineWrap.getByTestId("config-optimize-panel-apply-kimi-code").click();
  await expect(
    inlineWrap.getByTestId("config-optimize-panel-report-kimi-code"),
  ).toBeVisible();
  await expect(
    inlineWrap.getByTestId("config-optimize-panel-report-kimi-code"),
  ).toContainText("1/1");
  // Chat 侧依然干净(含报告卡)。
  await expect(
    page.locator(".chat-scroll").getByTestId("config-optimize-report"),
  ).toHaveCount(0);
});
