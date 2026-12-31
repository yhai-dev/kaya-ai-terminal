// Phase 3(2026-10-17,sdd-phase3 Task 7):供应商 OAuth 的 e2e 收口。
//
// 覆盖 Task 3/4 的前端链路(全部走 tauri-shim,无网络):
//   - 目录添加 Kimi(oauth 可启动)→ 切认证方式 → 保存 → 登录(pending:
//     对照码 / 复制 / 打开验证页 / 取消)→ authorized → Chat wire
//     (`provider_id` 存在且 api_key / base_url 均不上 wire)→ 退出登录回
//     idle 且库条目保留(auth_kind 仍为 oauth);
//   - expired / denied / error 三态渲染与「重新登录」入口;
//   - coming 闸:出货形态(仅 api_key)不渲染 OAuth 入口且零启动调用;
//     合成双态 fixture 覆盖「option 置灰」分支(非出货行为);
//   - 前端请求参数与 localStorage 零 token 字样(响应 DTO 形状由 Rust
//     wire 测试锁定,mock 不产生 token)。
//
// 确定性口径(三反模式):shim 的 OAuth 是**状态机** —— spec 用
// `__YH_E2E__.setOAuthStatus(providerId, state, opts?)` 驱动迁移,不靠
// 「轮询了几次」猜状态;组件侧 pending 轮询是 2s,所有落点断言一律
// `expect.poll` / testid 可见性等待,无固定 sleep、无墙钟阈值。
//
// 边界(刻意不冒充):agent 占位 token、网关 401 重放、真实 token 生命周期
// 属 Rust 侧不变量(Task 6 已由 cargo 测试覆盖),本 spec 只用 mock 断言
// 「前端拿到的东西」与 IPC 形状。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

/** 标准 boot 种子(同 model-provider-discovery.spec.ts):不涉旧 profile
 *  迁移(modelLibrarySynced 已置位 + 空 legacyChatProfiles)。 */
async function seedBootState(page: Page): Promise<void> {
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
          chatSessionId: "s_e2e_oauth",
          chatSessionStartedAt: Date.now(),
          messages: [],
          modelLibrarySynced: true,
          legacyChatProfiles: [],
        },
        version: 51,
      }),
    );
  });
}

type MirrorProvider = {
  id: string;
  name: string;
  auth_kind?: string;
  models: Array<{ id: string }>;
};

/** 前端运行时镜像里的 provider(库唯一事实源的镜像口径)。 */
async function readMirrorProvider(
  page: Page,
  id: string,
): Promise<MirrorProvider | null> {
  return page.evaluate((pid) => {
    const store = (
      window as unknown as {
        __zustandStore__?: {
          getState: () => { modelLibraryProviders: MirrorProvider[] };
        };
      }
    ).__zustandStore__;
    return (
      store?.getState().modelLibraryProviders.find((p) => p.id === pid) ?? null
    );
  }, id);
}

const invokeLog = (page: Page) =>
  page.evaluate(() => window.__YH_E2E__.getInvokeLog());

/** 从 upsert 的 wire payload 里取新 provider id(preset_id 定格值唯一)。 */
async function captureUpsertedProviderId(
  page: Page,
  presetId: string,
): Promise<string> {
  let providerId = "";
  await expect
    .poll(
      async () => {
        const log = await invokeLog(page);
        const upsert = log.find(
          (c) =>
            c.cmd === "model_library_upsert" &&
            JSON.stringify(c.args).includes(presetId),
        );
        providerId =
          (upsert?.args as { provider?: { id?: string } } | undefined)?.provider
            ?.id ?? "";
        return providerId;
      },
      { timeout: 15_000 },
    )
    .not.toBe("");
  return providerId;
}

