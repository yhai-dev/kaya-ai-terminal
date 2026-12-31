// 统一模型库(2026-09-10 Task 5;2026-10-16 供应商分层 Task 14 换 v2):
// Chat 与 Agents 同源读取的 e2e 覆盖。
//
// shim 侧 modelLibraryStore 预置 p_c0de0001/p_c0de0002/p_c0de0003(见 helpers/tauri-shim.ts):
//   p_c0de0001 = chat + anthropic + openai 三端点齐备,models: [deepseek-v4-flash]。
//   p_c0de0002 = 无 chat 端点、有 openai 端点 → Chat 侧按 openai 回退仍可聊。
//   p_c0de0003 = 仅 openai 端点 → Agents 侧「协议不符禁用」用。
// v2 起 Chat profile 的 id 编码为 `<provider_id>:<model_id>` compound,
// ModelSwitcher 按 provider 分组(组头 testid `model-group-<p_id>`)。
//
// 两个价值点:
//   1. 旧 chat profile(v42 形态)启动一次性上推统一库 + 旗标落盘;
//   2. Chat 的模型列表直接来自统一库(含 openai 回退),切换后 payload 跟随。
//
// ⚠️ 种子里的 profile id 必须是真的 `^m_[0-9a-f]{8}$` 形状(这里是
// m_5eed0001)。R11 评审教训:早先种了一个不合形状的 id,于是上推走的是
// 「id 非法被拒」那条分支,把「客户端自带 id 但库里还没有 → 直接报错」这个
// 真 blocker(Settings 保存必失败、迁移永远失败)整条掩盖掉了。
// v2 起上推不再沿用旧 m_ id(定格进 provider.legacy_entry_id,id 置空由
// Rust 铸 p_ id;shim 侧铸 e2e-N);shim 的 model_library_upsert 采纳未知
// id 的行为与 Rust 侧 R11 语义对齐。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

type PersistedState = {
  modelLibrarySynced?: boolean;
  modelProfiles?: unknown;
  legacyChatProfiles?: unknown;
  activeModelId?: string;
};

async function readPersisted(page: import("@playwright/test").Page) {
  return page.evaluate<PersistedState | null>(() => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return null;
    try {
      const parsed = JSON.parse(raw) as { state?: PersistedState };
      return parsed.state ?? null;
    } catch {
      return null;
    }
  });
}

/** v42 形态种子:llm 快照 + 已持久化的 modelProfiles(含 byok 条目)。 */
const SEED_V42 = {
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
    modelProfiles: [
      {
        id: "builtin",
        kind: "builtin",
        name: "",
        baseUrl: "",
        model: "",
        reasoningModel: "",
        thinking: true,
        maxContextMessages: 50,
      },
      {
        id: "m_5eed0001",
        kind: "byok",
        name: "Seed DeepSeek",
        baseUrl: "https://api.seed.example/v1",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-v4-flash",
        thinking: false,
        maxContextMessages: 40,
      },
    ],
    activeModelId: "m_5eed0001",
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    scrubLevel: "aggressive",
    chatSessionId: "s_e2e_lib",
    chatSessionStartedAt: Date.now(),
    messages: [],
  },
  version: 42,
};

test("旧 v42 chat profile 启动上推统一库,旗标落盘且镜像移出 localStorage", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 1. 上推:model_library_upsert 携带 seed 条目转化出的 provider(v2:
  //    id 置空由 Rust 铸 p_ id,旧 id 定格进 legacy_entry_id;chat 切片
  //    不带 model,模型进 models 清单);
  //    未标记 legacyKeyFallback 的条目 apiKey 传 null(不碰 keychain)。
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const upsert = log.find((c) => c.cmd === "model_library_upsert");
  expect(upsert).toBeTruthy();
  const args = upsert?.args as {
    provider: {
      id: string;
      legacy_entry_id?: string | null;
      chat: { base_url: string; model?: string } | null;
      models: Array<{ id: string }>;
    };
    apiKey: string | null;
  };
  expect(args.provider.id).toBe("");
  expect(args.provider.legacy_entry_id).toBe("m_5eed0001");
  expect(args.provider.chat?.base_url).toBe("https://api.seed.example/v1");
  // v2:端点不再携带 model(模型在 provider.models 层)。
  expect(args.provider.chat && "model" in args.provider.chat).toBe(false);
  expect(args.provider.models.map((m) => m.id)).toEqual(["deepseek-v4-flash"]);
  expect(args.apiKey).toBeNull();

  // 2. 旗标落盘 + 镜像与重试来源都移出持久化(单一事实源回到 Rust 侧库文件)。
  await expect
    .poll(async () => (await readPersisted(page))?.modelLibrarySynced)
    .toBe(true);
  await expect
    .poll(async () => {
      const p = (await readPersisted(page)) ?? {};
      return "modelProfiles" in p || "legacyChatProfiles" in p;
    })
    .toBe(false);
});

