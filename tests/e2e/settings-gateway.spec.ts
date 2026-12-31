// 模型网关 Phase 1 Settings「网关」tab e2e(2026-10-13,T14;
// 2026-12-15 收敛为内部监听常驻 + 外部客户端访问开关):
//
// 边界:e2e 跑在 Vite dev server + tauri-shim,Rust 不运行 —— 转发 /
// 令牌化 / 还原全链路已由 cargo 侧 gateway 模块测试与 wiremock 集成测试
// 覆盖(crates/kaya-core/src/gateway/)。这里锁的是 UI / 命令 wire 形状
// 与「内部常驻运行 → 外部访问启停 → sync 形态迁移 → 异常停止重试」交互流:
//   1. 默认常驻运行态:Settings → 网关 tab → 无关闭内部监听开关(无
//      settings-gateway-toggle),显示 运行中 · 端口 17333,外部访问开关
//      (settings-gateway-external-access)默认未勾选且可点击;
//   2. 开启外部访问:gateway_set_flags({args:{external_access:true}}) →
//      via=false 绑定落 Revoke;再经 per-agent 开关接入
//      (agents_model_set_via_gateway) → 该 agent 配置迁移为网关形态
//      (回环 + kaya/<slug> 别名,form="gateway");
//   3. 关闭接入:已接入 agent 关掉「经网关接入」→ via 回落 false,
//      kaya 写入的配置被撤除(Revoke:form=null;库模型不直达该 agent);
//   4. 关闭外部访问:取消 settings-gateway-external-access → 已接入(via=true)
//      的 agent 配置被撤除(form=null),内部监听仍显示运行中 · 端口;
//   5. flags wire:claude_direct / strict_unknown 开关 →
//      gateway_set_flags 的 snake_case 双包装;
//   6. owner 被异 variant 持有(§14.5):外部访问 / flags / 令牌表全部置灰
//      + 无重试按钮 + 更新后的占用提示;
//   7. 异常停止态(appGateway: false):显示「已停止」+「重试启动」按钮
//      (settings-gateway-retry),点击后调用 gateway_set_enabled({enabled:true})
//      恢复「运行中 · 端口 17333」。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

/** 面板断言一律以 locale 文件为准(public/locales/zh-CN/settings.json
 *  gateway.* / agents.gateway.*),不硬编码错文案。 */
const TXT = {
  tab: "网关",
  statusStopped: "已停止",
  retryStart: "重试启动",
  ownerBlockedHint:
    "网关正被另一个 kaya 实例(com.kaya.dev)持有；该实例退出后，此处才能接管网关与修改设置。",
  switchDoneInstant: "已切换,运行中的 agent 即时生效",
} as const;

const GATEWAY_PORT = 17333;

async function seedGatewayLocalStorage(page: Page): Promise<void> {
  // 预置 localStorage(persist key "kaya"):shellAlive / terminal.tabs /
  // truthy shell.sessionId 是 boot 时序的既有门槛,照 settings-remote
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
          // 2026-10-14 严格边界:标记统一库已上推(boot 不再跑旧 profile
          // 迁移 upsert,避免多余的写库噪音)。注意:收敛的真实触发点是
          // list / boot 对账的全量 sync(生产 `run_library_op(List)` 与
          // ReconcileRevoke;shim 的 model_library_list 同款,
          // 2026-10-15 review F1)—— shim 预置的 claude-code 存量直连配置
          // (via=false)在 boot 读库时即落 Revoke,与本旗标无关。
          modelLibrarySynced: true,
          legacyChatProfiles: [],
        },
        version: 22,
      }),
    );
  });
}

// ---------------------------------------------------------------------------
// Helper:打开 Settings 并切到「网关」tab,等面板渲染 + 首次
// gateway_get_status 落定(状态行由空串翻为有内容)。
// ---------------------------------------------------------------------------
async function openGatewayTab(page: Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  // 2026-10-12 设置页重设计:默认视口下可见的 tab 控件是左导航
  // (settings-nav-*;顶部横排仅 ≤960px 显示)。
  const tab = page.getByTestId("settings-nav-gateway");
  await expect(tab).toBeVisible();
  await expect(tab).toHaveText(TXT.tab);
  await tab.click();
  await expect(page.getByTestId("settings-gateway-panel")).toBeVisible();
  // 首次状态查询落定(expect 重试 —— 不依赖时序巧合)。
  await expect(page.getByTestId("settings-gateway-status")).not.toBeEmpty();
}

async function getInvokeLog(
  page: Page,
): Promise<Array<{ cmd: string; args: unknown }>> {
  return page.evaluate(() => window.__YH_E2E__.getInvokeLog());
}

/** shim 的 claude-code 配置快照(生产:agents_model_config_get 读配置
 *  文件 + bindings;shim:getModelConfig 直读内存态)。 */
async function claudeConfig(page: Page) {
  return page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code"));
}

async function allowExternalGatewayClients(page: Page): Promise<void> {
  const external = page.getByTestId("settings-gateway-external-access");
  await expect(external).toBeEnabled();
  await expect(external).not.toBeChecked();
  await external.check();
  await expect(external).toBeChecked();
}

