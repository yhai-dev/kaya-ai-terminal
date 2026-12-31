// 2026-10-20(批次一 Task 7):供应商连通性自检「测试连接」按钮的 e2e。
//
// 覆盖:
//   1. ok / auth / timeout 三态:点按钮 → 结果徽标展示对应本地化文案
//      (语义照 CC Switch `stream_check.rs`:401/403 归「端点可达,凭据
//      可能无效」,不是「连不上」);
//   2. http_status 态:从 error("http_status:500")拆 code 插值;
//   3. OAuth provider 未登录:按钮禁用 + 显示「请先登录」,**零请求**
//      (invoke 计数为 0)—— 关键不变量:跳过路径不得发任何网络请求;
//   4. 顶层参数 camelCase `{ providerId }`(Rust 端默认映射),key 不进 wire。
//
// 全部走 tauri-shim(无网络、无固定 sleep;异步一律 expect.poll 落定)。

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
          chatSessionId: "s_e2e_testconn",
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

/** 库种子:一个 api_key provider(已抓过 → 打开详情不触发自动抓取)+ 一个
 *  oauth provider(未登录 → 测试连接跳过)。 */
async function seedLibrary(page: Page): Promise<void> {
  await page.addInitScript(() => {
    window.__YH_E2E__.setModelLibrary([
      {
        id: "p_test0001",
        name: "Conn API Key",
        preset_id: null,
        auth_kind: "api_key",
        chat: {
          base_url: "https://conn.example/v1",
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        models: [{ id: "conn-model" }],
        models_fetched_at: "2026-10-20T00:00:00Z",
      },
      {
        id: "p_test0002",
        name: "Conn OAuth",
        preset_id: "kimi-code-plan-cn",
        auth_kind: "oauth",
        chat: {
          base_url: "https://api.kimi.com/coding/v1",
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        models: [{ id: "kimi-model" }],
        models_fetched_at: "2026-10-20T00:00:00Z",
      },
    ]);
  });
}

/** 该命令的调用次数(「不发请求」断言用)。 */
async function testConnectionCount(page: Page): Promise<number> {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "model_provider_test_connection").length;
}

/** 打开设置 → 模型 tab → 选中指定 provider 的详情。 */
async function openProviderDetail(page: Page, providerId: string): Promise<void> {
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
  await page.getByTestId(`settings-profile-item-${providerId}`).click();
  await expect(page.getByTestId("settings-test-connection")).toBeVisible({
    timeout: 15_000,
  });
}

test("测试连接:ok 态显示可达与耗时,顶层参数 camelCase 且不带 key", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedBootState(page);
  await seedLibrary(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() =>
    window.__YH_E2E__.setTestConnectionOutcome("p_test0001", {
      status: "ok",
      latency_ms: 123,
      error: null,
    }),
  );

  await openProviderDetail(page, "p_test0001");
  await page.getByTestId("settings-test-connection").click();

  await expect(page.getByTestId("settings-test-connection-result")).toHaveText(
    "可达 · 123ms",
  );
  // 2026-10-21 review Minor #3:按钮与「接入状态」卡**同卡** —— 断言按钮是
  // 卡的子节点(此前是卡外的孤儿行,卡整体自隐时按钮没有标题可依)。
  const insideCard = await page.evaluate(() => {
    const card = document.querySelector(
      '[data-testid="settings-provider-gateway-status"]',
    );
    const button = document.querySelector(
      '[data-testid="settings-test-connection"]',
    );
    return !!card && !!button && card.contains(button);
  });
  expect(insideCard).toBe(true);
  // 卡标题恒在(「接入状态」)
  await expect(
    page.getByTestId("settings-provider-gateway-status"),
  ).toContainText("接入状态");
  await expect
    .poll(() => testConnectionCount(page), { timeout: 10_000 })
    .toBe(1);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const call = log.find((c) => c.cmd === "model_provider_test_connection");
  // 顶层 camelCase `{ providerId }`;key 绝不进 wire(只在 Rust 侧读 keychain)。
  expect(Object.keys(call?.args as object)).toEqual(["providerId"]);
  expect((call?.args as { providerId: string }).providerId).toBe("p_test0001");
});

test("测试连接:auth 态(401/403)= 端点可达但凭据可能无效", async ({ page }) => {
  await installTauriShim(page);
  await seedBootState(page);
  await seedLibrary(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() =>
    window.__YH_E2E__.setTestConnectionOutcome("p_test0001", {
      status: "auth",
      latency_ms: 42,
      error: "model_fetch_auth",
    }),
  );

  await openProviderDetail(page, "p_test0001");
  await page.getByTestId("settings-test-connection").click();
  await expect(page.getByTestId("settings-test-connection-result")).toHaveText(
    "端点可达,凭据可能无效(401/403)",
  );
});

test("测试连接:timeout 态显示连接超时;http_status 态拆出状态码", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedBootState(page);
  await seedLibrary(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() =>
    window.__YH_E2E__.setTestConnectionOutcome("p_test0001", {
      status: "timeout",
      latency_ms: null,
      error: "model_fetch_timeout",
    }),
  );
  await openProviderDetail(page, "p_test0001");
  await page.getByTestId("settings-test-connection").click();
  await expect(page.getByTestId("settings-test-connection-result")).toHaveText(
    "连接超时",
  );

  // 换一态:http_status(从 error 拆 code)。
  await page.evaluate(() =>
    window.__YH_E2E__.setTestConnectionOutcome("p_test0001", {
      status: "http_status",
      latency_ms: 42,
      error: "http_status:500",
    }),
  );
  await page.getByTestId("settings-test-connection").click();
  await expect(page.getByTestId("settings-test-connection-result")).toHaveText(
    "端点可达,HTTP 500",
  );
});

test("测试连接:OAuth 未登录 → 按钮禁用 + 「请先登录」,且零请求", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedBootState(page);
  await seedLibrary(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // oauth provider 未登录(默认 idle 态)。
  await openProviderDetail(page, "p_test0002");
  await expect(page.getByTestId("settings-test-connection")).toBeDisabled();
  await expect(page.getByTestId("settings-test-connection-result")).toHaveText(
    "OAuth 未登录或已过期,请先登录",
  );
  // 关键不变量:跳过路径**不发任何请求**。
  expect(await testConnectionCount(page)).toBe(0);
});