test("Chat 模型列表来自统一库:无 chat 端点条目按 openai 回退可聊", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 打开切换器:内置 + 库 provider 分组(p_c0de0001 chat 端点;p_c0de0002/p_c0de0003 走 openai
  // 回退)。v2:条目 id 是 `<provider_id>:<model_id>` compound,组头
  // `model-group-<p_id>` 展示供应商名。
  await page.getByTestId("model-switcher-btn").click();
  await expect(page.getByTestId("model-group-p_c0de0001")).toContainText("DeepSeek");
  await expect(page.getByTestId("model-item-p_c0de0001:deepseek-v4-flash")).toBeVisible();
  await expect(page.getByTestId("model-item-p_c0de0002:kimi-k2-0905-preview")).toBeVisible();
  await expect(page.getByTestId("model-item-p_c0de0003:gpt-4o-mini")).toBeVisible();

  // 切到 p_c0de0002 的模型(无 chat 端点)→ 下一回合 payload 用 openai 端点 +
  // keychain key(provider 级 `llm_api_key_p_c0de0002`)。
  await page.getByTestId("model-item-p_c0de0002:kimi-k2-0905-preview").click();
  await expect(page.getByText(/已切换到|Switched to/)).toBeVisible();

  const composer = page.getByPlaceholder("有什么需要帮忙的吗？");
  await composer.fill("hello from library");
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
  // Phase 3 Task 5 起:provider_id 存在 = Rust 走统一 resolver(库解析
  // endpoint + 凭据,无 chat 端点时回退 openai 是服务端语义)—— 明文
  // api_key / base_url 一律不上 wire。模型走独立的 model 字段。
  expect(options.provider_id).toBe("p_c0de0002");
  expect(options.model).toBe("kimi-k2-0905-preview");
  expect(options.api_key).toBeUndefined();
  expect(options.base_url).toBeUndefined();
});

// 2026-11-21(Responses→Chat):boot 上推的 Chat-only 条目**一开始就是
// codex 的可选候选** —— 无原生 Responses 切片时入站 Responses 复用 Chat
// 切片经 ResponsesToChat 适配(`gatewayOpenAiSlices` 镜像,与 Rust
// `gateway_protocol_slice` 同口径);不再需要先去模型库声明 Responses wire。
// 直接选中并启用接入:断言 codex 绑定已登记、网关未启用时保持待接入。
test("chat-only 条目在 codex 的默认模型 select 中直接可选(Responses→Chat 适配);启用接入后绑定登记、网关关闭时待接入", async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // boot 上推后,seed 旧 profile 成为 shim 铸造的 provider(首个生成 id =
  // p_e2e00003):只有 chat 端点(上推只搬 chat 切片)→ Responses→Chat
  // 适配候选。v2(2026-10-16):option 值是
  // `<provider_id>:<model_id>` compound。
  const pushedKey = "p_e2e00003:deepseek-v4-flash";
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-codex").click();
  const select = page.getByTestId("agent-gateway-model-select-codex");
  await expect(select).toBeVisible();
  const opt = select.locator(`option[value="${pushedKey}"]`);
  await expect(opt).toBeEnabled();
  await expect(opt).not.toContainText("没有可用的 OpenAI 端点");

  // 显式选中该条目(不依赖默认预选是谁)→ 开「经网关接入」= 按选中项
  // bind(后端默认 via=true)。网关未启用 → 启用确认,取消保持待接入
  // (绑定保留)。不改 Agent 真实文件(shim 内存态)。
  await select.selectOption(pushedKey); // OFF 态只落本地选中
  const toggle = page.getByTestId("agent-gateway-toggle-codex");
  await expect(toggle).toBeEnabled();
  await toggle.click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await page.getByTestId("confirm-dialog-cancel").click();
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("codex")?.entry_id))
    .toBe("p_e2e00003");
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("codex")?.model_id))
    .toBe("deepseek-v4-flash");
  await expect(toggle).toBeChecked(); // bind 默认 via=true → 开关呈 ON
});

