// E2E: Agents Hub —— 设置页「编程 Agent」tab(顶栏 🤖 入口直落;
// 2026-10-12 设置页重设计 Task 2 起原独立 AgentsPanel 弹窗并入) + 后台安装
// (agents_install,不开 shell tab) + 终端 fallback + 模型网关卡
// (「经网关接入」开关 + 默认模型 select,2026-10-15 UI 收敛 §20.5;
// 新增 / 编辑 / 删除在 Settings 的模型列表) + TabStrip 启动菜单。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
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
            apiKey: "",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-v4-flash",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_agents",
          chatSessionStartedAt: Date.now(),
          messages: [],
        },
        version: 18,
      }),
    );
  });
});

async function openAgentsTab(page: import("@playwright/test").Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await expect(page.getByTestId("settings-nav-agents")).toBeVisible();
}

// shim 记录的 write_to_shell(含写入目标 tabId)。
async function shellWrites(
  page: import("@playwright/test").Page,
): Promise<Array<{ sessionId: string | null; tabId: string | null; data: string | null }>> {
  return page.evaluate(() => window.__YH_E2E__.getShellWrites());
}

async function tabCount(page: import("@playwright/test").Page): Promise<number> {
  return page.evaluate(() => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return 0;
    try {
      const parsed = JSON.parse(raw) as {
        state?: { terminal?: { tabs?: unknown[] } };
      };
      return parsed.state?.terminal?.tabs?.length ?? 0;
    } catch {
      return 0;
    }
  });
}

/** 持久化的当前**对话**模型 id(activeModelId;persist 是 debounced,配
 *  `expect.poll` 用)。 */
async function activeModelId(page: import("@playwright/test").Page): Promise<string> {
  return page.evaluate(() => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return "";
    try {
      const parsed = JSON.parse(raw) as { state?: { activeModelId?: string } };
      return parsed.state?.activeModelId ?? "";
    } catch {
      return "";
    }
  });
}

async function openAdvanced(page: Page) {
  const details = page.getByTestId("agent-detail-advanced");
  if (!(await details.evaluate((element) => (element as HTMLDetailsElement).open))) {
    await details.locator("summary").first().click();
  }
}

test("「编程 Agent」tab 渲染 catalog：已装显示版本徽标,未装显示安装按钮,无启动按钮", async ({ page }) => {
  await openAgentsTab(page);
  await expect(page.getByTestId("agent-version-claude-code")).toContainText("1.0.83");
  // 能力边界:面板不再有「启动」入口(启动是 TabStrip 的职责)
  await expect(page.getByTestId("agent-launch-claude-code")).toHaveCount(0);
  // 2026-10-13 下钻化:安装按钮在详情页(列表行只有状态点 + 徽标)。
  await page.getByTestId("agent-card-opencode").click();
  await expect(page.getByTestId("agent-install-opencode")).toBeVisible();
});

test("点安装 → 后台 agents_install,不开终端 tab、不写 PTY", async ({ page }) => {
  await openAgentsTab(page);
  // 先等 boot 建 tab 的 debounced persist 落盘再取基线 —— 种子
  // localStorage 无 terminal 字段,基线抢到 0 时第二次读取撞上
  // persist flush(1),并行满载下假失败(2026-09-05 全量 e2e flake)。
  await expect.poll(() => tabCount(page), { timeout: 10_000 }).toBeGreaterThan(0);
  const before = await tabCount(page);
  await page.getByTestId("agent-card-opencode").click(); // 2026-10-13 下钻化
  await expect(page.getByRole("checkbox", { name: "同时启用状态感知（实验性）" })).not.toBeChecked();
  await page.getByTestId("agent-install-opencode").click();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.some(
      (c) =>
        c.cmd === "agents_install" &&
        JSON.stringify(c.args).includes("opencode"),
    ),
  ).toBe(true);
  expect(log.find(c => c.cmd === "agents_install")?.args).not.toHaveProperty("enableObservation", true);
  // 后台安装语义:没有创建新 tab,也没有把命令写进任何 PTY。
  // poll 比对给 persist 一个 flush 窗口,防「真建了 tab 但尚未落盘」假通过。
  await expect.poll(() => tabCount(page), { timeout: 10_000 }).toBe(before);
  const writes = await shellWrites(page);
  expect(writes.some((w) => w.data?.includes("opencode.ai/install"))).toBe(false);
});

test("安装时的感知选择只随本次后台安装提交", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-opencode").click();
  await expect(page.getByTestId("agent-observation-opencode")).toContainText("当前使用终端识别");
  await page.getByRole("checkbox", { name: "同时启用状态感知（实验性）" }).check();
  await page.getByTestId("agent-install-opencode").click();
  await expect.poll(async () => page.evaluate(() => window.__YH_E2E__.getInvokeLog().find(c => c.cmd === "agents_install")?.args)).toEqual({ agentId: "opencode", enableObservation: true });
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.some(c => c.cmd === "agents_observation_enable")).toBe(false);
});

test("安装事件流：log 行显示在卡片状态行,done 后刷新并显示完成", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-opencode").click(); // 2026-10-13 下钻化
  await page.getByTestId("agent-install-opencode").click();
  // 模拟 Rust 侧 agents-install 事件(log → done success)
  await page.evaluate(() => {
    window.__YH_E2E__.emitAgentsInstallEvent({
      kind: "log",
      agent_id: "opencode",
      line: "added 1 package in 2s",
    });
  });
  await expect(page.getByTestId("agent-install-status-opencode")).toContainText(
    "added 1 package in 2s",
  );
  await page.evaluate(() => {
    window.__YH_E2E__.emitAgentsInstallEvent({
      kind: "done",
      agent_id: "opencode",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
  });
  await expect(page.getByTestId("agent-install-status-opencode")).toContainText("安装完成");
  // done 后自动刷新 agents_list(初始 1 次 + done 后 1 次)
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "agents_list").length).toBeGreaterThanOrEqual(2);
});

test("「在终端安装」fallback → 新 tab 写入安装命令(recommended = npm)", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-opencode").click(); // 2026-10-13 下钻化
  await page.getByTestId("agent-install-terminal-opencode").click();
  // 设置弹窗关闭(终端兜底后回终端),新 tab 创建后写入 initialCommand ——
  // recommended 方法是 npm
  await expect(page.getByTestId("settings-agents")).toHaveCount(0);
  await expect
    .poll(
      async () =>
        (await shellWrites(page)).some((w) => w.data?.includes("npm install -g opencode-ai")),
      { timeout: 10_000 },
    )
    .toBe(true);
  // fallback 动作落 app_log
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.some((c) => c.cmd === "app_log_append" && JSON.stringify(c.args).includes("install-terminal")),
  ).toBe(true);
});

