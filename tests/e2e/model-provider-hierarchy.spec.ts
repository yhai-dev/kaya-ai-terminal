// 模型供应商分层(2026-10-16,spec docs/superpowers/specs/
// 2026-10-16-model-provider-hierarchy-design.md)的 e2e 收口,Task 14。
// 一条全链用例(tauri-shim 全 mock,无网络):
//   目录选择器(PresetPicker,数据 = shim 的 provider_catalog_list fixture)
//   → 选中 OpenCode Go 实例化 provider(端点预填 + models 目录快照)
//   → 输 API key、手工补 anthropic 切片(生产蒸馏里 opencode-go 是
//     openai 族、无 anthropic 端点,绑 claude-code 需要它 —— 顺带覆盖
//     「详情编辑器手工启用协议切片」路径)
//   → 保存(upsert wire 形状断言:provider 两层结构,端点不带 model)
//   → Agents「编程 Agent」tab 两级绑定 claude-code(provider→model
//     compound 值)
//   → Chat 切换器按 provider 分组选该模型,发消息,mock LLM 断言
//     llm_chat 的 wire(options.base_url / model / api_key 全部来自
//     库 provider + keychain,不跨 IPC 传错层)。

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
          chatSessionId: "s_e2e_hierarchy",
          chatSessionStartedAt: Date.now(),
          messages: [],
          // 防 boot 上推幻影:本用例不涉旧 profile 迁移。
          modelLibrarySynced: true,
          legacyChatProfiles: [],
        },
        version: 51,
      }),
    );
  });
});