test("上推失败:重试素材落在 legacyChatProfiles,Chat 仍列出该模型(R11 防丢数据)", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
    // 模拟 Rust 侧写库失败(磁盘满 / 库文件损坏等)
    window.__YH_E2E__.failCommand("model_library_upsert", "disk full");
  }, SEED_V42);

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 旗标保持 false(下次 boot 重试),重试素材是独立字段 —— 不是会被
  // boot 的库重读整批换掉的运行时镜像。
  await expect
    .poll(async () => (await readPersisted(page))?.modelLibrarySynced)
    .toBe(false);
  const persisted = await readPersisted(page);
  const legacy = persisted?.legacyChatProfiles as
    | Array<{ id: string; baseUrl: string }>
    | undefined;
  expect(legacy?.map((p) => p.id)).toEqual(["m_5eed0001"]);
  expect(legacy?.[0].baseUrl).toBe("https://api.seed.example/v1");

  // 未上推的条目并回 Chat 的模型列表 —— 用户不会凭空少掉自己的模型。
  await page.getByTestId("model-switcher-btn").click();
  await expect(page.getByTestId("model-item-m_5eed0001")).toBeVisible();
});

test("删除未上推的旧 chat profile:库 not-found 时从重试来源摘掉(R11)", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
    window.__YH_E2E__.failCommand("model_library_upsert", "disk full");
  }, SEED_V42);

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await expect
    .poll(async () => (await readPersisted(page))?.legacyChatProfiles)
    .toEqual([expect.objectContaining({ id: "m_5eed0001" })]);

  // Settings → 我的模型:删掉这个「上推失败、库里根本没有」的条目。
  // 2026-10-13 下钻:删除下沉到详情页操作条(列表行不再有破坏性操作)。
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-item-m_5eed0001").click();
  await page.getByTestId("settings-detail-delete").click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await page.getByTestId("confirm-dialog-ok").click();

  // 不能停在「删除失败」:net-found 不是错误,条目要从列表与重试来源里消失。
  await expect(page.getByTestId("settings-profile-item-m_5eed0001")).toBeHidden();
  await expect
    .poll(async () => (await readPersisted(page))?.legacyChatProfiles)
    .toEqual([]);
  await expect(page.getByText("写入失败")).toBeHidden();
});

// ── 库变更 → 绑定的 agent 配置跟着变(2026-09-10 agent 绑定 §3.3)────────
// shim 预置 claude-code 绑定 p_c0de0001;生产由 model_library.rs 在 upsert / delete
// 内做收敛,前端不额外调命令(写入点是 agents_model_bind,前端只传选择)。
// 2026-09-10 §3.2:条目的新增 / 编辑 / 删除只在 Settings 的模型列表 ——
// 这三条用例因此改走 Settings 入口。

test("在 Settings 的模型列表里清空正在使用条目的 API Key:keychain 与 agent 配置里的 key 一并清掉,仍「使用中」", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 模型只在模型库管理(2026-09-10 §3.2):编辑入口在 Settings 的条目编辑器。
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  // 能力 chip 在列表行上(2026-10-13 下钻:点行进详情后列表卸载,先断言再点)
  await expect(page.getByTestId("settings-entry-cap-p_c0de0001-anthropic")).toBeVisible();
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  const keyInput = page.getByTestId("settings-api-key");
  // keychain 回填落定后输入框才有值(否则 fill("") 会落在空输入框上 → dirty
  // 标记不置位 → clearApiKey 不成立)。
  await expect(keyInput).toHaveValue("sk-e2e-1");
  await keyInput.fill("");
  await page.getByTestId("settings-detail-save").click();

  // key 清掉:upsert 带 clearApiKey → keychain 没了 → shim 里 agent 配置的
  // has_api_key 转 false(生产:Rust 在同一个 STORE_LOCK 里收敛)。
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.has_api_key),
    )
    .toBe(false);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  // 只认 p_c0de0001 的那次 upsert —— SEED_V42 里还有一条待上推的旧 chat profile,
  // boot 时也会发一次 upsert(m_5eed0001),按「第一条 upsert」取会取错。
  const upsert = log.find(
    (c) => c.cmd === "model_library_upsert" && JSON.stringify(c.args).includes('"id":"p_c0de0001"'),
  );
  expect(upsert).toBeTruthy();
  expect(JSON.stringify(upsert?.args)).toContain('"clearApiKey":true');
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code"));
  // 严格边界(2026-10-14):via=false 的存量绑定在 sync 后落 Revoke ——
  // kaya 配置撤除(端点值/key 都不留),但绑定保留 → 仍「使用中」且无
  // drift 提示(Revoke 下无 kaya 配置可漂移)。
  expect(cfg?.entry_id).toBe("p_c0de0001");
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.model).toBeNull();
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.entry_id))
    .toBe("p_c0de0001");
  // Agents 面板:清 key 不改绑定 → select 仍选中 p_c0de0001,且 key 存在性两边都是
  // false → 不构成冲突(Revoke 下无 kaya 配置可漂移,不亮徽标)。
  await page.keyboard.press("Escape"); // 关 Settings(Settings 的 Escape 守卫)
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  // v2:select 选中值是 `<provider_id>:<model_id>` compound。
  await expect(page.getByTestId("agent-gateway-model-select-claude-code")).toHaveValue(
    "p_c0de0001:deepseek-v4-flash",
  );
  await expect(page.getByTestId("agent-gateway-conflict-claude-code")).toHaveCount(0);
});

