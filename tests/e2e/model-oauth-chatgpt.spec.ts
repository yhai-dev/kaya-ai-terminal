// OpenAI ChatGPT 订阅(Codex)OAuth 的 e2e 收口(2026-10-27)。
//
// 覆盖前端链路的四件事(全部走 tauri-shim,**无真实 OpenAI 网络**):
//   1. 目录添加 `openai-chatgpt` → **oauth-only** 条目实例化默认 OAuth
//      (认证方式选择器只有 OAuth 一项;API Key 输入框不渲染);端点与协议
//      是**固定契约** → 只渲染只读契约块(三切片控件不渲染,2026-10-28);
//   2. 保存 → 登录 → pending:浏览器 PKCE flow **没有对照码**(复制行不
//      渲染),但「打开验证页面」与「取消」恒在;授权 URL 自动交给系统
//      浏览器(统一外链出口,不在 WebView 内导航);
//   3. 状态机驱动 authorized → 「已登录」+ 重新登录 / 退出登录;
//   4. 静态模型目录(gpt-6-astra / gpt-6.1-sol)随实例化进库;IPC 请求
//      参数与 localStorage 零 token 字样。
//
// 确定性口径(三反模式):shim 的 OAuth 是**状态机** —— spec 用
// `__YH_E2E__.setOAuthStatus(...)` 驱动迁移,不靠「轮询了几次」猜状态;
// 组件侧 pending 轮询是 2s,所有落点断言一律 `expect.poll` / testid
// 可见性等待,无固定 sleep、无墙钟阈值。
//
// 边界(刻意不冒充):真实 ChatGPT 登录 / refresh / 四家 CLI 真机调用**不**
// 由本 spec 覆盖(见实现报告的「真实账号验收项」);mock 响应从不产生
// token,响应 DTO 的形状(结构上无 token 字段)由 Rust wire 测试锁定。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

/** 标准 boot 种子(同 model-oauth.spec.ts):不涉旧 profile 迁移。 */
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
          chatSessionId: "s_e2e_chatgpt_oauth",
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
  preset_id?: string;
  models: Array<{ id: string }>;
};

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

test("OpenAI ChatGPT 订阅:目录添加即默认 OAuth → 浏览器登录(无对照码)→ authorized", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedBootState(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // ── 1. 目录添加 ChatGPT 订阅(oauth-only)────────────────────────
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId("settings-profile-add").click();
  await expect(page.getByTestId("settings-preset-picker")).toBeVisible();
  await page.getByTestId("settings-preset-search").fill("chatgpt");
  await page.getByTestId("settings-preset-item-openai-chatgpt").click();

  await expect(page.getByTestId("settings-provider-detail")).toBeVisible();
  await expect(page.getByTestId("settings-profile-name")).toHaveValue(
    "OpenAI ChatGPT 订阅(Codex)",
  );
  // 静态模型目录随实例化进库(ChatGPT backend 没有模型清单端点)。
  await expect(page.getByTestId("settings-model-id-0")).toHaveValue(
    "gpt-6-astra",
  );
  await expect(page.getByTestId("settings-model-id-1")).toHaveValue(
    "gpt-6.1-sol",
  );
  // 2026-10-28:ChatGPT 订阅的端点与协议是**固定契约** → 设置页渲染只读
  // 契约块(三切片的 base URL / 启用开关 / openai wire 控件一律不渲染)。
  await expect(page.getByTestId("settings-chatgpt-contract")).toBeVisible();
  await expect(page.getByTestId("settings-chatgpt-upstream")).toHaveText(
    "https://chatgpt.com/backend-api/codex",
  );
  await expect(page.getByTestId("settings-base-url")).toHaveCount(0);
  await expect(page.getByTestId("settings-openai-wire")).toHaveCount(0);

  // oauth-only 条目:认证方式**只有** OAuth(API Key 选项不渲染)。
  const authKind = page.getByTestId("settings-auth-kind");
  await expect(authKind).toHaveValue("oauth");
  await expect(authKind.locator('option[value="api_key"]')).toHaveCount(0);
  await expect(authKind.locator('option[value="oauth"]')).toHaveCount(1);
  // OAuth 形态:API Key 输入框不渲染。
  await expect(page.getByTestId("settings-api-key")).toHaveCount(0);
  await expect(page.getByTestId("settings-oauth-card")).toBeVisible();

  // ── 2. 保存(默认 OAuth 随实例化落库;无 apiKey)──────────────────
  await page.getByTestId("settings-detail-save").click();
  const providerId = await captureUpsertedProviderId(page, "openai-chatgpt");
  expect(providerId).toMatch(/^p_[0-9a-f]{8}$/);
  await expect(page.getByTestId("settings-oauth-login")).toBeEnabled();
  await expect(page.getByTestId("settings-oauth-save-first")).toHaveCount(0);

  // ── 3. 登录 → pending(浏览器 flow:无对照码)─────────────────────
  await page.getByTestId("settings-oauth-login").click();
  // 浏览器 PKCE flow 没有对照码 —— 复制行**不渲染**。
  await expect(page.getByTestId("settings-oauth-user-code")).toHaveCount(0);
  await expect(page.getByTestId("settings-oauth-copy-code")).toHaveCount(0);
  // 「打开验证页面」+「取消」恒在。
  await expect(page.getByTestId("settings-oauth-open-url")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-cancel")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-pending-hint")).toBeVisible();

  // 授权 URL 自动交给系统浏览器(统一外链出口;不在 WebView 内导航)。
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.externalUrlCalls ?? 0),
    )
    .toBe(1);
  expect(await page.evaluate(() => window.__YH_E2E__.lastExternalUrl)).toContain(
    "https://auth.openai.com/oauth/authorize",
  );

  // 手动点「打开验证页面」也走同一个出口(可手点兜底)。
  await page.getByTestId("settings-oauth-open-url").click();
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.externalUrlCalls ?? 0),
    )
    .toBe(2);

  // ── 4. 状态机 → authorized ─────────────────────────────────────
  await page.evaluate(
    (pid) => window.__YH_E2E__.setOAuthStatus(pid, "authorized"),
    providerId,
  );
  await expect(page.getByTestId("settings-oauth-authorized")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("settings-oauth-relogin")).toBeVisible();
  await expect(page.getByTestId("settings-oauth-logout")).toBeVisible();

  // ── 5. 库镜像:auth_kind = oauth + 静态模型目录 ───────────────────
  await expect
    .poll(async () => {
      const p = await readMirrorProvider(page, providerId);
      return p?.auth_kind ?? "missing";
    })
    .toBe("oauth");
  const kept = await readMirrorProvider(page, providerId);
  expect(kept?.models.map((m) => m.id)).toEqual([
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
  ]);

  // ── 6. 零 token 字样(IPC 请求参数 + localStorage)────────────────
  const log = await invokeLog(page);
  const oauthCalls = log.filter((c) => c.cmd.startsWith("provider_oauth_"));
  expect(oauthCalls.length).toBeGreaterThan(0);
  for (const call of oauthCalls) {
    expect(Object.keys(call.args as object)).toEqual(["providerId"]);
    expect(JSON.stringify(call.args)).not.toMatch(/token|verifier|code/i);
  }
  const storage = await page.evaluate(() =>
    localStorage.getItem("kaya") ?? "",
  );
  expect(storage).not.toMatch(/access_token|refresh_token|code_verifier/i);
  // 绝不发起真实 OpenAI 网络:整个 spec 只有设置页交互,没有 llm_chat。
  expect(log.filter((c) => c.cmd === "llm_chat")).toHaveLength(0);
});