test("模型网关卡:select 渲染当前绑定与协议族选项,未绑定开 ON → bind 只传选择", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click();
  // shim 预置 claude-code 绑定 p_c0de0001 的 deepseek-v4-flash(via=false 回填
  // 口径,boot 收敛后 Revoke)→ 「默认模型」select 选中
  // `p_c0de0001:deepseek-v4-flash`(v2 compound 值);claude-code 是 anthropic 族,
  // openai-only 的 p_c0de0003 不出现在选项里(协议族过滤,2026-10-15 UI 收敛
  // §20.5);两级 provider→model:optgroup 组标签 = 供应商名。
  const claudeSelect = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(claudeSelect).toBeVisible();
  await expect(claudeSelect).toHaveValue("p_c0de0001:deepseek-v4-flash");
  await expect(claudeSelect.locator("option")).toHaveCount(2);
  await expect(
    page.getByTestId("agent-gateway-model-group-claude-code-p_c0de0002"),
  ).toHaveAttribute("label", "Moonshot");
  await expect(
    claudeSelect.locator('option[value="p_c0de0002:kimi-k2-0905-preview"]'),
  ).toContainText("kimi-k2-0905-preview");
  await expect(
    page.getByTestId("agent-gateway-model-group-claude-code-p_c0de0003"),
  ).toHaveCount(0);
  // 存量绑定(via=false)→ 开关呈关。
  await expect(page.getByTestId("agent-gateway-toggle-claude-code")).not.toBeChecked();

  // 未绑定的 codex:开「经网关接入」= 按 select 选中项 bind(后端默认
  //  via=true)—— 前端只传选择(agentId + providerId + modelId),端点与
  //  key 由 Rust 解析。2026-11-21 Responses→Chat 默认绑定策略:初次预选
  //  **原生优先**(p_c0de0003 声明 wire=both = 唯一原生候选);
  //  此处仍显式 selectOption 对应条目,不依赖谁是第一个可用条目。
  //  (agents tab 仍是下钻式:先回列表再开另一张详情页;双栏常驻只是
  //  模型 tab 的形态。)
  await page.getByTestId("settings-detail-back").click();
  await page.getByTestId("agent-card-codex").click();
  const codexInstall = page.getByTestId("agent-install-location-codex");
  await expect(codexInstall).toContainText("npm · 启动路径");
  await expect(codexInstall.locator("code")).toHaveText("/usr/local/bin/codex");
  const codexSelect = page.getByTestId("agent-gateway-model-select-codex");
  await expect(codexSelect).toBeVisible();
  await expect(codexSelect).toHaveValue("p_c0de0003:gpt-4o-mini");
  await codexSelect.selectOption("p_c0de0003:gpt-4o-mini");
  const codexToggle = page.getByTestId("agent-gateway-toggle-codex");
  await expect(codexToggle).toBeEnabled();
  await codexToggle.click();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const bind = log.find((c) => c.cmd === "agents_model_bind");
  expect(bind).toBeTruthy();
  expect(JSON.stringify(bind?.args)).toContain('"agentId":"codex"');
  expect(JSON.stringify(bind?.args)).toContain('"providerId":"p_c0de0003"');
  expect(JSON.stringify(bind?.args)).toContain('"modelId":"gpt-4o-mini"');
  // 前端不再传端点与 key —— 这是「唯一写入点」的关键
  expect(JSON.stringify(bind?.args)).not.toContain("base_url");
  expect(JSON.stringify(bind?.args)).not.toContain("sk-e2e-3");
  // 已绑定 → 开 ON 走 set_via_gateway;未绑定 → bind。本路径不调前者。
  expect(log.some((c) => c.cmd === "agents_model_set_via_gateway")).toBe(false);
  // 收敛结果(2026-10-14 严格边界):新绑定默认 via=true,网关未启用 →
  // Revoke —— kaya 不落 agent 配置(库模型真实 base_url/key 永不落
  // 配置),绑定与「经网关接入」意图保留,网关启用后自愈成网关形态。
  // bind 后弹「现在启用网关?」确认:取消,保持未接入待启用。
  await page.getByTestId("confirm-dialog-cancel").click();
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("codex"));
  expect(cfg?.entry_id).toBe("p_c0de0003");
  expect(cfg?.via_gateway).toBe(true);
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.has_api_key).toBe(false);
});

// 2026-10-28:禁选原因必须**精确** —— Provider 的 anthropic 端点存在且
// 启用,但模型显式声明的 protocols 只含 chat 时,报「没有 Anthropic 端点」
// 会把用户引到错误的行动路径(端点明明在,缺的是模型的协议归属)。
test("模型网关卡:端点可用但模型协议不覆盖 → 报「模型协议归属不包含」而非「没有端点」", async ({
  page,
}) => {
  await page.addInitScript(() => {
    window.__YH_E2E__.setModelLibrary([
      {
        id: "p_proto0001",
        name: "ChatOnlyModel",
        chat: null,
        anthropic: { base_url: "https://api.example.com/anthropic" },
        openai: { base_url: "https://api.example.com/v1", wire: "both" },
        models: [{ id: "chat-only-model", protocols: ["chat"] }],
      },
    ]);
    window.__YH_E2E__.setModelConfig("claude-code", {
      entry_id: null,
      model_id: null,
    });
  });
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click();
  const select = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(select).toBeVisible();
  const opt = select.locator('option[value="p_proto0001:chat-only-model"]');
  await expect(opt).toBeDisabled();
  await expect(opt).toContainText("模型协议归属不包含");
  await expect(opt).toContainText("Anthropic");
  await expect(opt).not.toContainText("没有 Anthropic 端点");
});

test("点更新 → 后台 agents_update,agents-update 事件流驱动状态行", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click(); // 2026-10-13 下钻化
  await openAdvanced(page);
  await page.getByTestId("agent-update-claude-code").click();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.some(
      (c) =>
        c.cmd === "agents_update" &&
        JSON.stringify(c.args).includes("claude-code"),
    ),
  ).toBe(true);
  // 模拟 Rust 侧 agents-update 事件(log → done success)
  await page.evaluate(() => {
    window.__YH_E2E__.emitAgentsUpdateEvent({
      kind: "log",
      agent_id: "claude-code",
      line: "added 1 package in 2s",
    });
  });
  await expect(page.getByTestId("agent-install-status-claude-code")).toContainText(
    "added 1 package in 2s",
  );
  await page.evaluate(() => {
    window.__YH_E2E__.emitAgentsUpdateEvent({
      kind: "done",
      agent_id: "claude-code",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
  });
  await expect(page.getByTestId("agent-install-status-claude-code")).toContainText("更新完成");
  // done 后自动刷新 agents_list
  const log2 = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log2.filter((c) => c.cmd === "agents_list").length).toBeGreaterThanOrEqual(2);
});

test("点卸载 → 确认对话框确认后 agents_uninstall,agents-uninstall 事件流驱动状态行", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click(); // 2026-10-13 下钻化
  await openAdvanced(page);
  await page.getByTestId("agent-uninstall-claude-code").click();
  // 删除不可逆,先弹确认对话框;确认前不得发起 invoke
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  let log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.some((c) => c.cmd === "agents_uninstall")).toBe(false);
  await page.getByTestId("confirm-dialog-ok").click();
  log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.some(
      (c) =>
        c.cmd === "agents_uninstall" &&
        JSON.stringify(c.args).includes("claude-code"),
    ),
  ).toBe(true);
  // 模拟 Rust 侧 agents-uninstall 事件(log → done success)
  await page.evaluate(() => {
    window.__YH_E2E__.emitAgentsUninstallEvent({
      kind: "log",
      agent_id: "claude-code",
      line: "removed 1 package in 1s",
    });
  });
  await expect(page.getByTestId("agent-install-status-claude-code")).toContainText(
    "removed 1 package in 1s",
  );
  await page.evaluate(() => {
    window.__YH_E2E__.emitAgentsUninstallEvent({
      kind: "done",
      agent_id: "claude-code",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
  });
  await expect(page.getByTestId("agent-install-status-claude-code")).toContainText("卸载完成");
  // done 后自动刷新 agents_list
  const log2 = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log2.filter((c) => c.cmd === "agents_list").length).toBeGreaterThanOrEqual(2);
});