test("目录加 OpenCode Go → 输 key → 绑定 claude-code → Chat 选该模型发消息", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // ── 1. 设置 → 模型 → 「+ 添加供应商」→ 目录选择器搜 opencode 选中 ──
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-add").click();
  await expect(page.getByTestId("settings-preset-picker")).toBeVisible();
  await page.getByTestId("settings-preset-search").fill("opencode");
  await page.getByTestId("settings-preset-item-opencode-go").click();

  // ── 2. 详情:目录预填(名称 / chat+openai 端点 / models 快照),输 key,
  //    手工启用 anthropic 切片(claude-code 绑定前提)────
  await expect(page.getByTestId("settings-provider-detail")).toBeVisible();
  await expect(page.getByTestId("settings-profile-name")).toHaveValue("OpenCode Go");
  await expect(page.getByTestId("settings-base-url")).toHaveValue(
    "https://opencode.ai/inference/go/openai/v1",
  );
  // 模型清单从目录快照预填(source:"auto",行级 enabled/vision)。
  await expect(page.getByTestId("settings-model-id-0")).toHaveValue("claude-haiku-5-5");
  await expect(page.getByTestId("settings-model-id-1")).toHaveValue("deepseek-v4-pro");
  // 2026-10-21 上下文窗口:目录带的窗口值预填进草稿 —— 输入框是精确
  // token 数,旁边徽标给人类可读形态(只读)。
  await expect(page.getByTestId("settings-model-context-0")).toHaveValue("262144");
  await expect(page.getByTestId("settings-model-context-readout-0")).toHaveText("256K");
  await expect(page.getByTestId("settings-model-context-1")).toHaveValue("1048576");
  await expect(page.getByTestId("settings-model-context-readout-1")).toHaveText("1M");
  await page.getByTestId("settings-api-key").fill("sk-opencode-go");
  await page.getByTestId("settings-anthropic-enabled").check();
  await page
    .getByTestId("settings-anthropic-base-url")
    .fill("https://opencode.ai/inference/go/anthropic");
  await page.getByTestId("settings-detail-save").click();

  // ── 3. upsert wire 形状断言(v2 两层:provider + models;端点不带
  //    model;preset_id 定格;id 由前端铸 p_+8hex)────
  type UpsertedProvider = {
    id: string;
    name: string;
    preset_id?: string | null;
    chat: { base_url: string; model?: string } | null;
    anthropic: { base_url: string; model?: string } | null;
    openai: { base_url: string; wire?: string } | null;
    models: Array<{ id: string; source?: string; context_window?: number }>;
  };
  let providerId = "";
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      const upsert = log.find(
        (c) =>
          c.cmd === "model_library_upsert" &&
          JSON.stringify(c.args).includes("opencode-go"),
      );
      const p = (upsert?.args as { provider?: UpsertedProvider } | undefined)
        ?.provider;
      providerId = p?.id ?? "";
      return providerId;
    })
    .not.toBe("");
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const upsert = log.find(
    (c) =>
      c.cmd === "model_library_upsert" &&
      JSON.stringify(c.args).includes("opencode-go"),
  );
  const provider = (upsert?.args as { provider: UpsertedProvider; apiKey?: string })
    .provider;
  expect(providerId).toMatch(/^p_[0-9a-f]{8}$/);
  expect(provider.preset_id).toBe("opencode-go");
  // 端点不带 model(v2 硬边界;模型在 models 清单层)。
  expect(provider.chat && "model" in provider.chat).toBe(false);
  expect(provider.anthropic?.base_url).toBe(
    "https://opencode.ai/inference/go/anthropic",
  );
  expect(provider.models.map((m) => m.id)).toEqual([
    "claude-haiku-5-5",
    "deepseek-v4-pro",
  ]);
  // 2026-10-21 上下文窗口:目录窗口值随模型行落库(token 数,不是 "256K")。
  expect(provider.models.map((m) => m.context_window)).toEqual([
    262144, 1048576,
  ]);
  // key 走 keychain(upsert 的 apiKey 参数),不落 provider 本体。
  expect((upsert?.args as { apiKey?: string }).apiKey).toBe("sk-opencode-go");
  expect(JSON.stringify(provider)).not.toContain("sk-opencode-go");

  const boundKey = `${providerId}:claude-haiku-5-5`;

  // ── 4. Agents tab:claude-code 绑定该 provider 的模型(两级 select
  //    compound 值;开关 ON = 按选中项 bind,网关未启用 → 启用确认取消,
  //    绑定保留待接入)────
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  const select = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(select).toBeVisible();
  // 两级分组:新 provider 组出现,组内模型可选(anthropic 切片已补)。
  await expect(
    page.getByTestId(`agent-gateway-model-group-claude-code-${providerId}`),
  ).toHaveAttribute("label", "OpenCode Go");
  const opt = select.locator(`option[value="${boundKey}"]`);
  await expect(opt).toBeEnabled();
  // 存量绑定是 p_c0de0001(via=false,OFF 态):改选只落本地,不发请求。
  await select.selectOption(boundKey);
  await page.getByTestId("agent-gateway-toggle-claude-code").click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await page.getByTestId("confirm-dialog-cancel").click();
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.entry_id),
    )
    .toBe(providerId);
  const boundCfg = await page.evaluate(() =>
    window.__YH_E2E__.getModelConfig("claude-code"),
  );
  expect(boundCfg?.model_id).toBe("claude-haiku-5-5");
  expect(boundCfg?.via_gateway).toBe(true);
  // 网关未启用 → Revoke 待接入(真实 base_url/key 不落 agent 配置)。
  expect(boundCfg?.base_url).toBeNull();
  // bind 调用本身只传选择(agentId + providerId + modelId),不传端点与 key。
  const bindCall = (await page.evaluate(() => window.__YH_E2E__.getInvokeLog())).find(
    (c) => c.cmd === "agents_model_bind",
  );
  expect(JSON.stringify(bindCall?.args)).toContain(`"providerId":"${providerId}"`);
  expect(JSON.stringify(bindCall?.args)).toContain('"modelId":"claude-haiku-5-5"');
  expect(JSON.stringify(bindCall?.args)).not.toContain("sk-opencode-go");

  // ── 5. Chat:保存新 provider 已把它的一号模型置为当前生效(isNewProfile
  //    语义,SettingsModels.tsx 决策 C1 同族)—— 切换器里该组在、条目带 ✓;
  //    发消息,mock LLM 断言 wire(base_url / model / key 全部来自库
  //    provider + keychain)────
  await page.keyboard.press("Escape"); // 关 Settings(Settings 的 Escape 守卫)
  await page.getByTestId("model-switcher-btn").click();
  await expect(page.getByTestId(`model-group-${providerId}`)).toContainText(
    "OpenCode Go",
  );
  await expect(page.getByTestId(`model-item-${boundKey}`)).toContainText("✓");
  await page.keyboard.press("Escape"); // 关切换器

  const composer = page.getByPlaceholder("有什么需要帮忙的吗？");
  await composer.fill("hello from hierarchy");
  await page.getByRole("button", { name: "发送" }).click();
  await expect
    .poll(async () =>
      page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length),
    )
    .toBe(1);
  const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  const options = (
    calls[0].args as { args: { options: Record<string, unknown> } }
  ).args.options;
  expect(options.use_builtin_chat).toBe(false);
  // Phase 3 Task 5 起:`provider_id` 存在 = Rust 走统一 resolver(库解析
  // endpoint + 凭据)—— 明文 api_key 与 base_url 一律不上 wire。
  // provider_id 只带 provider 段,模型走独立 model 字段(Rust
  // `provider_chat.rs::resolve_chat_target` 按库在该 provider 内校验)。
  expect(options.provider_id).toBe(providerId);
  expect(options.model).toBe("claude-haiku-5-5");
  expect(options.api_key).toBeUndefined();
  expect(options.base_url).toBeUndefined();
});