test("在 Settings 的模型列表里删除正在使用的条目:绑定的 agent 退出 kaya 配置,「使用中」徽标消失", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  // 2026-10-13 下钻:删除在详情页操作条(点行先进详情)。
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  await page.getByTestId("settings-detail-delete").click();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(page.getByTestId("settings-profile-item-p_c0de0001")).toBeHidden();

  // agent 侧 un-apply:绑定清空、端点 / base_url / model / key 全清
  // (生产 unapply_config 移除 kaya 托管的那部分)。
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.entry_id),
    )
    .toBe(null);
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code"));
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.model).toBeNull();
  expect(cfg?.has_api_key).toBe(false);

  // Agents 面板:条目没了 → 选项与绑定一起消失(claude-code 族只剩 p_c0de0002;
  // 绑定已清,select 回落到同族第一个未禁用条目 —— v2 compound 值)。
  await page.keyboard.press("Escape"); // 关 Settings(Settings 的 Escape 守卫)
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  const select = page.getByTestId("agent-gateway-model-select-claude-code");
  await expect(select).toBeVisible();
  await expect(select.locator('option[value="p_c0de0001:deepseek-v4-flash"]')).toHaveCount(0);
  await expect(select).toHaveValue("p_c0de0002:kimi-k2-0905-preview");
});

test("在 Settings 改条目的 Anthropic 端点:未接入(via=false)的绑定不落配置(kaya 配置撤除),无需再点「使用」", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  // v2(2026-10-16):协议端点不再带 model(模型在 models 清单层)——
  // 改 anthropic 切片的 base_url 触发同样的「库变更 → 绑定收敛」链路。
  const urlInput = page.getByTestId("settings-anthropic-base-url");
  await expect(urlInput).toHaveValue("https://api.deepseek.com/v1");
  await urlInput.fill("https://api.deepseek.com/anthropic");
  await page.getByTestId("settings-detail-save").click();

  // 严格边界(2026-10-14):via=false 的存量绑定不直达库模型 —— 改条目
  // 触发 sync 后 kaya 配置撤除(Revoke,真实端点值永不落 agent 配置),
  // agent 回落自身配置;绑定保留。
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.model))
    .toBe(null);
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code"));
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.entry_id).toBe("p_c0de0001");
  expect(cfg?.has_api_key).toBe(false);
  // 全程没有调过 bind —— 改库即收敛,不需要用户再点「使用」。
  // 这条断言是能失败的:一旦前端在库写路径里补了一次 bind(或 Settings 保存
  // 顺手调了「使用」),它就红。
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.some((c) => c.cmd === "agents_model_bind")).toBe(false);
  // 终态在 UI 上也要成立:绑定还在、kaya 配置已撤除(Revoke 下无 kaya
  // 配置可漂移)→ select 仍选中 p_c0de0001 且无冲突徽标。只断言「没调过某命令」是
  // 间接证据,这条直接量面板状态 —— 若收敛没跑(kaya 配置仍是旧 model
  // 的存量直连形态),绑定选中值与配置语义就对不上,这里就红。
  await page.keyboard.press("Escape"); // 关 Settings(Settings 的 Escape 守卫)
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  await expect(page.getByTestId("agent-gateway-model-select-claude-code")).toHaveValue(
    "p_c0de0001:deepseek-v4-flash",
  );
  await expect(page.getByTestId("agent-gateway-conflict-claude-code")).toHaveCount(0);
});