/** §17.3:经 UI 把 claude-code 接入网关(Agents tab → 卡片详情 →
 *  「模型网关」卡的「经网关接入」开关,2026-10-15 UI 收敛 §20.5),
 *  等命令落定后回到网关 tab。 */
async function attachClaudeViaGateway(page: Page): Promise<void> {
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  const toggle = page.getByTestId("agent-gateway-toggle-claude-code");
  await expect(toggle).toBeVisible();
  await toggle.click();
  await page.waitForFunction(
    () =>
      window.__YH_E2E__.getInvokeLog().some(
        (c) => c.cmd === "agents_model_set_via_gateway",
      ),
    { timeout: 5_000 },
  );
  await page.getByTestId("settings-nav-gateway").click();
  await expect(page.getByTestId("settings-gateway-panel")).toBeVisible();
}

test.describe("默认常驻运行态（appGateway: true）", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
    await seedGatewayLocalStorage(page);
  });

  // ── 1. 面板渲染(默认常驻运行、外部访问未开启)───────────────────────────
  test("Settings → 网关 tab:默认常驻运行且无关闭开关,外部访问默认未勾选", async ({
    page,
  }) => {
    await openGatewayTab(page);

    await expect(page.getByTestId("settings-gateway-toggle")).toHaveCount(0);
    await expect(page.getByTestId("settings-gateway-retry")).toHaveCount(0);
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );
    const external = page.getByTestId("settings-gateway-external-access");
    await expect(external).toBeEnabled();
    await expect(external).not.toBeChecked();
    // 网关页保留接入 flag 与命中计数，保护配置归到输出保护。
    await expect(page.getByTestId("settings-gateway-claude-direct")).toBeEnabled();
    await expect(page.getByTestId("settings-gateway-counters")).toBeVisible();
    await expect(page.getByTestId("settings-gateway-blocked-hint")).toHaveCount(0);

    await page.getByTestId("settings-nav-output-protection").click();
    const scrubSelect = page.getByTestId("settings-gateway-scrub-level");
    await expect(scrubSelect).toBeVisible();
    await expect(scrubSelect).toHaveValue("strict");
    await expect(page.getByTestId("settings-gateway-strict-unknown")).toBeEnabled();
    // 用户令牌表编辑器(§14.4):新增/保存控件在(初始为空表,保存未 dirty
    // 时禁用)。
    await expect(page.getByTestId("settings-token-map-add")).toBeEnabled();
    await expect(page.getByTestId("settings-token-map-save")).toBeDisabled();
    // 未持有冲突时不渲染占用提示。
    await expect(page.getByTestId("settings-gateway-blocked-hint")).toHaveCount(0);
  });

  // ── 2. 开启外部访问:状态运行中 · 端口;via=false 绑定落 Revoke,接入后迁移为网关形态 ─
  test("开启外部访问 → 未接入绑定落 Revoke,接入后迁移为网关形态", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await allowExternalGatewayClients(page);

    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "gateway_set_flags"),
      { timeout: 5_000 },
    );
    const enableExternalCall = (await getInvokeLog(page)).find(
      (c) => c.cmd === "gateway_set_flags",
    );
    expect(enableExternalCall?.args).toEqual({ args: { external_access: true } });
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );

    // 严格边界(2026-10-14;2026-10-15 review F1):启用外部访问触发全量收敛
    // (生产 `sync_all_after_toggle`)—— shim 预置 claude-code 绑定 p_c0de0001
    // (via=false,回填口径),其 kaya 托管配置被当场撤除(Revoke;真实 base_url
    // 不再出现于 agent 配置)。绑定与「未接入」意图保留。
    const directCfg = await claudeConfig(page);
    expect(directCfg?.entry_id).toBe("p_c0de0001");
    expect(directCfg?.via_gateway).toBe(false);
    expect(directCfg?.form).toBeNull();
    expect(directCfg?.base_url).toBeNull();
    expect(directCfg?.model).toBeNull();
    expect(directCfg?.has_api_key).toBe(false);

    // §17.3:per-agent 开关接入 → 该 agent 配置迁移为网关形态(回环 +
    // kaya/<slug> 别名 + 占位 token);wire 是顶层 camelCase。
    await attachClaudeViaGateway(page);
    const attachCall = (await getInvokeLog(page)).find(
      (c) => c.cmd === "agents_model_set_via_gateway",
    );
    expect(attachCall?.args).toEqual({ agentId: "claude-code", viaGateway: true });
    const cfg = await claudeConfig(page);
    expect(cfg?.via_gateway).toBe(true);
    expect(cfg?.base_url).toBe(`http://127.0.0.1:${GATEWAY_PORT}`);
    expect(cfg?.model).toBe("kaya/p_c0de0001");
    expect(cfg?.has_api_key).toBe(true);
    expect(cfg?.form).toBe("gateway");

    // 后端不可关闭语义镜像:直接调用 gateway_set_enabled(false) 抛出 gateway_always_on。
    const disableErr = await page.evaluate(async () => {
      const t = (
        window as unknown as {
          __TAURI_INTERNALS__: {
            invoke(cmd: string, args?: unknown): Promise<unknown>;
          };
        }
      ).__TAURI_INTERNALS__;
      try {
        await t.invoke("gateway_set_enabled", { args: { enabled: false } });
        return null;
      } catch (e) {
        return e instanceof Error ? e.message : String(e);
      }
    });
    expect(disableErr).toBe("gateway_always_on");
  });

  // ── 3. 关闭接入:via 回落 false,kaya 配置被撤除(严格边界 Revoke)──────
  test("接入中的 agent 关闭「经网关接入」→ via 回落 false,kaya 配置被撤除", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await allowExternalGatewayClients(page);
    // 先接入(via=true,网关形态)再关闭 —— 验证严格边界语义:「关闭接入 =
    // 撤除 kaya 写入的配置」(直连形态消失,库模型不直达该 agent)。
    await attachClaudeViaGateway(page);
    expect((await claudeConfig(page))?.form).toBe("gateway");

    // 切「编程 Agent」tab,把 claude-code 的「经网关接入」开关关掉。
    await page.getByTestId("settings-nav-agents").click();
    await page.getByTestId("agent-card-claude-code").click();
    await page.getByTestId("agent-gateway-toggle-claude-code").click();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some(
          (c) =>
            c.cmd === "agents_model_set_via_gateway" &&
            (c.args as { viaGateway?: boolean }).viaGateway === false,
        ),
      { timeout: 5_000 },
    );

    // toast 说「已断开接入,kaya 写入的配置已撤除」(不再是「切回直连」)。
    await expect(page.getByText(/已断开接入.*撤除/)).toBeVisible({ timeout: 5_000 });
    const cfg = await claudeConfig(page);
    // 绑定保留(via=false = 「不接入」意图),kaya 托管配置被撤除(Revoke)。
    expect(cfg?.entry_id).toBe("p_c0de0001");
    expect(cfg?.via_gateway).toBe(false);
    expect(cfg?.form).toBeNull();
    expect(cfg?.base_url).toBeNull();
    expect(cfg?.model).toBeNull();
    expect(cfg?.has_api_key).toBe(false);
  });

  // ── 4. 关闭外部访问:Agent 托管配置撤除,内部监听保持运行 ──────────────
  test("关闭外部访问 → 已接入 agent 的 kaya 配置被撤除(form=null),内部监听仍显示运行中", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await allowExternalGatewayClients(page);
    // §17.3:先接入(via=true)才有网关形态可撤除(预置的 via=false 绑定
    // 在 boot 收敛后已是 Revoke,无配置可撤)。
    await attachClaudeViaGateway(page);
    // 确认已处于网关形态再关(撤除断言的前提)。
    expect((await claudeConfig(page))?.form).toBe("gateway");

    const external = page.getByTestId("settings-gateway-external-access");
    await external.uncheck();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some(
          (c) =>
            c.cmd === "gateway_set_flags" &&
            (c.args as { args?: { external_access?: boolean } }).args?.external_access === false,
        ),
      { timeout: 5_000 },
    );

    await expect(external).not.toBeChecked();
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );
    await expect(page.getByTestId("settings-gateway-retry")).toHaveCount(0);
    // 严格边界:关闭外部访问 → kaya 写给外部 Agent 的配置一律撤除(Revoke),
    // 绑定与 via=true 意图保留,重新开启外部访问后自愈回网关形态。
    const cfg = await claudeConfig(page);
    expect(cfg?.form).toBeNull();
    expect(cfg?.base_url).toBeNull();
    expect(cfg?.model).toBeNull();
    expect(cfg?.has_api_key).toBe(false);
    expect(cfg?.via_gateway).toBe(true);
  });

  // ── 4.5 外部访问启用中换默认模型 → bind 默认 via=true 直接落网关形态 +
  //     即时生效 toast(2026-10-15 review F3;不弹「现在启用网关?」确认)──
  test("外部访问启用中换默认模型 → 直接落网关形态 + 即时生效 toast(不弹启用确认)", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await allowExternalGatewayClients(page);

    // claude-code 预置绑定 p_c0de0001(boot 收敛后 via=false、Revoke);在 Agents
    // tab 先开「经网关接入」(已绑定 → set_via_gateway(true),网关已在跑 →
    // 直接接入 p_c0de0001,无启用确认流),再把默认模型 select 切到 p_c0de0002 —— 开关 ON 态
    // 变更立即 bind,收敛直接写网关形态(回环 + kaya/p_c0de0002 别名 + 占位 token)。
    await page.getByTestId("settings-nav-agents").click();
    await page.getByTestId("agent-card-claude-code").click();
    const agentToggle = page.getByTestId("agent-gateway-toggle-claude-code");
    await expect(agentToggle).toBeVisible();
    await agentToggle.click();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some(
          (c) => c.cmd === "agents_model_set_via_gateway",
        ),
      { timeout: 5_000 },
    );
    await expect(agentToggle).toBeChecked();
    const select = page.getByTestId("agent-gateway-model-select-claude-code");
    // v2(2026-10-16):select 值为 `<provider_id>:<model_id>` compound。
    await expect(select).toHaveValue("p_c0de0001:deepseek-v4-flash");
    await select.selectOption("p_c0de0002:kimi-k2-0905-preview");
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some(
          (c) =>
            c.cmd === "agents_model_bind" &&
            JSON.stringify(c.args).includes('"providerId":"p_c0de0002"') &&
            JSON.stringify(c.args).includes('"modelId":"kimi-k2-0905-preview"'),
        ),
      { timeout: 5_000 },
    );
    // 即时生效 toast(文案以 locale 为准);全程不弹「现在启用网关?」确认。
    await expect(page.getByText(/已切换.*即时生效/)).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("confirm-dialog")).toHaveCount(0);
    const cfg = await claudeConfig(page);
    expect(cfg?.entry_id).toBe("p_c0de0002");
    expect(cfg?.via_gateway).toBe(true);
    expect(cfg?.form).toBe("gateway");
    expect(cfg?.base_url).toBe(`http://127.0.0.1:${GATEWAY_PORT}`);
    expect(cfg?.model).toBe("kaya/p_c0de0002");
    expect(cfg?.has_api_key).toBe(true);
  });

  // ── 5. flags wire:claude_direct / strict_unknown 双包装 snake_case ─────
  test("flags 开关 → gateway_set_flags({args:{...}}) + status 回传更新", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await page.getByTestId("settings-gateway-claude-direct").click();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "gateway_set_flags"),
      { timeout: 5_000 },
    );
    let call = (await getInvokeLog(page)).find((c) => c.cmd === "gateway_set_flags");
    expect(call?.args).toEqual({ args: { claude_direct: true } });
    await expect(page.getByTestId("settings-gateway-claude-direct")).toBeChecked();

    await page.getByTestId("settings-nav-output-protection").click();
    await page.getByTestId("settings-gateway-strict-unknown").click();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().filter(
          (c) => c.cmd === "gateway_set_flags",
        ).length >= 2,
      { timeout: 5_000 },
    );
    call = (await getInvokeLog(page))
      .filter((c) => c.cmd === "gateway_set_flags")
      .at(-1);
    // 只传要改的 flag(undefined 不进 payload,与 src/lib/gateway.ts 同口径)。
    expect(call?.args).toEqual({ args: { strict_unknown: true } });
    await expect(page.getByTestId("settings-gateway-strict-unknown")).toBeChecked();
  });

  // ── 6.5 keyless 绑定撤除(复审 Important-5 的 shim 镜像;agent-52
  //     Minor-2 补 e2e;严格边界:无 key → Revoke)──────────────────────────
  test("条目 key 被清 → 已接入 agent 的 kaya 配置被撤除;补回 key 自愈回网关形态", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await allowExternalGatewayClients(page);
    // §17.3:先接入(via=true)才走网关形态(via=false 绑定收敛后落 Revoke,
    // 无 kaya 配置)。
    await attachClaudeViaGateway(page);
    expect((await claudeConfig(page))?.form).toBe("gateway");

    // 清掉 p_c0de0001 的 key(生产路径:Settings「模型」tab 清 key →
    // model_library_upsert(clear_api_key)→ sync 收敛;shim 同款 handler
    // 删伪 keychain 并跑 syncBoundAgents)。直调 invoke 同 debug-capture 先例。
    const upsertP1 = (apiKey: string | null, clearApiKey: boolean) =>
      page.evaluate(
        async ([k, clear]) => {
          const t = (
            window as unknown as {
              __TAURI_INTERNALS__: {
                invoke(cmd: string, args?: unknown): Promise<unknown>;
              };
            }
          ).__TAURI_INTERNALS__;
          // v2(2026-10-16):upsert 入参是 provider(端点不带 model,
          // 模型在 models 清单层)。
          const current = await t.invoke("model_library_editor_get", { providerId: "p_c0de0001" }) as { revision: string };
          return t.invoke("model_library_upsert", {
            edit: { kind: "update", expected_revision: current.revision, restore_model_ids: [] },
            provider: {
              id: "p_c0de0001",
              name: "DeepSeek",
              chat: {
                base_url: "https://api.deepseek.com/v1",
                reasoning_model: "deepseek-v4-flash",
                thinking: "on",
                max_context_messages: 50,
              },
              anthropic: {
                base_url: "https://api.deepseek.com/v1",
              },
              openai: {
                base_url: "https://api.deepseek.com/v1",
              },
              models: [{ id: "deepseek-v4-flash" }],
            },
            apiKey: k,
            clearApiKey: clear,
          });
        },
        [apiKey, clearApiKey] as const,
      );
    await upsertP1(null, true);

    // Important-5 + 严格边界:无 key 绑定落 Revoke(网关没有 key 可注入,
    // 占位 token 只会顶掉 agent 自身的 OAuth 回落)→ kaya 配置撤除,
    // agent 回落自身认证;绑定与 via=true 接入意图保留。
    const cfg = await claudeConfig(page);
    expect(cfg?.form).toBeNull();
    expect(cfg?.base_url).toBeNull();
    expect(cfg?.model).toBeNull();
    expect(cfg?.has_api_key).toBe(false);
    expect(cfg?.via_gateway).toBe(true);

    // 补回 key → 下一轮收敛自愈回网关形态。
    await upsertP1("sk-e2e-1", false);
    const back = await claudeConfig(page);
    expect(back?.form).toBe("gateway");
    expect(back?.base_url).toBe(`http://127.0.0.1:${GATEWAY_PORT}`);
    expect(back?.model).toBe("kaya/p_c0de0001");
  });

  // ── 6.6 §17.5 冲突徽标 + 重新接入(2026-10-14,Phase 1.5 T3)────────────
  test("已接入 agent 配置被外部改动 →「外部已修改」徽标;重新接入回网关形态", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await allowExternalGatewayClients(page);
    await attachClaudeViaGateway(page);
    expect((await claudeConfig(page))?.form).toBe("gateway");

    // 模拟外部改动(生产:sync 裁决记 drift_conflict warn,status 只读复算
    // 亮徽标;shim:setModelConfig 注入冲突标记,等效 Rust 回传)。
    await page.evaluate(() =>
      window.__YH_E2E__.setModelConfig("claude-code", { drift_conflict: true }),
    );
    await page.getByTestId("settings-nav-agents").click();
    await page.getByTestId("agent-card-claude-code").click();
    // 徽标(文案以 locale 为准,不硬编码错文案)。
    await expect(
      page.getByTestId("agent-gateway-conflict-claude-code"),
    ).toBeVisible();

    // 「重新接入」= agents_model_set_via_gateway(true) → force 重写期望形态,
    // 徽标消失、配置回网关形态。
    await page.getByTestId("agent-gateway-reattach-claude-code").click();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some(
          (c) =>
            c.cmd === "agents_model_set_via_gateway" &&
            (c.args as { viaGateway?: boolean }).viaGateway === true,
        ),
      { timeout: 5_000 },
    );
    const cfg = await claudeConfig(page);
    expect(cfg?.drift_conflict).toBe(false);
    expect(cfg?.form).toBe("gateway");
    expect(cfg?.model).toBe("kaya/p_c0de0001");
  });

  // ── 6. owner 被异 variant 持有(§14.5):全部写操作置灰 + 无重试按钮 ────────
  test("blocked_by 非空:外部访问 / flags / 令牌表全部置灰 + 占用提示", async ({
    page,
  }) => {
    await page.addInitScript(() => {
      (
        window as unknown as {
          __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
        }
      ).__YH_E2E__.setInvokeResult("gateway_get_status", {
        enabled: false,
        app_enabled: true,
        running: false,
        port: null,
        blocked_by: "com.kaya.dev",
        claude_direct: false,
        strict_unknown: false,
        scrub_level: "strict",
        tokenized_requests: 0,
        warned_events: 0,
        unknown_paths: 0,
      });
    });
    await openGatewayTab(page);

    await expect(page.getByTestId("settings-gateway-toggle")).toHaveCount(0);
    await expect(page.getByTestId("settings-gateway-retry")).toHaveCount(0);
    await expect(page.getByTestId("settings-gateway-external-access")).toBeDisabled();
    await expect(page.getByTestId("settings-gateway-claude-direct")).toBeDisabled();
    // 占用提示(状态行 + hint 双处)。
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      "被 com.kaya.dev 占用",
    );
    await expect(page.getByTestId("settings-gateway-blocked-hint")).toHaveText(
      TXT.ownerBlockedHint,
    );
    await page.getByTestId("settings-nav-output-protection").click();
    await expect(page.getByTestId("settings-gateway-strict-unknown")).toBeDisabled();
    await expect(page.getByTestId("settings-token-map-add")).toBeDisabled();
    await expect(page.getByTestId("settings-gateway-blocked-hint")).toHaveText(
      TXT.ownerBlockedHint,
    );
  });

  // ─── 2026-10-19 全量目录 Task 16/17 e2e:网关模型目录只读区块 ────────────
  // spec §14.3:目录区块显示全量模型、不可用原因、适配徽标;外部访问未开启时
  // 目录仍展示模型库并标注「网关未启用」。裸模型名 400 是 Rust 网关行为
  // (wiremock 集成测试覆盖,见 crates/kaya-core/tests/gateway_internal_requests.rs),
  // e2e 不 mock 网关内部选路 —— 这里锁的是目录投影的 UI 面。

  test("网关目录区块:全量模型分组 + 协议/适配/凭据徽标(外部访问启用态)", async ({
    page,
  }) => {
    await openGatewayTab(page);
    // 开启外部访问 → status.catalog 由 shim 从库现算(16 字段行)。
    await allowExternalGatewayClients(page);
    await expect(page.getByTestId("settings-gateway-catalog")).toBeVisible();
    // 「网关未启用」标注消失。
    await expect(page.getByTestId("settings-gateway-catalog-off")).toHaveCount(0);

    // 三个 fixture provider 各自成组(库 × 快照合并,行 = provider × model)。
    await expect(
      page.getByTestId("settings-gateway-catalog-group-p_c0de0001"),
    ).toHaveText("DeepSeek");
    await expect(
      page.getByTestId("settings-gateway-catalog-group-p_c0de0002"),
    ).toHaveText("Moonshot");
    await expect(
      page.getByTestId("settings-gateway-catalog-group-p_c0de0003"),
    ).toHaveText("OpenAI");

    // DeepSeek 行:anthropic + chat 切片 + **适配徽标**(openai 端点无 wire
    // 声明 = chat 原生,Responses 切片由 Chat 上游适配而来)+ 凭据就绪
    // (fixture keychain 有 key)。
    const deepseekRow = page.getByTestId(
      "settings-gateway-catalog-row-p_c0de0001:deepseek-v4-flash",
    );
    await expect(deepseekRow).toContainText("Anthropic");
    await expect(deepseekRow).toContainText("Chat");
    await expect(deepseekRow).toContainText("Responses");
    await expect(deepseekRow).toContainText("Responses→Chat");
    await expect(deepseekRow).toContainText("凭据就绪");
    await expect(deepseekRow).toContainText("kaya/p_c0de0001");

    // OpenAI 行:wire=both → 原生 Chat + Responses 双切片,无适配徽标。
    const openaiRow = page.getByTestId(
      "settings-gateway-catalog-row-p_c0de0003:gpt-4o-mini",
    );
    await expect(openaiRow).toContainText("Chat");
    await expect(openaiRow).toContainText("Responses");
    await expect(openaiRow).not.toContainText("Responses→Chat");

    // 「可服务 agent」标签:行协议切片 × 四家 agent 的笛卡尔投影。
    await expect(
      page.getByTestId("settings-gateway-catalog-agents-p_c0de0001:deepseek-v4-flash"),
    ).toContainText("claude-code");
  });

  test("网关目录区块:内部运行但外部访问未开启时仍展示模型库全量并标注「外部访问未开启」", async ({
    page,
  }) => {
    await openGatewayTab(page);
    // 内部常驻监听运行中、外部访问默认未开启态:目录仍渲染(行来自库侧投影),区分提示外部访问未开启。
    await expect(page.getByTestId("settings-gateway-catalog-off")).toBeVisible();
    await expect(page.getByTestId("settings-gateway-catalog-off")).toContainText(
      "外部访问未开启",
    );
    await expect(
      page.getByTestId("settings-gateway-catalog-off"),
    ).not.toContainText("网关未启用");
    await expect(
      page.getByTestId("settings-gateway-catalog-group-p_c0de0001"),
    ).toHaveText("DeepSeek");
    const deepseekRow = page.getByTestId(
      "settings-gateway-catalog-row-p_c0de0001:deepseek-v4-flash",
    );
    await expect(deepseekRow).toContainText("kaya/p_c0de0001");
    // 外部访问未开启时凭据就绪状态未知 → 不按缺凭据灰显、也不展示「凭据就绪」徽标
    // (gatewayLive=false 时徽标不渲染)。
    await expect(deepseekRow).not.toContainText("凭据就绪");
  });
});