test("点卸载 → 取消确认对话框,不发起 agents_uninstall", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click(); // 2026-10-13 下钻化
  await openAdvanced(page);
  await page.getByTestId("agent-uninstall-claude-code").click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await page.getByTestId("confirm-dialog-cancel").click();
  await expect(page.getByTestId("confirm-dialog")).toBeHidden();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.some((c) => c.cmd === "agents_uninstall")).toBe(false);
});

test("TabStrip 菜单启动已装 agent → 新 tab 写入启动命令", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByTestId("tab-strip-new-menu").click();
  await page.getByTestId("tab-strip-launch-claude-code").click();
  await expect
    .poll(
      async () => (await shellWrites(page)).some((w) => w.data?.includes("claude")),
      { timeout: 10_000 },
    )
    .toBe(true);
});

test("Codex 强制经 Chat 但无 Chat 切片时 mock 与生产同报 responses 精确端点错误", async ({ page }) => {
  await openAgentsTab(page);
  await page.evaluate(() => window.__YH_E2E__.setModelLibrary([{
    id: "p_forced_no_chat",
    name: "ForcedNoChat",
    chat: null,
    anthropic: null,
    openai: { base_url: "https://responses.example/v1", wire: "responses" },
    models: [{ id: "m-responses", responses_via_chat: true }],
  }]));
  const error = await page.evaluate(async () => {
    const invoke = (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
    }).__TAURI_INTERNALS__.invoke;
    try {
      await invoke("agents_model_bind", {
        agentId: "codex",
        providerId: "p_forced_no_chat",
        modelId: "m-responses",
      });
      return null;
    } catch (reason) {
      return String(reason);
    }
  });
  expect(error).toContain("model_provider_no_endpoint:responses");
  expect(error).not.toContain("model_provider_no_endpoint:openai");
});

// ── v2 全局供应商库(2026-09-08 Task 6)──────────────────────────────────
// shim:modelLibraryStore 单条全局库(p_c0de0001/p_c0de0002 双端点、p_c0de0003 仅 openai),
// modelConfigStore 按 agent 分桶可写(bind 后 get 重读 → active 徽标),
// 并带 entry_id = 该 agent 的绑定(2026-09-10 绑定驱动判定);库改动经
// syncBoundAgents 模拟生产 model_library.rs 的同步。写入点是
// `agents_model_bind`(前端只传 agentId + providerId + modelId)。

test("协议族过滤与禁选:claude-code 不列 openai-only 条目;codex 的 Chat-only 与 native Responses 条目均可选", async ({ page }) => {
  await openAgentsTab(page);
  // shim 预置 p_c0de0003 仅 openai 端点(wire=both)。
  // claude-code(anthropic 协议):p_c0de0003 不属于该族,不进 select 选项
  // (2026-10-15 UI 收敛:协议不符从「禁用 + 提示」收窄为「不列出」)。
  await page.getByTestId("agent-card-claude-code").click();
  const claudeSelect = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(claudeSelect).toBeVisible();
  await expect(
    page.getByTestId("agent-gateway-model-group-claude-code-p_c0de0003"),
  ).toHaveCount(0);
  // codex(openai 协议;2026-11-21 Responses→Chat):p_c0de0003 声明 wire=both
  // → 原生 Responses 候选;p_c0de0001/p_c0de0002 未声明 Responses → 经
  // Chat 适配同样可选(不再禁选)。v2:option 值为
  // `<provider_id>:<model_id>` compound。
  // (agents tab 仍是下钻式:先回列表再开另一张详情页;双栏常驻只是
  // 模型 tab 的形态。)
  await page.getByTestId("settings-detail-back").click();
  await page.getByTestId("agent-card-codex").click();
  const codexSelect = page.getByTestId("agent-gateway-model-select-codex");
  await expect(codexSelect).toBeVisible();
  await expect(
    codexSelect.locator('option[value="p_c0de0001:deepseek-v4-flash"]'),
  ).toBeEnabled();
  await expect(
    codexSelect.locator('option[value="p_c0de0001:deepseek-v4-flash"]'),
  ).not.toContainText("未声明 Responses");
  await expect(codexSelect.locator('option[value="p_c0de0003:gpt-4o-mini"]')).toBeEnabled();
  // 未绑定开 ON → bind 选中项;此处显式选中原生候选,不依赖默认预选排序。
  await codexSelect.selectOption("p_c0de0003:gpt-4o-mini");
  const codexToggle = page.getByTestId("agent-gateway-toggle-codex");
  await expect(codexToggle).toBeEnabled();
  await codexToggle.click();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const bind = log.find(
    (c) => c.cmd === "agents_model_bind" && JSON.stringify(c.args).includes('"agentId":"codex"'),
  );
  expect(bind).toBeTruthy();
  expect(JSON.stringify(bind?.args)).toContain('"providerId":"p_c0de0003"');
  expect(JSON.stringify(bind?.args)).toContain('"modelId":"gpt-4o-mini"');
  // 严格边界:网关未启用 → 绑定落 Revoke(kaya 未下发配置),绑定保留。
  await page.getByTestId("confirm-dialog-cancel").click();
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("codex"));
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.entry_id).toBe("p_c0de0003");
  await expect(codexToggle).toBeChecked();
});

// ── 2026-09-10 agent 模型绑定:绑定驱动判定 + drift(design §4.4)────────
// shim 预置 claude-code 绑定 p_c0de0001(bindings 记录 → status.entry_id);预置的
// 存量直连值在 boot 的 list 全量 sync 后落 Revoke(2026-10-15 review F1,
// 严格边界),select 的选中值由绑定判定不受影响。

test("配置文件被外部改过(legacy 直连残留,值维度):下一次 list 全量收敛为 Revoke,绑定保留", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  // 模拟升级遗留的配置文件被外部工具改过:绑定还在(p_c0de0001,via=false),
  // 端点值已不是 p_c0de0001 的。严格边界下这不是稳定态 —— via=false 的期望态
  // 就是 Revoke(§17.4 的 drift 冲突裁决只对**网关期望态**有意义),
  // 生产在任何一次 list / boot 对账的全量 sync 就把它当场撤除。
  await page.evaluate(() => {
    window.__YH_E2E__.setModelConfig("claude-code", {
      base_url: "https://stale.example/v1",
      model: "stale-model",
    });
  });
  // 驱动「list 即收敛」(生产 `run_library_op(List)` 同一把锁里的全量
  // sync;shim 的 model_library_list 同款)—— 外部改过的 kaya 配置撤除,
  // 绑定与 via=false「未接入」意图保留。
  await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("model_library_list");
  });
  const cfg = await page.evaluate(() =>
    window.__YH_E2E__.getModelConfig("claude-code"),
  );
  expect(cfg?.entry_id).toBe("p_c0de0001");
  expect(cfg?.via_gateway).toBe(false);
  expect(cfg?.form).toBeNull();
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.model).toBeNull();

  // 面板上:绑定保留 → select 仍选中 p_c0de0001;Revoke 下无 kaya 配置可漂移 →
  // 冲突徽标不出现(它是网关期望态下 Rust 复算的 drift_conflict,此处
  // 期望态是 Revoke);重新接入走「经网关接入」开关。
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  await expect(page.getByTestId("agent-gateway-model-select-claude-code")).toHaveValue(
    "p_c0de0001:deepseek-v4-flash",
  );
  await expect(page.getByTestId("agent-gateway-conflict-claude-code")).toHaveCount(0);
});

