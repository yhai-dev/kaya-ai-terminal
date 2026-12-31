import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";

test("shim migrates auto protocols once and preserves later explicit user protocols", async ({ page }) => {
  await installTauriShim(page);
  await page.goto("/");
  const result = await page.evaluate(async () => {
    const api = window.__YH_E2E__;
    api.setModelLibrary([{ id: "p_aaaa0001", name: "Fixture", chat: null, anthropic: null,
      openai: { base_url: "https://example.invalid/v1" },
      models: [{ id: "auto", source: "auto", protocols: ["chat"] }, { id: "manual", protocols: ["anthropic"] }] }]);
    const invoke = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<any> } }).__TAURI_INTERNALS__.invoke;
    const first = await invoke("model_library_list");
    const snapshot = await invoke("model_library_editor_get", { providerId: first[0].id });
    const provider = structuredClone(snapshot.provider);
    provider.models[0].protocols = ["anthropic"];
    await invoke("model_library_upsert", { provider, edit: { kind: "update", expected_revision: snapshot.revision, restore_model_ids: [] } });
    const second = await invoke("model_library_list");
    return { first, second };
  });
  expect(result.first[0].models[0].protocols).toBeUndefined();
  expect(result.first[0].models[1].protocols).toEqual(["anthropic"]);
  expect(result.second[0].models[0].protocols).toEqual(["anthropic"]);
});
