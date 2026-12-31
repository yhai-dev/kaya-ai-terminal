// 全窗口设置与工具整合验收：六组设置、两组工具、搜索、响应式草稿保留。
// 模型状态卡保留余额、绑定标签与真实重试；所有数据来自测试专用 Tauri shim。

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { waitForForegroundTerminalReady } from "./helpers/foregroundAgent";
import type { Page } from "@playwright/test";

/** 单 provider 库 fixture 的 id(v2 `p_`+8hex 形状;provider 本体在各用例
 *  的 addInitScript 里内联 —— 注入参数要可序列化(addInitScript 回调在页面
 *  上下文执行,闭包不带模块作用域),id 单独传入)。v2(2026-10-16 供应商
 *  分层):chat 端点不带 model,模型在 models 清单层。 */
const ENTRY_ID = "p_e2e00001";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 localStorage(persist key "kaya"):shellAlive / terminal.tabs /
  // truthy shell.sessionId 是 boot 时序的既有门槛,照 settings-remote.spec.ts
  // 先例(version 22 → 走 migrate 补默认字段)。
  await page.addInitScript(() => {
    if (localStorage.getItem("kaya") !== null) return;
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "yunhou",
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

/** boot 到「就绪」再打开全窗口设置，默认落模型库。 */
async function openSettings(page: import("@playwright/test").Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  await expect(page.getByTestId("settings-nav")).toBeVisible();
}

// ── 1. 布局:默认模型库 + 六组设置 ─────────────────────────────────────────
test("设置默认落模型库,六组分类齐全", async ({ page }) => {
  await openSettings(page);
  // 六组分组导航。
  for (const g of ["models-agents", "ai", "connections", "privacy", "preferences", "account-support"]) {
    await expect(page.getByTestId(`settings-nav-group-${g}`)).toBeVisible();
  }
  // 默认落地 tab 是 models(2026-10-12 Task 3 起,此前是 general)。
  await expect(page.getByTestId("settings-nav-models")).toHaveClass(/active/);
  await expect(page.getByTestId("settings-profile-list")).toBeVisible();
});

// ── 1b. 双栏常驻(2026-10-16 供应商分层 Task 12):左栏列表 + 右栏详情,
//    不再有「下钻 → 返回」导航(settings-detail-back 已移除)──────────────
test("模型 tab 双栏常驻:点供应商行右栏出详情,列表不卸载、无返回按钮", async ({
  page,
}) => {
  await openSettings(page);
  // 默认:左栏供应商列表可见;无返回按钮(双栏常驻,不存在该导航)。
  await expect(page.getByTestId("settings-profile-list")).toBeVisible();
  await expect(page.getByTestId("settings-detail-back")).toHaveCount(0);
  // 点供应商行 → 右栏详情出现(操作条有保存/删除),左栏列表**不卸载**。
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  await expect(page.getByTestId("settings-provider-detail")).toBeVisible();
  await expect(page.getByTestId("settings-detail-save")).toBeVisible();
  await expect(page.getByTestId("settings-detail-delete")).toBeVisible();
  await expect(page.getByTestId("settings-profile-list")).toBeVisible();
  await expect(page.getByTestId("settings-detail-back")).toHaveCount(0);
  // 换另一行 → 右栏详情直接换目标(无导航动作)。
  await page.getByTestId("settings-profile-item-p_c0de0002").click();
  await expect(page.getByTestId("settings-profile-name")).toHaveValue("Moonshot");
});

// ── 2. 状态卡:可用状态点 + 绑定标签 + 用量余额行 ────────────────────────────
test("BYOK 条目状态卡:余额与绑定标签渲染", async ({ page }) => {
  await page.addInitScript((entryId) => {
    const yh = window.__YH_E2E__;
    yh.setModelLibrary([
      {
        id: entryId,
        name: "DeepSeek",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: null,
          thinking: "auto",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        models: [{ id: "deepseek-v4-flash" }],
      },
    ]);
    yh.setInvokeResult("model_library_overview", {
      // v2(2026-10-16 Task 6/7):bindings 值是 { provider_id, model_id,
      // via_gateway } 对象形状。
      // 2026-10-15 UI 收敛(§20.5):「在用」标签只统计 via_gateway === true
      // 的绑定(via=false 是占位 Revoke,库模型不直达该 agent)。
      bindings: {
        "kimi-code": {
          provider_id: entryId,
          model_id: "deepseek-v4-flash",
          via_gateway: true,
        },
      },
      key_present: { [entryId]: true },
    });
    yh.setInvokeResult("model_usage_probe", {
      status: "ok",
      kind: "balance",
      balance: 18.3,
      currency: "CNY",
    });
  }, ENTRY_ID);
  await openSettings(page);

  // 状态点:key 在 + 端点启用 → 绿(2026-10-13 下钻原语 SettingsItemRow 的
  // 类名是 status-dot--ok,不再是旧列表的 model-status-dot--ok)。
  await expect(page.getByTestId(`settings-entry-status-${ENTRY_ID}`)).toHaveClass(
    /status-dot--ok/,
  );
  // 绑定标签:agent_id 经 agents_list 缓存解析成显示名。
  await expect(page.getByTestId(`settings-entry-bindings-${ENTRY_ID}`)).toContainText(
    "Kimi Code",
  );
  // 用量行:Intl currency 格式化(zh-CN + CNY → ¥18.30),断言数字段。
  await expect(page.getByTestId(`settings-entry-usage-${ENTRY_ID}`)).toContainText("18.30");
});

// ── 3. 用量探测 auth 失败:状态点变黄 + 错误文案 + 重试再探 ──────────────────
test("用量探测 auth 失败 → 状态点变黄 + 错误文案,刷新重发探测", async ({ page }) => {
  await page.addInitScript((entryId) => {
    const yh = window.__YH_E2E__;
    yh.setModelLibrary([
      {
        id: entryId,
        name: "DeepSeek",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: null,
          thinking: "auto",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        models: [{ id: "deepseek-v4-flash" }],
      },
    ]);
    // key 存在(可用性 tone 本是 ok)——黄点必须来自用量 auth 失败的覆盖,
    // 否则本用例分不清「key 缺失的灰」与「用量 auth 的黄」。
    yh.setInvokeResult("model_library_overview", {
      bindings: {},
      key_present: { [entryId]: true },
    });
    yh.setInvokeResult("model_usage_probe", {
      status: "error",
      error_kind: "auth",
      message: "http 401",
    });
  }, ENTRY_ID);
  await openSettings(page);

  await expect(page.getByTestId(`settings-entry-status-${ENTRY_ID}`)).toHaveClass(
    /status-dot--warn/,
  );
  // 错误文案以 locale 文件为准(zh-CN settings.json models.usage.error.auth)。
  const usageLine = page.getByTestId(`settings-entry-usage-${ENTRY_ID}`);
  await expect(usageLine).toContainText("key 已失效");
  const retry = page.getByTestId(`settings-entry-usage-retry-${ENTRY_ID}`);
  await expect(retry).toBeVisible();

  // 「刷新」绕过 TTL 强制重探:点击后 model_usage_probe 调用数 +1。
  const probeCount = async () =>
    (await page.evaluate(() => window.__YH_E2E__.getInvokeLog())).filter(
      (c) => c.cmd === "model_usage_probe",
    ).length;
  const before = await probeCount();
  expect(before).toBeGreaterThan(0);
  await retry.click();
  await expect.poll(probeCount).toBe(before + 1);
});

test("17 个设置入口显示实际内容且浏览不会执行受限操作", async ({ page }) => {
  await openSettings(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  const destinations = [
    ["models", "settings-profile-list"],
    ["agents", "settings-agents"],
    ["gateway", "settings-gateway-panel"],
    ["execution", "settings-decision-layer"],
    ["search", "settings-tavily-api-key"],
    ["memory-preferences", "codex-memory-automatic"],
    ["coordination", null],
    ["proxy", "settings-proxy-enabled"],
    ["channel", "settings-channel-panel"],
    ["remote", "settings-remote-enabled"],
    ["peer", "settings-peer-enabled"],
    ["output-protection", "settings-scrub-level"],
    ["data-sharing", "settings-data-sharing-panel"],
    ["appearance-terminal", "settings-shell-path"],
    ["shortcuts", "settings-shortcuts"],
    ["account", "settings-account-logged-in"],
    ["about", "about-check-update"],
  ] as const;
  for (const [id, content] of destinations) {
    await page.getByTestId(`settings-nav-${id}`).click();
    await expect(page.getByTestId(`settings-nav-${id}`)).toHaveAttribute("aria-current", "page");
    await expect(content ? page.getByTestId(content) : page.getByRole("region", { name: "受控主动性" })).toBeVisible();
  }
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter(({ cmd }) =>
    /^(write_to_shell|terminal_write|agents_install_start|agents_model_bind|control_grant_respond|peer_grant_respond|usage_upload_enable)$/.test(cmd)))).toEqual([]);
});

test("8 个工具入口显示实际管理内容并可返回工作区", async ({ page }) => {
  await page.addInitScript(() => {
    const yh = window.__YH_E2E__;
    yh.setInvokeResult("coordination_proactivity_get", {
      revision: 0, mode: "observe", rules: [], policy_version: "a".repeat(64),
      stall_after_ms: 900000, watchdog_enabled: false, watchdog_cooldown_ms: 900000,
    });
    yh.setInvokeResult("coordination_proactivity_projects", []);
    yh.setInvokeResult("coordination_external_source_list", []);
  });
  await page.goto("/");
  await waitForBoot(page);
  const destinations = [
    ["tasks", "任务清单", "task-panel-add-input"],
    ["schedules", "定时任务", "schedule-form-prompt"],
    ["coordination-rules", "协同规则", null],
    ["memory", "记忆", "settings-memory-panel"],
    ["usage", "用量", "usage-group-by-agent"],
    ["audit", "安全审计", null],
    ["gateway-privacy", "网关隐私事件", "privacy-stats-view"],
    ["logs", "应用日志", "settings-app-log-open-folder"],
  ] as const;
  for (const [id, name, content] of destinations) {
    await page.getByTestId("app-menu-toggle").click();
    await page.getByRole("menuitem", { name, exact: true }).click();
    const tool = page.getByTestId("tool-content");
    await expect(tool).toHaveAttribute("data-tool-page", id);
    if (content) await expect(tool.getByTestId(content)).toBeVisible();
    else if (id === "audit") await expect(tool.locator(".audit-sessions")).toBeVisible();
    else await expect(tool.getByRole("button", { name: "新增规则", exact: true })).toBeVisible();
    await page.locator('[data-app-surface="tool"] .settings-return').click();
    await expect(page.getByTestId("composer-input")).toBeVisible();
  }
});

for (const locale of ["zh-CN", "en"] as const) {
  test(`${locale}: 搜索别名、无结果和清除恢复完整导航`, async ({ page }) => {
    await page.addInitScript((language) => {
      const persisted = JSON.parse(localStorage.getItem("kaya")!);
      persisted.state.locale = language;
      localStorage.setItem("kaya", JSON.stringify(persisted));
    }, locale);
    await page.goto("/");
    await waitForBoot(page);
    await page.getByTestId("settings-btn").click();
    const search = page.getByRole("searchbox");
    const aliases = locale === "zh-CN"
      ? [["代理", "proxy"], ["脱敏", "output-protection"], ["默认模型", "agents"], ["记忆", "memory-preferences"]]
      : [["proxy", "proxy"], ["redaction", "output-protection"], ["default model", "agents"], ["memory", "memory-preferences"]];
    for (const [query, target] of aliases) {
      await search.fill(query);
      await page.getByTestId(`settings-nav-${target}`).click();
      await expect(page.getByTestId(`settings-nav-${target}`)).toHaveAttribute("aria-current", "page");
    }
    await search.fill("no-such-setting-9381");
    await expect(page.getByTestId("settings-search-empty")).toHaveText(
      locale === "en" ? "No matching settings" : "没有匹配的设置");
    await expect(page.locator(".settings-nav-item")).toHaveCount(0);
    await search.fill("");
    await expect(page.locator(".settings-nav-item")).toHaveCount(17);
  });
}

test("空模型库、代理加载失败可恢复，未登录远程入口不越过权限门", async ({ page }) => {
  await page.addInitScript(() => {
    const yh = window.__YH_E2E__;
    yh.setModelLibrary([]);
    yh.setInvokeResult("auth_get_snapshot", null);
    yh.setInvokeResult("auth_check_entitlement", null);
    yh.failCommand("proxy_config_get", "synthetic-load-failed");
  });
  await openSettings(page);
  await expect(page.getByTestId("settings-profile-item-builtin")).toBeVisible();
  await expect(page.getByTestId("settings-profile-item-p_c0de0001")).toHaveCount(0);
  await expect(page.getByTestId("settings-profile-add")).toBeEnabled();
  await page.getByTestId("settings-nav-proxy").click();
  await expect(page.getByTestId("settings-proxy-load-error")).toContainText("synthetic-load-failed");
  await page.evaluate(() => window.__YH_E2E__.clearFailCommand("proxy_config_get"));
  await page.getByTestId("settings-proxy-retry").click();
  await expect(page.getByTestId("settings-proxy-enabled")).toBeEnabled();
  await page.getByTestId("settings-nav-remote").click();
  await expect(page.getByTestId("settings-remote-enabled")).toBeDisabled();
  await expect(page.getByTestId("settings-remote-login-hint")).toBeVisible();
  await expect(page.getByTestId("settings-remote-paid-hint")).toHaveCount(0);
});

async function expectNoHorizontalOverflow(page: Page) {
  expect(await page.evaluate(() => {
    const elements = [document.documentElement, document.querySelector(".settings-content")!];
    return elements.every((el) => el.scrollWidth <= el.clientWidth + 1);
  })).toBe(true);
}

test("英文长名称在 959/960/961 与手机往返保持供应商草稿和原 PTY", async ({ page }) => {
  await page.addInitScript(() => {
    const persisted = JSON.parse(localStorage.getItem("kaya")!);
    persisted.state.locale = "en";
    localStorage.setItem("kaya", JSON.stringify(persisted));
  });
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.getByTestId("composer-input").fill("Workspace draft survives every breakpoint");
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  const draft = "Development environment for international collaboration and long model provider names";
  await page.getByTestId("settings-profile-name").fill(draft);
  for (const width of [959, 960, 961, 390, 961, 960, 959, 1440]) {
    await page.setViewportSize({ width, height: 844 });
    await expect(page.getByTestId("settings-profile-name")).toHaveValue(draft);
    await expect(page.getByTestId("settings-detail-save")).toBeInViewport();
    if (width <= 960) await expect(page.getByRole("combobox", { name: "Models", exact: true })).toBeVisible();
    else await expect(page.getByTestId("settings-profile-list")).toBeVisible();
    await expectNoHorizontalOverflow(page);
  }
  await page.getByTestId("settings-close").click();
  await page.getByRole("button", { name: "Discard changes", exact: true }).click();
  await expect(page.getByTestId("composer-input")).toHaveValue("Workspace draft survives every breakpoint");
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter(({ cmd }) =>
    /^(create_shell_session|write_to_shell|terminal_write)$/.test(cmd)))).toEqual([]);
});