// 2026-10-15 UI 收敛(§20.5):详情页不再有「解除使用」UI(命令
// agents_model_unbind 保留但前端不调)。原「解除使用移除配置并清绑定」
// 场景的现存对应物 = 关闭「经网关接入」开关 → set_via_gateway(false) →
// Revoke:kaya 写入的配置撤除,**绑定保留**(与 unbind 的清绑定不同)。
test("关闭「经网关接入」撤除 kaya 配置(Revoke),绑定保留,开关回落", async ({ page }) => {
  await installTauriShim(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 先启用网关(直调 invoke,同 settings-gateway 先例)再接入 —— 否则
  // via=false 的预置绑定收敛后是 Revoke 空配置,「撤除」无从观察。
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
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
  await page.getByTestId("agent-card-claude-code").click();
  const toggle = page.getByTestId("agent-gateway-toggle-claude-code");
  await expect(toggle).toBeVisible();
  await toggle.click(); // ON:已绑定 → set_via_gateway(true),网关已跑 → 网关形态
  await expect(toggle).toBeChecked();
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.form))
    .toBe("gateway");

  // 关闭开关 → set_via_gateway(false) → Revoke:kaya 托管配置撤除
  // (真实 base_url / key 不留),绑定与「不接入」意图保留。
  await toggle.click();
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code")?.via_gateway))
    .toBe(false);
  const cfg = await page.evaluate(() => window.__YH_E2E__.getModelConfig("claude-code"));
  expect(cfg?.entry_id).toBe("p_c0de0001");
  expect(cfg?.form).toBeNull();
  expect(cfg?.base_url).toBeNull();
  expect(cfg?.model).toBeNull();
  expect(cfg?.has_api_key).toBe(false);
  await expect(toggle).not.toBeChecked();
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(
    log.some(
      (c) =>
        c.cmd === "agents_model_set_via_gateway" &&
        JSON.stringify(c.args).includes('"viaGateway":false'),
    ),
  ).toBe(true);
  // 解绑命令不在新 UI 的调用面上(UI 已无 unbind 入口)。
  expect(log.some((c) => c.cmd === "agents_model_unbind")).toBe(false);
});

test("新增/删除 provider:已接入 agent 的 picker 同步增删(全量目录投影跟随库)", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((seed) => {
    localStorage.setItem("kaya", JSON.stringify(seed));
  }, SEED_V42);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 启用网关 + claude-code 接入(既有绑定 p_c0de0001,via=false → 开)。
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
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-agents").click();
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
  const readOptions = () =>
    page.evaluate(() => {
      const file = window.__YH_E2E__.getAgentConfigFile("claude-code");
      const picker = file?.modelPicker as { options?: Array<{ model?: string }> };
      return (picker.options ?? []).map((o) => o.model ?? "");
    });
  await expect.poll(readOptions).toEqual(["kaya/p_c0de0001", "kaya/p_c0de0002"]);

  // ① 新增一条 anthropic 切片 provider(带 key)→ upsert 触发全量 sync,
  //   claude 的 modelPicker 立刻多出该 provider 的别名行(排序:绑定
  //   provider → 其余 provider 按库顺序 → 新 provider 在尾部)。
  const upserted = await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("model_library_upsert", {
      edit: { kind: "create" },
      provider: {
        name: "Anthropic Clone",
        preset_id: null,
        chat: null,
        anthropic: { base_url: "https://api.anthropic-clone.example/v1" },
        openai: null,
        models: [{ id: "clone-model" }],
      },
      apiKey: "sk-e2e-clone",
      clearApiKey: false,
    }) as Promise<{ providers?: Array<{ id: string }> }>;
  });
  // id 从 upsert 回包取(按名字匹配 —— boot 的旧 profile 上推可能已
  // 消耗过序号并在库里占一个 p_e2e 前缀条目,不按「第一个 p_e2e id」猜)。
  const cloneId = upserted.providers?.find(
    (p) => (p as { name?: string }).name === "Anthropic Clone",
  )?.id;
  expect(cloneId).toBeTruthy();
  await expect
    .poll(readOptions)
    .toEqual(["kaya/p_c0de0001", "kaya/p_c0de0002", `kaya/${cloneId}`]);

  // ② 删除该 provider → picker 同步摘除该行(收缩回两行)。
  await page.evaluate(async (id) => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    const current = await t.invoke("model_library_editor_get", { providerId: id }) as { revision: string };
    return t.invoke("model_library_delete", { id, expectedRevision: current.revision });
  }, cloneId);
  await expect.poll(readOptions).toEqual(["kaya/p_c0de0001", "kaya/p_c0de0002"]);
});