// m2(2026-09-10 复审修复)的 key 维度在严格边界下的归宿(2026-10-15
// review F1):「agent 配置里的 key 被外部删掉」在 via=false 期望态(Revoke)
// 下没有裁决窗口 —— 下一次 list 全量 sync 连值带 key 一起撤除,key 维度
// 的 drift 提示(存量直连形态专属 UI)随之不存在。
test("配置文件里的 key 被外部删掉(key 维度):下一次 list 全量收敛为 Revoke,绑定保留", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  // 模拟「值还在、key 被外部清掉」的遗留直连形态:绑定仍是 p_c0de0001、端点值
  // 一字不差,只有配置文件里的 key 没了(boot 收敛后配置本已 Revoke,
  // 这里把值补齐再删 key,隔离出 key 维度)。
  await page.evaluate(() => {
    window.__YH_E2E__.setModelConfig("claude-code", {
      base_url: "https://api.deepseek.com/v1",
      model: "deepseek-v4-flash",
      has_api_key: false,
    });
  });
  // 驱动「list 即收敛」(与上一用例同一生产触发点):Revoke 期望态下
  // 连值带 key 一起撤除,绑定保留。
  await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("model_library_list");
  });
  const cfg = await page.evaluate(() =>
    window.__YH_E2E__.getModelConfig("claude-code"),
  );
  expect(cfg?.entry_id).toBe("p_c0de0001");
  expect(cfg?.via_gateway).toBe(false);
  expect(cfg?.form).toBeNull();
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.has_api_key).toBe(false);

  // 面板:绑定保留 → select 仍选中 p_c0de0001;key 维度 drift 提示不出现
  // (Revoke 下 kaya 未写任何配置,两个 drift 维度都不成立 → 无冲突徽标)。
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  await expect(page.getByTestId("agent-gateway-model-select-claude-code")).toHaveValue(
    "p_c0de0001:deepseek-v4-flash",
  );
  await expect(page.getByTestId("agent-gateway-conflict-claude-code")).toHaveCount(0);
});

// v2.2.0 → v2.2.1 的升级路径(用户报的那个 bug):旧版用「使用」配过 agent,
// 但那时还没有 bindings 记录 —— 如果没有 adoption,面板读到的 entry_id 为
// null,徽标消失、「使用」也不再禁用,用户会以为配置丢了。
test("升级路径:配置写过但库侧无绑定时,读 status 按唯一匹配自动登记绑定", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  // 模拟 v2.2.0 留下的状态:agent 配置文件里已有 p_c0de0001 的 anthropic 端点,
  // 库文件里没有任何 bindings 记录(boot 的 list 收敛跑在 fixture 之前,
  // 这里把遗留值与「无绑定」一并补齐 —— adoption 的匹配素材是端点值)。
  await page.evaluate(() => {
    window.__YH_E2E__.setModelConfig("claude-code", {
      entry_id: null,
      base_url: "https://api.deepseek.com/v1",
      model: "deepseek-v4-flash",
    });
  });
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();

  // 唯一匹配 → 自动认领,select 选中 p_c0de0001;严格边界下认领后的绑定随面板
  // 挂载的 list 全量 sync 落 Revoke(via=false 回填口径),无冲突徽标。
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.entry_id),
    )
    .toBe("p_c0de0001");
  await expect(page.getByTestId("agent-gateway-model-select-claude-code")).toHaveValue(
    "p_c0de0001:deepseek-v4-flash",
  );
  await expect(page.getByTestId("agent-gateway-conflict-claude-code")).toHaveCount(0);
  // 登记不需要用户操作(全程没有 bind / set_via_gateway)
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.some((c) => c.cmd === "agents_model_bind")).toBe(false);
  expect(log.some((c) => c.cmd === "agents_model_set_via_gateway")).toBe(false);
});

// ── 2026-09-10 agent 配置归属收敛 §3.3:面板退化为选择器 ──

test("面板内不再有新增 / 编辑 / 删除入口(模型只在模型库管理)", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click();
  // 2026-10-15 UI 收敛(§20.5):详情页只剩「模型网关」卡,旧条目卡片
  // 列表(testid 前缀 agent-provider-*)整体不存在。
  await expect(page.getByTestId("agent-gateway-card-claude-code")).toBeVisible();
  await expect(page.locator('[data-testid^="agent-provider-"]')).toHaveCount(0);
});

test("库为空时面板给出去处:引导文案 + 直接跳到模型列表", async ({ page }) => {
  await openAgentsTab(page);
  // 清空内存库(生产对应「用户还一条条目都没建」)。
  await page.evaluate(() => window.__YH_E2E__.setModelLibrary([]));
  await page.getByTestId("agent-card-claude-code").click();
  await expect(page.getByTestId("agent-gateway-empty-cta-claude-code")).toBeVisible();
  await expect(page.getByTestId("agent-gateway-card-claude-code")).toContainText(
    "设置 → 模型",
  );
  await page.getByTestId("agent-gateway-empty-cta-claude-code").click();
  // 跳转落点:Settings 仍开着、切到「模型」tab 的模型列表,agents tab 内容摘除
  await expect(page.getByTestId("settings-profile-list")).toBeVisible();
  await expect(page.getByTestId("settings-agents")).toHaveCount(0);
});