test("Kimi OAuth 全链路:添加 → 登录 pending → authorized → Chat wire → 退出登录回 idle", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedBootState(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // ── 1. 目录添加 Kimi(oauth 非 coming:两态可选)───────────────
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-add").click();
  await expect(page.getByTestId("settings-preset-picker")).toBeVisible();
  await page.getByTestId("settings-preset-search").fill("kimi");
  await page.getByTestId("settings-preset-item-kimi-code-plan-cn").click();

  await expect(page.getByTestId("settings-provider-detail")).toBeVisible();
  await expect(page.getByTestId("settings-profile-name")).toHaveValue(
    "Kimi For Coding (kimi.com)",
  );
  // 目录预填:chat 端点 + 模型快照(source auto)。
  await expect(page.getByTestId("settings-base-url")).toHaveValue(
    "https://api.kimi.com/coding/v1",
  );
  await expect(page.getByTestId("settings-model-id-0")).toHaveValue("k3");
  await expect(page.getByTestId("settings-model-id-1")).toHaveValue(
    "kimi-for-coding",
  );

  const authKind = page.getByTestId("settings-auth-kind");
  await expect(authKind.locator('option[value="oauth"]')).toBeEnabled();
  await expect(page.getByTestId("settings-auth-kind-oauth-coming")).toHaveCount(
    0,
  );
  await authKind.selectOption("oauth");

  // 未保存草稿 → 登录禁用 + 「请先保存」提示(start 读的是库状态)。
  await expect(page.getByTestId("settings-oauth-login")).toBeDisabled();
  await expect(page.getByTestId("settings-oauth-save-first")).toBeVisible();

  // ── 2. 保存(auth_kind: oauth 随显式切换回传;无 apiKey)─────────
  await page.getByTestId("settings-detail-save").click();
  const providerId = await captureUpsertedProviderId(page, "kimi-code-plan-cn");
  expect(providerId).toMatch(/^p_[0-9a-f]{8}$/);
  // 保存落定:登录可用,卡片 idle。
  await expect(page.getByTestId("settings-oauth-login")).toBeEnabled();
  await expect(page.getByTestId("settings-oauth-save-first")).toHaveCount(0);

  // ── 3. 登录 → pending(对照码 / 复制 / 打开验证页 / 取消)────────
  await page.getByTestId("settings-oauth-login").click();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveText(
    "ABCD-1234",
  );
  await expect(page.getByTestId("settings-oauth-pending-hint")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-cancel")).toBeVisible();

  // 复制对照码(剪贴板写入;shim 已授权 clipboard-write/read)。
  await page.getByTestId("settings-oauth-copy-code").click();
  await expect
    .poll(() => page.evaluate(() => navigator.clipboard.readText()))
    .toBe("ABCD-1234");

  // 打开验证页:走统一外链出口(plugin:opener|open_url,不在 WebView 内导航)。
  await page.getByTestId("settings-oauth-open-url").click();
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.externalUrlCalls ?? 0),
    )
    .toBe(1);
  expect(await page.evaluate(() => window.__YH_E2E__.lastExternalUrl)).toBe(
    "https://www.kimi.com/code/authorize_device",
  );

  // 取消 → 回 idle(不碰已登录凭据 = 生产语义)。
  await page.getByTestId("settings-oauth-cancel").click();
  await expect(page.getByTestId("settings-oauth-login")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveCount(0);

  // ── 4. 重新登录 → 状态机驱动 authorized(2s 轮询落定)──────────
  await page.getByTestId("settings-oauth-login").click();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveText(
    "ABCD-1234",
  );
  await page.evaluate(
    (pid) => window.__YH_E2E__.setOAuthStatus(pid, "authorized"),
    providerId,
  );
  await expect(page.getByTestId("settings-oauth-authorized")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("settings-oauth-relogin")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-logout")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveCount(0);

  // ── 5. Chat wire:provider_id 走统一 resolver,api_key / base_url 不上
  //    wire(明文 key 不再过 IPC;OAuth 条目本就无 key)────────────
  await page.keyboard.press("Escape"); // 关 Settings
  const composer = page.getByPlaceholder("有什么需要帮忙的吗？");
  await composer.fill("hello from oauth");
  await page.getByRole("button", { name: "发送" }).click();
  await expect
    .poll(async () => page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length))
    .toBe(1);
  const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  const options = (
    calls[0].args as { args: { options: Record<string, unknown> } }
  ).args.options;
  expect(options.use_builtin_chat).toBe(false);
  // wire 契约(Task 5 `provider_chat.rs::resolve_chat_target`):provider_id
  // 只带 provider 段,模型走独立的 `model` 字段(Rust 按库在该 provider 内
  // 校验模型)—— 不是 compound `<p_id>:<m_id>`。
  expect(options.provider_id).toBe(providerId);
  expect(options.model).toBe("k3");
  expect(options.api_key).toBeUndefined();
  expect(options.base_url).toBeUndefined();

  // ── 6. 退出登录:库条目保留(auth_kind 仍 oauth),状态回 idle ──
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId(`settings-profile-item-${providerId}`).click();
  await expect(page.getByTestId("settings-oauth-authorized")).toBeVisible();
  await page.getByTestId("settings-oauth-logout").click();
  await expect(page.getByTestId("settings-oauth-login")).toBeVisible({
    timeout: 15_000,
  });
  await expect.poll(async () => {
    const p = await readMirrorProvider(page, providerId);
    return p ? p.auth_kind ?? "" : "missing";
  }).toBe("oauth");
  const kept = await readMirrorProvider(page, providerId);
  expect(kept?.models.map((m) => m.id)).toEqual(["k3", "kimi-for-coding"]);

  // The logout outcome is not a current library snapshot. Only a new List is published.
  await expect.poll(async () => {
    const calls = await invokeLog(page);
    const index = calls.findIndex((c) => c.cmd === "provider_oauth_logout");
    return index >= 0 && calls.slice(index + 1).some((c) => c.cmd === "model_library_list");
  }).toBe(true);
  const log = await invokeLog(page);
  const logoutIdx = log.findIndex((c) => c.cmd === "provider_oauth_logout");
  expect(Object.keys(log[logoutIdx]?.args as object)).toEqual(["providerId"]);

  // ── 7. 前端请求参数 / localStorage 零 token 字样 ───────────────
  // 扫描的是 **invoke 请求参数与 localStorage**;mock 响应从不产生 token,
  // 响应 DTO 的形状(结构上无 token 字段)由 Rust wire 测试锁定。
  const oauthCalls = log.filter((c) => c.cmd.startsWith("provider_oauth_"));
  expect(oauthCalls.length).toBeGreaterThan(0);
  for (const call of oauthCalls) {
    // 四个命令的唯一顶层参数都是 {providerId}。
    expect(Object.keys(call.args as object)).toEqual(["providerId"]);
  }
  const wireDump = JSON.stringify(log);
  for (const needle of [
    "access_token",
    "refresh_token",
    "device_code",
    "llm_oauth_",
  ]) {
    expect(wireDump).not.toContain(needle);
  }
  const localStorageDump = await page.evaluate(() =>
    JSON.stringify({ ...localStorage }),
  );
  for (const needle of [
    "access_token",
    "refresh_token",
    "device_code",
    "llm_oauth_",
  ]) {
    expect(localStorageDump).not.toContain(needle);
  }
});

