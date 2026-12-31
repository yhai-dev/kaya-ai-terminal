import { beforeEach, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import { __resetProviderCatalogCacheForTests, providerCatalogContracts } from "../providerCatalog";
import { providerModelToProfile, type ModelProvider } from "../modelLibrary";
import { loadModelLibraryIntoStore } from "../modelProfiles";
import { useStore } from "../store";
const provider: ModelProvider = { id: "p_12345678", name: "Test", preset_id: "future-subscription", auth_kind: "oauth", chat: null, anthropic: null, openai: { base_url: "https://fake.invalid/v1", wire: "responses" }, models: [{ id: "test" }] };
beforeEach(() => { __resetProviderCatalogCacheForTests(); invokeMock.mockReset(); useStore.setState({ legacyChatProfiles: [], activeModelId: "builtin" }); });
it("冷启动投影等待轻量事实并排除新增同 flavor preset", async () => {
  let resolve!: (v: unknown) => void;
  let started!: () => void;
  const contractsStarted = new Promise<void>((r) => { started = r; });
  invokeMock.mockImplementation((cmd) => cmd === "model_library_list" ? Promise.resolve([provider]) : new Promise((r) => { resolve = r; started(); }));
  expect(providerModelToProfile(provider, provider.models[0])).toBeNull();
  const pending = loadModelLibraryIntoStore();
  await contractsStarted;
  expect(invokeMock).toHaveBeenCalledWith("provider_catalog_contracts", undefined);
  resolve([{ id: "future-subscription", upstream_flavor: "chatgpt_responses" }]);
  await pending;
  expect(useStore.getState().modelProfiles.some((p) => p.id.startsWith(provider.id))).toBe(false);
});
it("等待目录契约的旧 List 不得覆盖更新的库", async () => {
  let release!: (rows: unknown) => void;
  let started!: () => void;
  const contractsStarted = new Promise<void>((resolve) => { started = resolve; });
  let reads = 0;
  invokeMock.mockImplementation(async (cmd) => {
    if (cmd === "model_library_list") return ++reads === 1 ? [provider] : [];
    if (cmd === "provider_catalog_contracts") return new Promise((resolve) => { release = resolve; started(); });
    return undefined;
  });
  const old = loadModelLibraryIntoStore();
  await contractsStarted;
  const fresh = loadModelLibraryIntoStore();
  release([]);
  expect(await fresh).toBe("published");
  expect(await old).toBe("superseded");
  expect(useStore.getState().modelLibraryProviders).toEqual([]);
});

it("IPC 失败保持未知,下一次可重试", async () => {
  invokeMock.mockRejectedValueOnce(new Error("fake"));
  await expect(providerCatalogContracts()).rejects.toThrow("fake");
  expect(providerModelToProfile(provider, provider.models[0])).toBeNull();
  invokeMock.mockResolvedValueOnce([]);
  await providerCatalogContracts();
  expect(providerModelToProfile(provider, provider.models[0])).not.toBeNull();
});
it("畸形目录不把未知缓存为确认空目录", async () => {
  const { loadProviderCatalog, cachedProviderCatalog, cachedProviderContracts } = await import("../providerCatalog");
  invokeMock.mockResolvedValueOnce(undefined);
  await loadProviderCatalog();
  expect(cachedProviderCatalog()).toBeNull();
  expect(cachedProviderContracts()).toBeNull();
  invokeMock.mockResolvedValueOnce([]);
  await loadProviderCatalog();
  expect(cachedProviderCatalog()).toEqual([]);
  expect(cachedProviderContracts()).toEqual([]);
});