test.describe("异常停止态恢复（appGateway: false）", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page, { appGateway: false });
    await seedGatewayLocalStorage(page);
  });

  test("异常停止态显示已停止与重试启动按钮,点击重试恢复运行中 · 端口 17333", async ({
    page,
  }) => {
    await openGatewayTab(page);

    await expect(page.getByTestId("settings-gateway-toggle")).toHaveCount(0);
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      TXT.statusStopped,
    );
    await expect(page.getByTestId("settings-gateway-catalog-off")).toContainText(
      "网关未启用",
    );
    const retryBtn = page.getByTestId("settings-gateway-retry");
    await expect(retryBtn).toBeVisible();
    await expect(retryBtn).toBeEnabled();
    await expect(retryBtn).toHaveText(TXT.retryStart);
    const external = page.getByTestId("settings-gateway-external-access");
    await expect(external).toBeEnabled();
    await expect(external).not.toBeChecked();

    await retryBtn.click();
    await page.waitForFunction(
      () =>
        window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "gateway_set_enabled"),
      { timeout: 5_000 },
    );
    const retryCall = (await getInvokeLog(page)).find(
      (c) => c.cmd === "gateway_set_enabled",
    );
    expect(retryCall?.args).toEqual({ args: { enabled: true } });

    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );
    await expect(page.getByTestId("settings-gateway-retry")).toHaveCount(0);
    // 重试仅恢复内部常驻监听，不会顺带开放外部访问；目录提示同步切换为外部访问未开启。
    await expect(external).not.toBeChecked();
    await expect(page.getByTestId("settings-gateway-catalog-off")).toContainText(
      "外部访问未开启",
    );
    await expect(
      page.getByTestId("settings-gateway-catalog-off"),
    ).not.toContainText("网关未启用");
  });

  test("异常停止态直接勾选外部访问自动恢复内部监听并开启外部访问", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      TXT.statusStopped,
    );
    await allowExternalGatewayClients(page);
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );
    await expect(page.getByTestId("settings-gateway-retry")).toHaveCount(0);
  });

  test("从网关页重试启动后返回执行设置显示 Codex 版本和域容量", async ({
    page,
  }) => {
    await openGatewayTab(page);
    await page.getByTestId("settings-nav-execution").click();
    const status = page.getByTestId("settings-codex-runtime-status");
    await expect(status).toHaveAttribute("data-status-code", "gateway_unavailable");
    await page.getByTestId("settings-codex-open-gateway").click();
    await expect(page.getByTestId("settings-gateway-panel")).toBeVisible();
    await page.getByTestId("settings-gateway-retry").click();
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );
    await page.getByTestId("settings-nav-execution").click();
    await expect(status).toHaveAttribute("data-status-code", "ready");
    await expect(status).toContainText("0.177.1");
    await expect(status).toContainText(/0\s*\/\s*4/);
  });
});