// F4:绑定**失败**分支。shim 的 agents_model_bind 原先只实现成功路径,生产
// 新增的「目标 agent 收敛失败 → 命令报错」这一路(Rust 侧用例
// `bind_fails_on_keychain_read_error_without_rewriting_config`)在 e2e 层零覆盖
// —— 把「报错」写成「静默成功」是这条链路最容易出的回归。
//
// **失败时序必须与生产同序**(设计 §3.4):`bind_entry_locked` 先
// set_binding + persist_store、再 sync —— 收敛失败时绑定**已经落库**、命令
// 返回 Err。所以这里用 `failBindAfterCommit`(落绑定之后的那一步失败),而不是
// `failCommand`(在 handler 之前 reject,绑定根本没落 —— 那会把「原绑定还在」
// 这个**与生产相反**的终态固化成预期)。
test("绑定失败(目标 agent 收敛失败):报错 toast + 新绑定如实回读(而非静默成功)", async ({
  page,
}) => {
  await openAgentsTab(page);
  // 生产:目标 agent 收敛失败(keychain 读失败 / 配置文件写不进)时命令返回
  // Err,而绑定已经落库 —— 前端必须报错,不能把失败吞成「已生效」。
  await page.evaluate(() =>
    window.__YH_E2E__.failBindAfterCommit("keychain locked"),
  );
  // 严格边界下「成功收敛 = 网关形态(回环)」才有区分度(网关未启用时成败
  // 终态都是空配置)—— 先把网关启用,③ 的「配置没跟上」才可证伪。
  await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("gateway_set_enabled", { args: { enabled: true } }).then(() =>
      t.invoke("gateway_set_flags", { args: { external_access: true } }),
    );
  });
  // 2026-10-15 UI 收敛(§20.5):绑定入口 = 未绑定 agent 开「经网关接入」
  // 开关(按 select 选中项 bind)。codex 未绑定,默认预选 = 唯一原生候选
  // p_c0de0003(2026-11-21 原生优先策略;Chat-only 条目也可选但排序在后);
  // 网关已在跑(详情页 mount 时读到的 status 是 enabled+running)→ 不弹
  // 「现在启用网关?」确认。
  await page.getByTestId("agent-card-codex").click();
  const toggle = page.getByTestId("agent-gateway-toggle-codex");
  await expect(toggle).toBeEnabled();
  await toggle.click();

  // ① 报错 toast 出现(`toast.error("… 切换失败: <err>")`,Toast 的 DOM 是
  //    `.toast.toast-error > .toast-text`,见 src/components/Toast.tsx:13-14)
  await expect(page.locator(".toast.toast-error")).toContainText("切换失败");

  // ② 绑定**已**落到 p_c0de0003(生产:绑定保留)—— 与「失败就什么都没发生」相反
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("codex")?.entry_id))
    .toBe("p_c0de0003");
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("codex"));
  // ③ 但 agent 配置文件**没跟上**:网关启用中成功收敛应写回环网关形态
  //    (base_url = http://127.0.0.1:<port>),失败 → 仍是空配置。
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.form).toBeNull();
  expect(cfg?.via_gateway).toBe(true); // 新绑定默认 via=true,失败也保留

  // ④ 卡片如实回读(失败后重新 agents_model_config_get,不是乐观改写):
  //    新绑定 p_c0de0003 成为 select 选中值 + 开关呈接入意图(ON),无冲突徽标 ——
  //    严格边界下「绑定已落、配置没跟上」在 UI 上就是这个形状(Revoke 下
  //    无 kaya 配置可漂移,不亮冲突徽标)。
  await expect(page.getByTestId("agent-gateway-model-select-codex")).toHaveValue("p_c0de0003:gpt-4o-mini");
  await expect(toggle).toBeChecked();
  await expect(page.getByTestId("agent-gateway-conflict-codex")).toHaveCount(0);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "agents_model_bind")).toHaveLength(1);
  expect(
    log.filter(
      (c) => c.cmd === "agents_model_config_get" && JSON.stringify(c.args).includes("codex"),
    ).length,
  ).toBeGreaterThanOrEqual(2); // 初次展开 1 次 + 失败后回读 1 次
});

// ── 2026-09-10 §3.1:「使用中」由**显式绑定**判定,不是靠 (base_url, model)
//    值匹配 ────────────────────────────────────────────────────────────
// 改写自面板表单时代的 `绑定优先于值:端点值相同但未绑定的条目不显示「使用中」`
// —— 行为本身没随 UI 消失(它是 agent-model-binding-design §1 要修的核心缺陷:
// 值匹配下「只改 API Key」时按钮被禁用,新 key 没有任何路径进 agent 配置),
// 只是**新增条目的入口**从面板表单换到了 Settings 的模型列表。
test("绑定优先于值:端点相同的未绑定条目不成为选中默认模型(新增走 Settings)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // C1 回归锁的前置:先把当前**对话**模型切到 p_c0de0001 的模型(一条 BYOK
  // 条目;v2 compound id)。默认 active 是 builtin,不切的话「新增
  //  anthropic-only 条目不换 active」就是恒真断言 —— 旧实现把 active
  //  静默落成 builtin 也照过。
  await page.getByTestId("model-switcher-btn").click();
  await page.getByTestId("model-item-p_c0de0001:deepseek-v4-flash").click();
  await expect.poll(() => activeModelId(page)).toBe("p_c0de0001:deepseek-v4-flash");

  // 在 Settings 新增一条与 p_c0de0001 的 anthropic 端点**逐字相同**的 provider
  // (只有 id / 名称不同):停用默认启用的 chat 切片,只启用 anthropic 并
  // 填 p_c0de0001 的值,模型清单加一行同名模型。
  // 2026-10-16(供应商分层 Task 12):「+ 添加供应商」先开目录选择器
  // (PresetPicker),新增空白 provider 走 custom 模板;详情页双栏常驻,
  // 切片不再折叠(勾选 enabled 即展开字段);端点不再带 model,模型在
  // models 清单层行级维护。
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-add").click();
  await page.getByTestId("settings-preset-item-custom").click();
  await page.getByTestId("settings-profile-name").fill("DeepSeek Clone");
  await page.getByTestId("settings-chat-enabled").uncheck();
  await page.getByTestId("settings-anthropic-enabled").check();
  await page.getByTestId("settings-anthropic-base-url").fill("https://api.deepseek.com/v1");
  await page.getByTestId("settings-model-add").click();
  await page.getByTestId("settings-model-id-0").fill("deepseek-v4-flash");
  await page.getByTestId("settings-detail-save").click();

  // provider id 由前端铸(p_+8hex,upsert 采纳客户端 id)—— 从 invoke log
  // 取出来拼 testid,不用「按文本找行」的模糊定位。
  type E2eUpsertedProvider = {
    id?: string;
    // E53(2026-09-18):停用切片带 enabled:false 保留字段值(不再落 null)。
    chat?: { enabled?: boolean } | null;
    anthropic?: { base_url?: string } | null;
    models?: Array<{ id: string }>;
  };
  let cloneEntry: E2eUpsertedProvider | null = null;
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      const upsert = log.find(
        (c) =>
          c.cmd === "model_library_upsert" &&
          JSON.stringify(c.args).includes("DeepSeek Clone"),
      );
      cloneEntry =
        (upsert?.args as { provider?: E2eUpsertedProvider } | undefined)?.provider ?? null;
      return cloneEntry?.id ?? "";
    })
    .not.toBe("");
  const cloneId = cloneEntry?.id ?? "";
  const cloneKey = `${cloneId}:deepseek-v4-flash`;
  // 前提本身也要断言(否则用例会退化成「随便一条未绑定条目都不是 active」):
  // 这条 provider 只有 anthropic 切片可用,且值与 p_c0de0001 的 anthropic 端点
  // **逐字相同**;v2 端点不带 model,模型在 models 清单层。
  // E53(2026-09-18):「停用 chat 切片」不再落成 null —— 切片保留字段值 +
  // enabled:false(重新启用可原样恢复);「只有 anthropic 切片」的新编码是
  // chat.enabled === false(可用性判定把停用视同缺席,与 null 同语义)。
  expect(cloneEntry?.chat?.enabled).toBe(false);
  expect(cloneEntry?.anthropic).toEqual({
    base_url: "https://api.deepseek.com/v1",
  });
  expect(cloneEntry?.models?.map((m) => m.id)).toEqual(["deepseek-v4-flash"]);
  // C1(2026-09-10 终审修复)回归锁:新增一条 anthropic-only provider**不得**
  // 把当前生效的**对话**模型换成内置。`isNewProfile` 让新条目恒为
  // 「将生效」,而 chat 投影对 anthropic-only provider 返回 null —— 旧实现
  // 由此走进回退分支,非付费用户的下一个对话回合直接吃
  // `require_paid_access` 付费门。

  // 回 Agents 面板:克隆 provider 的模型在 claude-code 的「默认模型」
  // select 里可见、可选(值与 p_c0de0001 逐字相同的 anthropic 端点,前提已在上方
  // 经 invoke log 断言),但**没有绑定** → select 选中值仍是 p_c0de0001 的绑定模型
  // (绑定驱动判定;值匹配的旧逻辑会把它也判成生效,那正是「只改 key 就
  // 走不通」的根因)。
  await page.keyboard.press("Escape"); // 关 Settings(Settings 的 Escape 守卫)
  // 断言走切换器的「使用中」✓(直接读 store,不受 debounced persist 影响);
  // 必须排在 Settings 关闭之后 —— 遮罩盖着顶栏,点击会被 pointer-events 拦下。
  await page.getByTestId("model-switcher-btn").click();
  await expect(page.getByTestId("model-item-p_c0de0001:deepseek-v4-flash")).toContainText("✓");
  await expect(page.getByTestId("model-item-builtin")).toBeVisible();
  await expect(page.getByTestId("model-item-builtin")).not.toContainText("✓");
  await page.keyboard.press("Escape"); // 关切换器
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  const boundSelect = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(boundSelect).toBeVisible();
  const cloneOption = boundSelect.locator(`option[value="${cloneKey}"]`);
  await expect(cloneOption).toContainText("deepseek-v4-flash");
  await expect(cloneOption).toBeEnabled();
  await expect(boundSelect).toHaveValue("p_c0de0001:deepseek-v4-flash");
  // OFF(via=false)态改选只落本地、不发请求 —— 值相同的未绑定条目不会
  // 顶替现绑定(2026-10-15 UI 收敛:select 变更只在开关 ON 时才 bind)。
  await boundSelect.selectOption(cloneKey);
  await expect(boundSelect).toHaveValue(cloneKey);
  const bindLog = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(bindLog.some((c) => c.cmd === "agents_model_bind")).toBe(false);
  expect(bindLog.some((c) => c.cmd === "agents_model_set_via_gateway")).toBe(false);

  // review M1 回归锁:OFF 改选后开 ON,必须按选中项 bind 换绑(一条命令
  // 换绑定 + 接入),而不是 set_via_gateway 把旧绑定 p_c0de0001 接回 —— 否则 select
  // 显示与生效条目永久分叉。网关未启用 → bind 后弹「现在启用网关?」,
  // 取消保持待接入。
  await page.getByTestId("agent-gateway-toggle-claude-code").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agents_model_bind" && JSON.stringify(c.args).includes(`"providerId":"${cloneId}"`),
      );
    })
    .toBe(true);
  const afterToggle = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(afterToggle.some((c) => c.cmd === "agents_model_set_via_gateway")).toBe(false);
  await page.getByTestId("confirm-dialog-cancel").click();
  // select 与生效一致:绑定换到克隆条目(Revoke 待接入,via=true)。
  await expect(boundSelect).toHaveValue(cloneKey);
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.entry_id))
    .toBe(cloneId);
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.model_id))
    .toBe("deepseek-v4-flash");
  const boundCfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code"));
  expect(boundCfg?.via_gateway).toBe(true);
  expect(boundCfg?.base_url).toBeNull();
});