test("expired / denied / error 三态渲染与重新登录入口", async ({ page }) => {
  await installTauriShim(page);
  await seedBootState(page);
  // 种子:已在库的 oauth provider(preset 可启动),打开详情时自动刷一次
  // 状态(→ idle)。
  await page.addInitScript(() => {
    window.__YH_E2E__.setModelLibrary([
      {
        id: "p_0a7b0001",
        name: "Kimi For Coding (kimi.com)",
        preset_id: "kimi-code-plan-cn",
        auth_kind: "oauth",
        chat: {
          base_url: "https://api.kimi.com/coding/v1",
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: { base_url: "https://api.kimi.com/coding" },
        openai: { base_url: "https://api.kimi.com/coding/v1", wire: "both" },
        models: [{ id: "kimi-for-coding" }],
      },
    ]);
  });

  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-item-p_0a7b0001").click();
  await expect(page.getByTestId("settings-oauth-login")).toBeEnabled();

  const pid = "p_0a7b0001";
  const drive = (state: "expired" | "denied" | "error") =>
    page.evaluate(
      ([id, st]) =>
        window.__YH_E2E__.setOAuthStatus(
          id,
          st as "expired" | "denied" | "error",
          st === "error" ? { error: "oauth_poll_failed" } : undefined,
        ),
      [pid, state] as const,
    );

  // ── expired:卡片文案 + 重新登录入口 ──────────────────────────
  await page.getByTestId("settings-oauth-login").click();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveText(
    "ABCD-1234",
  );
  await drive("expired");
  await expect(page.getByTestId("settings-oauth-expired")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("settings-oauth-expired")).toHaveText(
    "登录已过期,请重新登录",
  );
  await expect(page.getByTestId("settings-oauth-relogin")).toBeVisible();

  // 重新登录 → 回到 pending(start 实例化新 flow)。
  await page.getByTestId("settings-oauth-relogin").click();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveText(
    "ABCD-1234",
  );

  // ── denied:拒绝文案 + 重新登录 ────────────────────────────────
  await drive("denied");
  await expect(page.getByTestId("settings-oauth-denied")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("settings-oauth-denied")).toHaveText(
    "授权被拒绝,请重新登录",
  );
  await expect(page.getByTestId("settings-oauth-relogin")).toBeVisible();

  await page.getByTestId("settings-oauth-relogin").click();
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveText(
    "ABCD-1234",
  );

  // ── error:固定哨兵经 localizeAgentError 上屏(不是裸 sentinel)──
  await drive("error");
  await expect(page.getByTestId("settings-oauth-error")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("settings-oauth-error")).toHaveText(
    "登录轮询失败(网络异常),请重试",
  );
  await expect(page.getByTestId("settings-oauth-error")).not.toContainText(
    "oauth_poll_failed",
  );
  await expect(page.getByTestId("settings-oauth-relogin")).toBeVisible();

  // 三态均无 user_code 残留(终态不进 pending 内容)。
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveCount(0);
});

test("OAuth 未开放形态:出货目录不渲染入口,合成 coming fixture 选项置灰", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedBootState(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // ── 1. 出货目录形态(openai:auth_kinds 只有 api_key + oauth coming):
  //    认证方式选择器整段 disabled,oauth option 根本不渲染(不是「置灰」
  //    —— ProviderDetail 的 canSwitchAuthKind 要求 auth_kinds 含 oauth)。
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-add").click();
  await page.getByTestId("settings-preset-search").fill("openai");
  await page.getByTestId("settings-preset-item-openai").click();

  await expect(page.getByTestId("settings-provider-detail")).toBeVisible();
  const authKind = page.getByTestId("settings-auth-kind");
  await expect(authKind).toBeDisabled();
  await expect(authKind.locator('option[value="oauth"]')).toHaveCount(0);
  // coming 提示也只在两态可选时才渲染 → 出货形态无提示。
  await expect(page.getByTestId("settings-auth-kind-oauth-coming")).toHaveCount(
    0,
  );
  await expect(page.getByTestId("settings-oauth-card")).toHaveCount(0);
  expect(
    (await invokeLog(page)).filter((c) => c.cmd === "provider_oauth_start"),
  ).toHaveLength(0);

  // ── 2. 合成 fixture(openai-oauth-coming:**仅覆盖组件分支,不代表
  //    出货目录**):两态声明 + coming=true → oauth 项置灰 + 提示可见,
  //    OAuth 卡仍不渲染,零启动调用。
  await page.getByTestId("settings-profile-add").click();
  await page.getByTestId("settings-preset-search").fill("oauth coming");
  await page
    .getByTestId("settings-preset-item-openai-oauth-coming")
    .click();
  await expect(page.getByTestId("settings-provider-detail")).toBeVisible();
  await expect(authKind).toBeEnabled();
  await expect(authKind.locator('option[value="oauth"]')).toBeDisabled();
  await expect(page.getByTestId("settings-auth-kind-oauth-coming")).toHaveText(
    "该供应商的 OAuth 登录即将支持,当前请使用 API Key",
  );
  await expect(page.getByTestId("settings-oauth-card")).toHaveCount(0);

  // 零启动调用(即使 IPC 被直调,Rust 侧 coming 也 fail-closed —— 那是
  // Task 3 的 cargo 覆盖,这里只钉前端闸)。
  const log = await invokeLog(page);
  expect(log.filter((c) => c.cmd === "provider_oauth_start")).toHaveLength(0);
});