test.describe("异常停止自愈、兼容分级、owner 冲突与切换预检契约（AA15）", () => {
  test("停止态关闭外部访问持久化 enabled=false 并自愈内部监听，且模型库 Limited / 模型级 protocols / 本地免 key 兼容矩阵对齐生产", async ({
    page,
  }) => {
    await installTauriShim(page, { appGateway: false, externalGateway: true });
    await seedGatewayLocalStorage(page);
    await openGatewayTab(page);
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(TXT.statusStopped);
    const external = page.getByTestId("settings-gateway-external-access");
    await expect(external).toBeChecked();

    await external.click();
    await expect(external).not.toBeChecked();
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(
      `运行中 · 端口 ${GATEWAY_PORT}`,
    );

    const compatAndSwitch = await page.evaluate(async () => {
      const inv = (window as unknown as {
        __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
      }).__TAURI_INTERNALS__.invoke;
      // 注入双端点供应商（含 Limited chat 模型与仅 anthropic 协议模型）及本地回环免 key 供应商
      await inv("model_library_upsert", {
        provider: {
          id: "p_dual_aa15",
          name: "Dual Provider AA15",
          anthropic: { base_url: "https://api.anthropic.example/v1", enabled: true },
          openai: { base_url: "https://api.openai-chat.example/v1", enabled: true, wire: "chat" },
          chat: null,
          models: [
            { id: "chat-adapted-m1", enabled: true, protocols: ["openai"] },
            { id: "claude-only-m2", enabled: true, protocols: ["anthropic"] },
          ],
        },
        apiKey: "sk-synthetic-test-key",
        edit: { kind: "create" },
      });
      await inv("model_library_upsert", {
        provider: {
          id: "p_local_aa15",
          name: "Local Ollama AA15",
          anthropic: null,
          openai: { base_url: "http://127.0.0.1:11434/v1", enabled: true, wire: "chat" },
          chat: null,
          models: [{ id: "qwen2.5-coder", enabled: true, protocols: [] }],
        },
        apiKey: null,
        edit: { kind: "create" },
      });
      await inv("model_library_upsert", {
        provider: {
          id: "p_loopback2_aa15",
          name: "Loopback 127.0.0.2 AA15",
          anthropic: null,
          openai: { base_url: "http://127.0.0.2:11434/v1", enabled: true, wire: "chat" },
          chat: null,
          models: [{ id: "llama3.2", enabled: true, protocols: [] }],
        },
        apiKey: null,
        edit: { kind: "create" },
      });
      await inv("model_library_upsert", {
        provider: {
          id: "p_sublocalhost_aa15",
          name: "Subdomain Localhost AA15",
          anthropic: null,
          openai: { base_url: "http://dev.localhost:11434/v1", enabled: true, wire: "chat" },
          chat: null,
          models: [{ id: "mistral-local", enabled: true, protocols: [] }],
        },
        apiKey: null,
        edit: { kind: "create" },
      });
      const compat = (await inv("codex_runtime_model_compatibility")) as Array<{
        provider_id: string;
        model_id: string;
        is_builtin: boolean;
        status: string;
        reason_code: string;
        usable_in_codex: boolean;
      }>;
      const builtinEntry = compat.find((row) => row.is_builtin);
      const libraryLimited = compat.find((row) => row.provider_id === "p_dual_aa15" && row.model_id === "chat-adapted-m1");
      const dualAnthropicOnly = compat.find((row) => row.provider_id === "p_dual_aa15" && row.model_id === "claude-only-m2");
      const localKeyless = compat.find((row) => row.provider_id === "p_local_aa15" && row.model_id === "qwen2.5-coder");
      const localLoopback2 = compat.find((row) => row.provider_id === "p_loopback2_aa15" && row.model_id === "llama3.2");
      const localSubdomain = compat.find((row) => row.provider_id === "p_sublocalhost_aa15" && row.model_id === "mistral-local");

      await inv("codex_runtime_prepare_switch", {
        args: {
          target_runtime: "codex",
          validate_only: true,
          target_model: { builtin: false, provider_id: "BUILTIN", model_id: "kimi-k2" },
        },
      });
      await inv("codex_runtime_prepare_switch", {
        args: {
          target_runtime: "codex",
          validate_only: true,
          target_model: { builtin: false, provider_id: "__kaya_builtin__", model_id: "" },
        },
      });
      const builtinAliasesAccepted = true;

      let invalidEmbeddedRejected = false;
      try {
        await inv("codex_runtime_prepare_switch", {
          args: {
            target_runtime: "codex",
            validate_only: true,
            target_model: {
              builtin: true,
              provider_id: "builtin",
              model_id: "vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            },
          },
        });
      } catch (err) {
        invalidEmbeddedRejected = String(err).includes("invalid_builtin_model");
      }

      let nonCodexRejected = false;
      try {
        await inv("codex_runtime_prepare_switch", {
          args: {
            target_runtime: "kaya",
            validate_only: true,
            target_model: { builtin: true, provider_id: "builtin", model_id: "" },
          },
        });
      } catch (err) {
        nonCodexRejected = String(err).includes("invalid_runtime");
      }

      let missingTargetRejected = false;
      try {
        await inv("codex_runtime_prepare_switch", {
          args: { target_runtime: "codex", validate_only: true },
        });
      } catch (err) {
        missingTargetRejected = String(err).includes("provider_required");
      }

      return {
        builtinEntry,
        libraryLimited,
        dualAnthropicOnly,
        localKeyless,
        localLoopback2,
        localSubdomain,
        builtinAliasesAccepted,
        invalidEmbeddedRejected,
        nonCodexRejected,
        missingTargetRejected,
      };
    });
    expect(compatAndSwitch.builtinEntry).toEqual({
      provider_id: "builtin",
      model_id: "",
      is_builtin: true,
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    });
    expect(compatAndSwitch.libraryLimited).toEqual({
      provider_id: "p_dual_aa15",
      model_id: "chat-adapted-m1",
      is_builtin: false,
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    });
    expect(compatAndSwitch.dualAnthropicOnly).toEqual({
      provider_id: "p_dual_aa15",
      model_id: "claude-only-m2",
      is_builtin: false,
      status: "unsupported",
      reason_code: "anthropic_only_unsupported",
      usable_in_codex: false,
    });
    expect(compatAndSwitch.localKeyless).toEqual({
      provider_id: "p_local_aa15",
      model_id: "qwen2.5-coder",
      is_builtin: false,
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    });
    expect(compatAndSwitch.localLoopback2).toMatchObject({
      provider_id: "p_loopback2_aa15",
      model_id: "llama3.2",
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    });
    expect(compatAndSwitch.localSubdomain).toMatchObject({
      provider_id: "p_sublocalhost_aa15",
      model_id: "mistral-local",
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    });
    expect(compatAndSwitch.builtinAliasesAccepted).toBe(true);
    expect(compatAndSwitch.invalidEmbeddedRejected).toBe(true);
    expect(compatAndSwitch.nonCodexRejected).toBe(true);
    expect(compatAndSwitch.missingTargetRejected).toBe(true);
  });

  test("停止态下由模型切换预检自身触发内部常驻监听自愈，保持外部访问关闭", async ({ page }) => {
    await installTauriShim(page, { appGateway: false, externalGateway: false });
    await seedGatewayLocalStorage(page);
    await openGatewayTab(page);
    await expect(page.getByTestId("settings-gateway-status")).toHaveText(TXT.statusStopped);

    const statusAfterSwitch = await page.evaluate(async () => {
      const inv = (window as unknown as {
        __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
      }).__TAURI_INTERNALS__.invoke;
      await inv("codex_runtime_prepare_switch", {
        args: {
          target_runtime: "codex",
          validate_only: true,
          target_model: { builtin: true, provider_id: "builtin", model_id: "kimi-k2" },
        },
      });
      return (await inv("gateway_get_status")) as {
        enabled: boolean;
        app_enabled: boolean;
        running: boolean;
        port: number | null;
      };
    });
    expect(statusAfterSwitch).toMatchObject({
      enabled: false,
      app_enabled: true,
      running: true,
      port: GATEWAY_PORT,
    });
  });

  test("内置切换预检遇到 owner 冲突（blocked_by）时失败关闭并返回 gateway_owner_blocked", async ({
    page,
  }) => {
    await installTauriShim(page, {
      appGateway: false,
      externalGateway: false,
      gatewayBlockedBy: "com.kaya.dev",
    });
    await seedGatewayLocalStorage(page);
    await openGatewayTab(page);

    const blockedErr = await page.evaluate(async () => {
      const inv = (window as unknown as {
        __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
      }).__TAURI_INTERNALS__.invoke;
      try {
        await inv("codex_runtime_prepare_switch", {
          args: {
            target_runtime: "codex",
            validate_only: true,
            target_model: { builtin: true, provider_id: "builtin", model_id: "" },
          },
        });
        return "unexpected_ok";
      } catch (err) {
        return String(err);
      }
    });
    expect(blockedErr).toContain("gateway_owner_blocked:com.kaya.dev");
  });
});