// ─── 2026-09-12:nvm 多版本分叉 —— 运行时可见性提示 + 一键修复 ───

test("运行时不可见的已装 agent:显示分叉提示,点「安装到当前环境」调 agents_install_runtime", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  // 覆盖 agents_list:探测到 claude-code(副本装在 nvm v22)但运行时
  // PATH 解析不到 —— 正是面板要点出分叉并给修复入口的场景。
  await page.evaluate(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("agents_list", {
      agents: [
        {
          id: "claude-code",
          display_name: "Claude Code",
          homepage: null,
          installed: true,
          version: "2.1.267",
          install_methods: [],
          can_uninstall: true,
          can_update: true,
          launch_command: "claude",
          detect_command: "claude",
          extra_commands: [],
          aliases: [],
          bin_path: "/home/u/.nvm/versions/node/v22.16.0/bin/claude",
          runtime_visible: false,
          repair_available: true,
        },
      ],
      warnings: [],
    });
  });
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click(); // 2026-10-13 下钻化
  const warning = page.getByTestId("agent-runtime-warning-claude-code");
  await expect(warning).toBeVisible();
  // 提示里带探测到的绝对路径(用户能看出副本装在哪)
  await expect(warning).toContainText("PATH");
  await page.getByTestId("agent-install-runtime-claude-code").click();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.some(
      (c) =>
        c.cmd === "agents_install_runtime" &&
        JSON.stringify(c.args).includes("claude-code"),
    ),
  ).toBe(true);
});

test("repair_available=false 时只提示、不给修复按钮", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.evaluate(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("agents_list", {
      agents: [
        {
          id: "claude-code",
          display_name: "Claude Code",
          homepage: null,
          installed: true,
          version: "2.1.267",
          install_methods: [],
          can_uninstall: true,
          can_update: true,
          launch_command: "claude",
          detect_command: "claude",
          extra_commands: [],
          aliases: [],
          bin_path: "/home/u/.nvm/versions/node/v22.16.0/bin/claude",
          runtime_visible: false,
          repair_available: false,
        },
      ],
      warnings: [],
    });
  });
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click(); // 2026-10-13 下钻化
  await expect(page.getByTestId("agent-runtime-warning-claude-code")).toBeVisible();
  await expect(page.getByTestId("agent-install-runtime-claude-code")).toHaveCount(0);
  await expect(
    page.getByTestId("agent-install-runtime-unavailable-claude-code"),
  ).toBeVisible();
});

test("改名 agent:命令名编辑 → agent_overrides_set → 识别名并集展示", async ({ page }) => {
  await openAgentsTab(page);
  await page.getByTestId("agent-card-claude-code").click(); // 2026-10-13 下钻化
  // 初始识别名只有 builtin 名
  await expect(page.getByTestId("agent-commands-recognized-claude-code")).toContainText(
    "claude",
  );
  await openAdvanced(page);
  await page.getByTestId("agent-commands-edit-claude-code").click();
  await page.getByTestId("agent-commands-input-claude-code").fill("myclaude, cl");
  await page.getByTestId("agent-commands-save-claude-code").click();
  // 顶层 camelCase 参数(与 agents_model_bind 同款,不经 args 包装)
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agent_overrides_set" &&
          JSON.stringify(c.args).includes('"agentId":"claude-code"') &&
          JSON.stringify(c.args).includes("myclaude"),
      );
    })
    .toBe(true);
  // 保存后面板 refresh,识别名 = builtin ∪ 自定义(shim 内存态回读)
  await expect(page.getByTestId("agent-commands-recognized-claude-code")).toContainText(
    "myclaude",
    { timeout: 10_000 },
  );
  // 清空 = 删除覆盖
  await openAdvanced(page);
  await page.getByTestId("agent-commands-edit-claude-code").click();
  await page.getByTestId("agent-commands-input-claude-code").fill("");
  await page.getByTestId("agent-commands-save-claude-code").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agent_overrides_set" && JSON.stringify(c.args).includes('"commands":[]'),
      );
    })
    .toBe(true);
  await expect(page.getByTestId("agent-commands-recognized-claude-code")).not.toContainText(
    "myclaude",
    { timeout: 10_000 },
  );
});

// ─── 2026-10-19 全量模型目录接管(Task 17 e2e,spec §14.3)──────────────
// 三条验收用例(占位注释落地为真实断言;shim 侧补了 agent 配置文件内存态
// getAgentConfigFile / setAgentConfigFile + only_bound_model /
// global_takeover 绑定字段 + agents_model_set_scope /
// agents_model_set_global_takeover 命令 + status.catalog 16 字段投影):
//   1. 网关 ON + 接入 → claude picker 出现**多 provider**模型行
//     (modelPicker.options 全量投影,replaceBuiltInOptions 隐藏内置
//      lineup);「默认模型」select 同列两个 provider 组;
//   2. 「只显示绑定模型」开关 → agents_model_set_scope 命令 wire +
//      配置文件收窄成绑定模型一行,关回去恢复全量;
//   3. 关闭网关 → 合并恢复(§8.5):接管快照的条目补回 + 接管期间用户
//      新增的 provider 保留 + kaya 命名空间摘除。

