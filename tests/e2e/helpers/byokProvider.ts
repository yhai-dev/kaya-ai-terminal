// tests/e2e/helpers/byokProvider.ts
//
// 2026-10-20(#112 评审 I-1):「自备 key 供应商」创建流程的唯一入口 ——
//
//   设置 → 模型 tab → 「+ 添加供应商」→ 目录选择器 → 选 Custom(空白模板)
//   → 详情页填 base_url / api key / model id(可选 thinking)→ 保存(新增即生效)
//
// 为什么要有这个 helper:
//   旧写法把「目录选择器 → 编辑器」当成一步(`settings-profile-add` 之后
//   直接填 `settings-base-url`),那是 v39 旧 UI 的形态;#105 之后
//   `settings-profile-add` 只开目录选择器,编辑器要选中条目才实例化,
//   于是旧 live spec 的第一步就超时(死选择器 `settings-model` 同理)。
//   helper 收口当前真实流程,live spec 与 mock spec 共用同一份实现 ——
//   live spec 只在 TEST_MODE=live 下跑,普通 CI 收集但不执行,若不共用
//   helper,live 路径的 UI 步骤在 CI 里就是零验证。
//
// ⚠️ key 不落 localStorage(store partialize 自 v30 起 scrub llm.apiKey,
//   key 只在 OS keychain `llm_api_key_<provider_id>`)—— 因此:
//   - 投影轮询只能等 model / base_url / activeModelId,**等不到 apiKey**;
//   - live spec 打真 API 的 key 必须来自自己的 env,不能从 store 读。

import { expect, type Page } from "./coverage";

export interface ByokProviderOptions {
  /** 自备 key(留空则不填 key 输入框)。 */
  apiKey?: string;
  /** chat 端点 base_url(如 https://api.deepseek.com/v1)。 */
  baseUrl: string;
  /** 模型 id(如 deepseek-chat)—— 落进 `settings-model-id-0`。 */
  model: string;
  /** 勾选 chat 切片的 thinking 开关(默认 off)。 */
  thinking?: boolean;
}

/** 流程落定后的有效配置(live spec 用它给 shim 配 liveConfig)。 */
export interface ByokProviderResult {
  baseUrl: string;
  model: string;
  /** provider id(`p_` + 8hex)—— keychain key 名是 `llm_api_key_<providerId>`。 */
  providerId: string;

}

/**
 * 走完「添加供应商 → 填字段 → 保存」,并等保存落定(见 waitForProjection)。
 * 不负责关 Settings —— 调用方决定(live spec 还要读 store 投影)。
 */
export async function createByokProvider(
  page: Page,
  opts: ByokProviderOptions,
): Promise<ByokProviderResult> {
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-models").click();

  // 「+ 添加供应商」→ 目录选择器(不是编辑器 —— 编辑器要选中条目才实例化)。
  await page.getByTestId("settings-profile-add").click();
  await expect(page.getByTestId("settings-preset-picker")).toBeVisible();
  await page.getByTestId("settings-preset-search").fill("Custom");
  await page.getByTestId("settings-preset-item-custom").click();

  // 选中即实例化草稿:chat 切片 base_url 为空、模型行空(manual)。
  // `settings-base-url` 只在 byok 详情页渲染 —— 它可见即编辑器已就位。
  const baseUrlInput = page.getByTestId("settings-base-url");
  await expect(baseUrlInput).toBeVisible();
  await baseUrlInput.clear();
  await baseUrlInput.fill(opts.baseUrl);

  if (opts.apiKey) {
    const apiKeyInput = page.getByTestId("settings-api-key");
    await apiKeyInput.clear();
    await apiKeyInput.fill(opts.apiKey);
  }

  // 模型 id 逐行编辑(旧 `settings-model` 单输入框已在 #105 删除)。
  const modelInput = page.getByTestId("settings-model-id-0");
  await modelInput.clear();
  await modelInput.fill(opts.model);

  if (opts.thinking) {
    const thinkingCheckbox = page.getByTestId("settings-thinking");
    if (!(await thinkingCheckbox.isChecked())) {
      await thinkingCheckbox.check();
    }
  }

  await page.getByTestId("settings-detail-save").click();
  await waitForProjection(page, opts);
  return readActiveProvider(page, opts);
}

/**
 * 等保存落定:新增条目「新增即生效」→ active 投影到 llm 快照
 * (model / baseUrl 更新)且 activeModelId = `<provider_id>:<model_id>`。
 * zustand persist 落盘有 debounce,轮询 localStorage 比固定等待更稳。
 *
 * 注意:**不能等 apiKey** —— partialize 自 v30 起把 llm.apiKey scrub 成 ""
 * (key 只在 OS keychain),等它必然超时。
 */
export async function waitForProjection(
  page: Page,
  opts: { baseUrl: string; model: string },
): Promise<void> {
  await page.waitForFunction(
    (want) => {
      const raw = localStorage.getItem("kaya");
      if (!raw) return false;
      try {
        const state = (
          JSON.parse(raw) as {
            state?: { llm?: Record<string, unknown>; activeModelId?: string };
          }
        ).state;
        const llm = state?.llm;
        if (!llm) return false;
        if (llm.model !== want.model) return false;
        if (llm.baseUrl !== want.baseUrl) return false;
        return (state?.activeModelId ?? "").endsWith(`:${want.model}`);
      } catch {
        return false;
      }
    },
    { baseUrl: opts.baseUrl, model: opts.model },
    { timeout: 15_000 },
  );
}

/**
 * 读当前 active 的 provider id(取自 activeModelId 的 provider 段)。
 *
 * 返回类型用 `Omit<..., "fetchSettled">`(项目既有写法见
 * `src/components/settings/models/providerDraft.ts` 的
 * `providerToDraft(p): Omit<ProviderDraft, "apiKey">`):抓取是否落定由
 * `createByokProvider` 判定(它掌握抓取前后的指示文本),本函数不返回该
 * 字段 —— 早前这里声明成完整的 `ByokProviderResult` 却少返
 * `fetchSettled`,是 TS2741。
 */
export async function readActiveProvider(
  page: Page,
  opts: { baseUrl: string; model: string },
): Promise<ByokProviderResult> {
  const activeModelId = await page.evaluate(() => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return "";
    try {
      return (
        (
          JSON.parse(raw) as { state?: { activeModelId?: string } }
        ).state?.activeModelId ?? ""
      );
    } catch {
      return "";
    }
  });
  return {
    baseUrl: opts.baseUrl,
    model: opts.model,
    providerId: activeModelId.split(":")[0] ?? "",
  };
}

/**
 * 读 keychain 里的 provider key(证明「key 进 keychain、库文件/内存快照
 * 不存明文」这条不变量)。shim 的 secret_get 与生产同形:
 * `invoke("secret_get", { key })`。
 */
export async function readProviderKeyFromKeychain(
  page: Page,
  providerId: string,
): Promise<string | null> {
  return page.evaluate(async (pid) => {
    const tauri = (
      window as unknown as {
        __TAURI_INTERNALS__?: {
          invoke: (cmd: string, args?: unknown) => Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    if (!tauri) return null;
    return (await tauri.invoke("secret_get", {
      key: `llm_api_key_${pid}`,
    })) as string | null;
  }, providerId);
}
