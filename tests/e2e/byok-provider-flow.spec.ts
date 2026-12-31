// tests/e2e/byok-provider-flow.spec.ts
//
// 2026-10-20(#112 评审 I-1):「自备 key 供应商」创建流程的 **CI 可跑** 覆盖。
//
// 为什么要这个 spec:两个 live spec(chat-live / deepseek-integration)用
// `describeOrSkip` —— 普通 CI 只收集不执行,live 路径的 UI 步骤在 CI 里
// 零验证(#112 评审 I-1 的核心指控)。本 spec 走**同一份** helper
// (helpers/byokProvider.ts),把「目录选择器 → Custom 模板 → 填 base_url /
// key / model id → 保存 → 新增即生效」这段流程在普通 CI 里钉住;
// live spec 复用同一 helper,两边不会漂移。
//
// 钉住的不变量:
//   1. 新增条目「新增即生效」→ active 投影进 llm 快照(model / baseUrl /
//      apiKey / thinking 四项)且 activeModelId = `<provider_id>:<model_id>`;
//   2. 供应商出现在左栏列表;
//   3. **手填**的模型行是 manual 语义 —— 保存后的在线抓取合并
//      (「本次缺席的 auto 行删除」)不得把它删掉或改成 auto。

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import {
  createByokProvider,
  readProviderKeyFromKeychain,
} from "./helpers/byokProvider";
import { waitForBoot } from "./helpers/boot";

const BASE_URL = "https://api.deepseek.com/v1";
const MODEL = "deepseek-chat";
const API_KEY = "sk-e2e-byok-flow";

/** 目录快照来源标签(auto)的中英文文案 —— 断言「不是目录来源」用。 */
const AUTO_SOURCE_LABELS = ["目录快照", "Catalog"];

test.describe("BYOK 供应商创建流程(mock —— CI 可跑)", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
    await page.addInitScript(() => {
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "openai-compatible",
              baseUrl: "",
              apiKey: "",
              model: "",
              reasoningModel: "",
              thinking: false,
              maxContextMessages: 50,
            },
            shell: { sessionId: "e2e-byok", shell: "/bin/zsh", cwd: "/tmp" },
          },
          version: 27,
        }),
      );
    });
  });

  test("添加供应商 → 填字段 → 保存 → 新增即生效(active 投影进 llm 快照)", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });

    await createByokProvider(page, {
      apiKey: API_KEY,
      baseUrl: BASE_URL,
      model: MODEL,
      thinking: true,
    });

    // 投影快照(llm 是 active profile 的唯一双写点)。
    const state = await page.evaluate(() => {
      const parsed = JSON.parse(localStorage.getItem("kaya") ?? "{}");
      return {
        llm: parsed?.state?.llm ?? {},
        activeModelId: parsed?.state?.activeModelId ?? "",
      };
    });
    expect(state.llm.model).toBe(MODEL);
    expect(state.llm.baseUrl).toBe(BASE_URL);
    expect(state.llm.thinking).toBe(true);
    // active id = compound `<provider_id>:<model_id>`(v2 模型库口径)。
    const providerId = state.activeModelId.split(":")[0] ?? "";
    expect(providerId).toMatch(/^p_/);
    expect(state.activeModelId).toBe(`${providerId}:${MODEL}`);

    // 左栏列表出现该供应商行。
    await expect(
      page.getByTestId(`settings-profile-item-${providerId}`),
    ).toBeVisible();

    // key 落 keychain(provider 级 `llm_api_key_<provider_id>`),**不落
    // localStorage**(store partialize 自 v30 起把 llm.apiKey scrub 成 "")。
    expect(await readProviderKeyFromKeychain(page, providerId)).toBe(API_KEY);
    expect(state.llm.apiKey).toBe("");
  });

  test("手填的模型行是 manual 语义:保存后的在线抓取合并后仍在,且不是目录来源", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });

    const created = await createByokProvider(page, {
      apiKey: API_KEY,
      baseUrl: BASE_URL,
      model: MODEL,
    });

    // 保存非空 key 后有一次自动在线抓取(shim 无网络,走目录快照合并口径:
    // manual 行保留、缺席的 auto 行删除)—— 抓取必须落定,否则下面的断言
    // 读的是抓取前的旧状态。
    expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "model_library_fetch_models"))).toEqual([]);

    // 详情页仍开着(保存后草稿回灌)→ 模型行可见。
    await expect(page.getByTestId("settings-model-id-0")).toHaveValue(MODEL);

    // 手填行没被合并删掉,来源仍是 manual(不是目录快照)。
    const sourceText = (
      (await page.getByTestId("settings-model-source-0").textContent()) ?? ""
    ).trim();
    expect(AUTO_SOURCE_LABELS).not.toContain(sourceText);
  });
});