/** 读 shim 的 agent 配置文件内存态(claude-code settings.json /
 *  opencode opencode.json 的最小模型;未建模 agent → null)。 */
async function readAgentConfig(
  page: import("@playwright/test").Page,
  agentId: string,
): Promise<Record<string, unknown> | null> {
  return page.evaluate(
    (id) => window.__YH_E2E__.getAgentConfigFile(id),
    agentId,
  );
}

/** 启用模型网关外部访问(若内部监听未运行则先幂等拉起,再开启 external_access;
 *  触发 Active 全量收敛)。 */
async function enableGateway(page: import("@playwright/test").Page): Promise<void> {
  await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("gateway_set_enabled", { args: { enabled: true } }).then(() =>
      t.invoke("gateway_set_flags", { args: { external_access: true } }),
    );
  });
}

async function disableGateway(page: import("@playwright/test").Page): Promise<void> {
  await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("gateway_set_flags", { args: { external_access: false } });
  });
}

/** shim fixture 的网关形态别名(slug 缺失回退 provider id 定格链,
 *  两个 fixture provider 各只有一个模型,别名无歧义)。 */
const ALIAS_P1 = "kaya/p_c0de0001";
const ALIAS_P2 = "kaya/p_c0de0002";

test("网关 ON + 接入后 claude picker 出现多 provider 模型(modelPicker 全量投影)", async ({
  page,
}) => {
  await openAgentsTab(page);
  await enableGateway(page);
  await page.getByTestId("agent-card-claude-code").click();
  // 存量绑定(via=false)→ 开「经网关接入」走 set_via_gateway。
  const toggle = page.getByTestId("agent-gateway-toggle-claude-code");
  await expect(toggle).toBeEnabled();
  await toggle.click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agents_model_set_via_gateway" &&
          JSON.stringify(c.args).includes('"viaGateway":true'),
      );
    })
    .toBe(true);

  // ① 「默认模型」select:两个 provider 组同列(协议族过滤后
  //   p_c0de0003 无 anthropic 切片不进 claude 的选项)。
  const claudeSelect = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(claudeSelect).toBeVisible();
  await expect(
    page.getByTestId("agent-gateway-model-group-claude-code-p_c0de0001"),
  ).toHaveAttribute("label", "DeepSeek");
  await expect(
    page.getByTestId("agent-gateway-model-group-claude-code-p_c0de0002"),
  ).toHaveAttribute("label", "Moonshot");

  // ② claude settings.json(内存态):modelPicker = 全量投影 ——
  //   绑定模型(DeepSeek)置顶 + 同协议其余 provider 行;内置 lineup
  //   被 replaceBuiltInOptions 隐藏。fixture provider 无 slug → 别名
  //   回退 provider id。
  const file = await readAgentConfig(page, "claude-code");
  const picker = file?.modelPicker as {
    replaceBuiltInOptions?: boolean;
    options?: Array<{ model?: string; description?: string }>;
  };
  expect(picker.replaceBuiltInOptions).toBe(true);
  expect(picker.options?.length).toBe(2);
  expect(picker.options?.[0].model).toBe(ALIAS_P1);
  expect(picker.options?.[1].model).toBe(ALIAS_P2);
  for (const row of picker.options ?? []) {
    expect(row.description).toContain("configured by kaya");
  }
  // ③ 内部小任务(标题生成)同样写默认别名(§9.3):env 三个模型键
  //   全部指向绑定别名,端点指回环网关。
  const env = file?.env as Record<string, unknown>;
  expect(env.ANTHROPIC_BASE_URL).toBe("http://127.0.0.1:17333");
  expect(env.ANTHROPIC_MODEL).toBe(ALIAS_P1);
  expect(env.ANTHROPIC_SMALL_FAST_MODEL).toBe(ALIAS_P1);
  expect(env.ANTHROPIC_DEFAULT_HAIKU_MODEL).toBe(ALIAS_P1);
});

test("「只显示绑定模型」打开后 picker 只剩一条(agents_model_set_scope wire + 收窄)", async ({
  page,
}) => {
  await openAgentsTab(page);
  await enableGateway(page);
  await page.getByTestId("agent-card-claude-code").click();
  const toggle = page.getByTestId("agent-gateway-toggle-claude-code");
  await expect(toggle).toBeEnabled();
  await toggle.click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some((c) => c.cmd === "agents_model_set_via_gateway");
    })
    .toBe(true);
  const fullFile = await readAgentConfig(page, "claude-code");
  expect(
    (fullFile?.modelPicker as { options?: unknown[] })?.options?.length,
  ).toBe(2);

  // 打开 only-bound 开关:命令顶层 camelCase {agentId, onlyBoundModel},
  // 配置文件投影收窄成绑定模型一行。
  const scopeToggle = page.getByTestId("agent-gateway-scope-claude-code");
  await expect(scopeToggle).toBeEnabled();
  await scopeToggle.click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agents_model_set_scope" &&
          JSON.stringify(c.args).includes('"agentId":"claude-code"') &&
          JSON.stringify(c.args).includes('"onlyBoundModel":true'),
      );
    })
    .toBe(true);
  const narrowFile = await readAgentConfig(page, "claude-code");
  const narrowOptions = (narrowFile?.modelPicker as { options?: Array<{ model?: string }> })
    ?.options;
  expect(narrowOptions?.length).toBe(1);
  expect(narrowOptions?.[0].model).toBe(ALIAS_P1);
  // 开关态经 overview 回填呈勾选。
  await expect(scopeToggle).toBeChecked();

  // 关回去 → 恢复全量两行(投影放宽,同一条命令 false)。
  await scopeToggle.click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agents_model_set_scope" &&
          JSON.stringify(c.args).includes('"onlyBoundModel":false'),
      );
    })
    .toBe(true);
  const restoredFile = await readAgentConfig(page, "claude-code");
  expect(
    (restoredFile?.modelPicker as { options?: unknown[] })?.options?.length,
  ).toBe(2);
});

