// 只读发现、草稿选择和显式保存走同一浏览器流程；不连接供应商。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

/** 标准 boot 种子(同 model-provider-hierarchy.spec.ts):不涉旧 profile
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
          chatSessionId: "s_e2e_discovery",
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
  models: Array<{
    id: string;
    source?: string;
    vision?: string;
    protocols?: string[];
  }>;
  models_fetched_at?: string | null;
  models_fetch_error?: string | null;
};

/** 读前端运行时镜像(zustand)里的 provider —— 断言落库语义的终态
 *  (fetched_at / error / 合并后的清单),与「Rust 库文件是唯一事实源」的
 *  镜像口径一致。 */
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

const fetchCalls = (page: Page) =>
  page.evaluate(() => window.__YH_E2E__.getInvokeLog());
const fetchCount = async (page: Page): Promise<number> =>
  (await fetchCalls(page)).filter((c) => c.cmd === "model_library_fetch_models")
    .length;


async function openModels(page: Page) {
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();
}

async function save(page: Page) {
  await page.getByTestId("settings-detail-save").click();
  await expect(page.getByTestId("settings-detail-save")).toBeEnabled();
}

async function addOpenCodeGo(page: Page) {
  await page.getByTestId("settings-profile-add").click();
  await page.getByTestId("settings-preset-search").fill("opencode");
  await page.getByTestId("settings-preset-item-opencode-go").click();
  await expect(page.getByTestId("settings-models-discover")).toBeDisabled();
  await page.getByTestId("settings-api-key").fill("sk-synthetic-discovery");
  await save(page);
  const saved = (await fetchCalls(page)).filter((c) => c.cmd === "model_library_upsert").at(-1);
  return (saved?.args as { provider: { id: string } }).provider.id;
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await seedBootState(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await openModels(page);
});

test("在线候选不生效：点选仍只在草稿，保存才更新网关目录", async ({ page }) => {
  const id = await addOpenCodeGo(page);
  expect(await fetchCount(page)).toBe(0);
  await page.evaluate(async () => {
    const api = (window as unknown as { __TAURI_INTERNALS__: { invoke: (name: string, args: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    await api.invoke("gateway_set_enabled", { args: { enabled: true } });
    await api.invoke("gateway_set_flags", { args: { external_access: true } });
  });
  const readCatalog = () => page.evaluate(async (providerId) => {
    const api = (window as unknown as { __TAURI_INTERNALS__: { invoke: (name: string) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const state = await api.invoke("gateway_get_status") as { catalog?: Array<{ provider_id: string; model_id: string }> };
    return (state.catalog ?? []).filter((row) => row.provider_id === providerId).map((row) => row.model_id);
  }, id);
  const before = (await readMirrorProvider(page, id))?.models.map((model) => model.id);
  expect(before).toContain("claude-haiku-5-5");
  await page.evaluate((id) => window.__YH_E2E__.setModelFetchOutcome(id, {
    status: "online", models: ["deepseek-v4-pro", "qwen3-coder-480b"], skipped_secret_ids: 2,
  }), id);
  await page.getByTestId("settings-models-discover").click();
  const picker = page.getByTestId("settings-model-candidates");
  await expect(picker).toBeVisible();
  await expect(page.getByTestId("settings-models-skipped-secret-ids")).toContainText("2");
  await expect(picker.getByRole("checkbox", { name: "deepseek-v4-pro" })).toHaveCount(0);
  await picker.getByRole("checkbox", { name: "qwen3-coder-480b" }).check();
  await picker.getByTestId("settings-model-candidates-add").click();
  await expect(page.locator('input[value="qwen3-coder-480b"]')).toBeVisible();
  expect((await readMirrorProvider(page, id))?.models.map((model) => model.id)).toEqual(before);
  expect(await readCatalog()).not.toContain("qwen3-coder-480b");
  await save(page);
  await expect.poll(readCatalog).toContain("qwen3-coder-480b");
  expect((await readMirrorProvider(page, id))?.models.map((model) => model.id)).toEqual([...before!, "qwen3-coder-480b"]);
  const fetch = (await fetchCalls(page)).filter((c) => c.cmd === "model_library_fetch_models");
  expect(fetch.map((c) => c.args)).toEqual([{ providerId: id }]);
});

test("移除保存后，在线失败和成功都不复活；显式重新添加后才恢复", async ({ page }) => {
  const id = await addOpenCodeGo(page);
  await page.getByTestId("settings-model-delete-0").click();
  await save(page);
  await page.evaluate((id) => window.__YH_E2E__.setModelFetchOutcome(id, { status: "failed", error: "model_fetch_network" }), id);
  await page.getByTestId("settings-models-discover").click();
  await expect(page.getByTestId("settings-models-fetched")).toContainText("网络");
  await expect(page.getByTestId("settings-model-candidates")).toHaveCount(0);
  await page.evaluate((id) => window.__YH_E2E__.setModelFetchOutcome(id, { status: "online", models: ["claude-haiku-5-5", "new"] }), id);
  await page.getByTestId("settings-models-discover").click();
  const picker = page.getByTestId("settings-model-candidates");
  await expect(picker.getByRole("checkbox", { name: "new" })).toBeVisible();
  await expect(picker.getByRole("checkbox", { name: "claude-haiku-5-5" })).toHaveCount(0);
  await picker.getByRole("button", { name: "取消" }).click();
  expect((await readMirrorProvider(page, id))?.models.some((row) => row.id === "claude-haiku-5-5")).toBe(false);
  await page.getByTestId("settings-models-removed").locator("summary").click();
  await page.getByRole("button", { name: "重新添加" }).click();
  expect((await readMirrorProvider(page, id))?.models.some((row) => row.id === "claude-haiku-5-5")).toBe(false);
  await save(page);
  await expect.poll(async () => (await readMirrorProvider(page, id))?.models.map((row) => row.id)).toContain("claude-haiku-5-5");
});