test("关闭网关后按合并规则恢复:快照条目补回 + 接管期间新增 provider 保留(opencode)", async ({
  page,
}) => {
  await openAgentsTab(page);
  // 接管前:opencode 配置是用户自有形态(自有 provider + 门值 + 指针)。
  await page.evaluate(() => {
    window.__YH_E2E__.setAgentConfigFile("opencode", {
      enabled_providers: ["openai"],
      model: "openrouter/qwen",
      provider: {
        openrouter: { options: { baseURL: "https://openrouter.ai/api/v1" } },
      },
    });
  });
  await enableGateway(page);
  await page.getByTestId("agent-card-opencode").click();
  const toggle = page.getByTestId("agent-gateway-toggle-opencode");
  await expect(toggle).toBeEnabled();
  await toggle.click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agents_model_bind" &&
          JSON.stringify(c.args).includes('"agentId":"opencode"'),
      );
    })
    .toBe(true);

  // 接管现场:kaya 命名空间写入 + 门收敛到 kaya(隐藏用户 provider,
  // 不删 —— 快照已捕获原值)。
  const taken = await readAgentConfig(page, "opencode");
  const takenProvider = taken?.provider as Record<string, unknown>;
  expect(takenProvider.kaya).toBeTruthy();
  expect(taken?.enabled_providers).toEqual(["kaya"]);
  expect(takenProvider.openrouter).toBeTruthy();

  // 接管期间用户显式新增 provider(§8.5:不在接管快照里的非 kaya
  // 条目保留,不删)。
  await page.evaluate(() => {
    const cur = window.__YH_E2E__.getAgentConfigFile("opencode");
    const provider = { ...(cur?.provider as Record<string, unknown>) };
    provider["anthropic-local"] = {
      options: { baseURL: "http://127.0.0.1:4141" },
    };
    window.__YH_E2E__.setAgentConfigFile("opencode", {
      ...cur,
      provider,
    });
  });

  // 关闭外部访问 → 全量 Revoke + 快照合并恢复（内部监听保持运行）。
  await disableGateway(page);
  const restored = await readAgentConfig(page, "opencode");
  const restoredProvider = restored?.provider as Record<string, unknown>;
  // kaya 命名空间摘除。
  expect(restoredProvider.kaya).toBeUndefined();
  // 接管前条目经快照补回(原值)。
  expect(restoredProvider.openrouter).toEqual({
    options: { baseURL: "https://openrouter.ai/api/v1" },
  });
  // 接管期间用户新增的 provider 保留(合并恢复当前优先)。
  expect(restoredProvider["anthropic-local"]).toEqual({
    options: { baseURL: "http://127.0.0.1:4141" },
  });
  // 门值 / 顶层指针恢复接管前原值。
  expect(restored?.enabled_providers).toEqual(["openai"]);
  expect(restored?.model).toBe("openrouter/qwen");
});

test("codex 全局接管:开启前二次确认(文案含 ChatGPT 桌面版),确认后调 set_global_takeover", async ({
  page,
}) => {
  await openAgentsTab(page);
  await enableGateway(page);
  await page.getByTestId("agent-card-codex").click();
  // 未绑定 → 先接网关(绑定后 takeover 开关才渲染)。
  const toggle = page.getByTestId("agent-gateway-toggle-codex");
  await expect(toggle).toBeEnabled();
  await toggle.click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "agents_model_bind" &&
          JSON.stringify(c.args).includes('"agentId":"codex"'),
      );
    })
    .toBe(true);
  const takeoverToggle = page.getByTestId("agent-gateway-takeover-codex");
  await expect(takeoverToggle).toBeVisible();
  await expect(takeoverToggle).not.toBeChecked();

  // ① 首次点击 → 二次确认对话框(spec §7.4:必须写明影响 ChatGPT 桌面版;
  //    消息体是 #confirm-dialog-message,无独立 testid,经 dialog 断言)。
  await takeoverToggle.click();
  const dialog = page.getByTestId("confirm-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("ChatGPT 桌面版");
  // 取消 → 不发命令。
  await page.getByTestId("confirm-dialog-cancel").click();
  await expect(dialog).toBeHidden();
  let log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.some((c) => c.cmd === "agents_model_set_global_takeover")).toBe(false);
  await expect(takeoverToggle).not.toBeChecked();

  // ② 再次点击 → 确认 → 命令 wire(顶层 camelCase)+ 开关态经 overview
  //    回填呈勾选。
  await takeoverToggle.click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect
    .poll(async () => {
      const l = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return l.some(
        (c) =>
          c.cmd === "agents_model_set_global_takeover" &&
          JSON.stringify(c.args).includes('"agentId":"codex"') &&
          JSON.stringify(c.args).includes('"enabled":true'),
      );
    })
    .toBe(true);
  await expect(takeoverToggle).toBeChecked();

  // ③ 关闭 = 同一命令 enabled:false(关无需二次确认)。
  await takeoverToggle.click();
  await expect
    .poll(async () => {
      const l = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return l.some(
        (c) =>
          c.cmd === "agents_model_set_global_takeover" &&
          JSON.stringify(c.args).includes('"enabled":false'),
      );
    })
    .toBe(true);
  await expect(takeoverToggle).not.toBeChecked();
  log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.filter((c) => c.cmd === "agents_model_set_global_takeover").length,
  ).toBe(2);
});

// 2026-10-20 批次一 Task 5(spec §5.2):Agents 详情页投影诊断警示行 ——
// shim mock gateway_get_status 返回含 projection_diag,开 claude-code
// 详情页断言警示行可见、点「去设置」切到 models tab(异步一律
// expect.poll / waitForSelector 落定)。
test("Agents 详情页:projection_diag 含 excluded 时渲染警示行 + 「去设置」跳到模型 tab", async ({
  page,
}) => {
  await openAgentsTab(page);
  // shim setInvokeResult 覆写 gateway_get_status:含 claude-code 的两条
  // excluded。AgentGatewayCard 在 mount 时拉一次 gateway status;先设
  // 后开详情才能让 setInvokeResult 命中。
  await page.evaluate(() => {
    (window as unknown as { __YH_E2E__: { setInvokeResult: (cmd: string, v: unknown) => void } }).__YH_E2E__.setInvokeResult(
      "gateway_get_status",
      {
        enabled: true,
        running: true,
        port: 17333,
        blocked_by: null,
        claude_direct: false,
        strict_unknown: false,
        tokenized_requests: 0,
        warned_events: 0,
        unknown_paths: 0,
        catalog: [],
        projection_diag: [
          {
            agent_id: "claude-code",
            included: 1,
            excluded: [
              {
                provider_id: "p_no_cred",
                provider_name: "MiniMax",
                model_id: "MiniMax-Text-01",
                reason: "credential_not_ready",
              },
              {
                provider_id: "p_disabled",
                provider_name: "DeepSeek",
                model_id: "deepseek-v4-flash",
                reason: "model_disabled",
              },
            ],
            // 2026-10-21(review I1):权威性标志 —— 凭据判定权威时才渲染
            // 警示行(authoritative=false 时整段不渲染)。
            authoritative: true,
          },
          { agent_id: "kimi-code", included: 0, excluded: [], authoritative: true },
          { agent_id: "opencode", included: 0, excluded: [], authoritative: true },
          { agent_id: "codex", included: 0, excluded: [], authoritative: true },
        ],
      },
    );
  });
  await page.getByTestId("agent-card-claude-code").click();
  const warning = page.getByTestId("agent-gateway-projection-warning-claude-code");
  await expect(warning).toBeVisible({ timeout: 10_000 });
  // 文案包含 provider 数 + 摘要(MiniMax / DeepSeek)
  await expect(warning).toContainText("2 个");
  await expect(warning).toContainText("MiniMax");
  await expect(warning).toContainText("DeepSeek");
  // 投影 reason 本地化文案(review #1):snake_case wire reason 直达
  // i18n key,断言实际翻译 `凭据未就绪` 出现在警示行(锁住「snake_case
  // → camelCase 转换」类回归:转换路径会让该字符串落到 unknown,断言失败)。
  await expect(warning).toContainText("凭据未就绪");

  // ② 点「去设置」 → 切到「模型」tab(settings-profile-list 可见,settings-agents 摘除)
  await page.getByTestId("agent-gateway-projection-go-settings-claude-code").click();
  await expect
    .poll(() => page.getByTestId("settings-profile-list").isVisible(), {
      timeout: 5_000,
    })
    .toBe(true);
  await expect(page.getByTestId("settings-agents")).toHaveCount(0);
});
