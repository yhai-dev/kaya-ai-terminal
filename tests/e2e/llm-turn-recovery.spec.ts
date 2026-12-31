import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import type { Page } from "@playwright/test";
import type { useStore } from "../../src/lib/store";

declare global {
  interface Window {
    __zustandStore__?: typeof useStore;
  }
}

// 真实页面boot/reload/持久化与listener，只有后端用精确wire shim替身。
async function seedRecovery(page: Page, mode: "legacy" | "persisted") {
  await installTauriShim(page);
  await page.addInitScript((mode) => {
    if (localStorage.getItem("kaya")) return;
    const identity = { process_epoch: "e2e-process", runtime_turn_id: "runtime", conversation_id: "conv", turn_id: "turn", turn_origin: "desktop", owner_view_id: "owner", chat_session_id: "session", inline_optimize_attempt_id: null };
    const turn = { identity, live: true, current_holder: true, ui_finished: false, watermark: 2, display_events: [{ kind: "text_delta", message_id: "msg", delta: "恢复后的文本" }] };
    sessionStorage.setItem("kaya.turn.owner", "owner");
    sessionStorage.setItem("kaya.turn.ticket", JSON.stringify(identity));
    sessionStorage.setItem("kaya.test.turnRecovery", JSON.stringify({ snapshot: { process_epoch: "e2e-process", registry_revision: 1, watermark: 2, turns: [turn] }, recovery: { process_epoch: "e2e-process", watermark: 2, turns: [turn], messages: [], recovery_unavailable: false } }));
    localStorage.setItem("kaya", JSON.stringify({ version: mode === "legacy" ? 22 : 69, state: {
      ...(mode === "persisted" ? {
        activeModelId: "m_aaaa0001", modelLibrarySynced: true,
      } : {}),
      locale: "zh-CN", chatSessionId: "session", chatSessionStartedAt: Date.now(), currentConversationId: "conv",
      messages: [{ id: "ui-msg", role: "assistant", content: "旧片段", createdAt: 1, turnIdentity: identity, rustMessageId: "msg", lastEventSeq: 1 }],
      shell: { shell: "/bin/zsh", cwd: "~/.kaya", sessionId: null },
      terminal: { tabs: [{ id: "tab", title: "shell", cwd: "~/.kaya", status: "alive", createdAt: 1 }], activeTabId: "tab" },
      llm: { provider: "openai-compatible", baseUrl: "https://fake.invalid/v1", apiKey: "fake", model: "fake", thinking: false, maxContextMessages: 50 },
    } }));
  }, mode);
}

async function expectAttach(page: Page) {
  await expect.poll(() => page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter((call) => call.cmd === "llm_attach_current_turn").map((call) => call.args))).toEqual([
      { args: expect.objectContaining({
        process_epoch: "e2e-process", runtime_turn_id: "runtime", conversation_id: "conv",
        turn_id: "turn", owner_view_id: "owner", chat_session_id: "session",
      }) },
    ]);
}

async function expectSelection(page: Page, id: string, catalogContainsSelection: boolean) {
  await expect.poll(() => page.evaluate(({ id }) => {
    const { activeModelId, currentConversationId, modelProfiles, modelLibraryProviders } = window.__zustandStore__!.getState();
    return {
      activeModelId, currentConversationId,
      catalogLoaded: modelLibraryProviders.length > 0,
      inCatalog: modelProfiles.some((p) => p.id === id),
    };
  }, { id })).toEqual({ activeModelId: id, currentConversationId: "conv", catalogLoaded: true, inCatalog: catalogContainsSelection });
}

async function expectRecoveryAfterReload(page: Page) {
  await expect(page.getByText("恢复后的文本", { exact: true })).toBeVisible();
  await expectAttach(page);
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter((call) => call.cmd === "codex_runtime_prepare_switch"))).toEqual([]);
  await page.reload();
  await expect(page.getByText("恢复后的文本", { exact: true })).toBeVisible();
  await expectAttach(page);
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter((call) => call.cmd === "codex_runtime_prepare_switch"))).toEqual([]);
  await page.evaluate(() => {
    const identity = JSON.parse(sessionStorage.getItem("kaya.turn.ticket")!);
    const emit = window.__YH_E2E__.emitLlmEvent;
    const payload = { kind: "text_delta", conversation_id: "conv", turn_id: "turn", turn_origin: "desktop", turn_identity: { ...identity, turn_origin: "desktop", inline_optimize_attempt_id: null }, message_id: "msg", delta: "，续写", event_seq: 3, ts: 3 };
    emit(payload); emit(payload);
  });
  await expect(page.getByText("恢复后的文本，续写", { exact: true })).toBeVisible();
  expect(await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls())).toHaveLength(0);
}

test("reload恢复同owner/session的live turn，目录暂缺仍保留原选择并仅续写一次", async ({ page }) => {
  await seedRecovery(page, "legacy");
  await page.goto("/");
  await expect.poll(() => page.evaluate(() => window.__zustandStore__!.getState().activeModelId)).toMatch(/^p_e2e.*:fake$/);
  const id = await page.evaluate(() => window.__zustandStore__!.getState().activeModelId);
  await expectSelection(page, id, true);
  await expectRecoveryAfterReload(page);
  await expectSelection(page, id, false);
});

test("同供应商已迁移的精确模型跨重载仍可见并恢复原回合", async ({ page }) => {
  await seedRecovery(page, "persisted");
  await page.addInitScript(() => {
    if (sessionStorage.getItem("kaya.test.recoveryLibrary")) return;
    sessionStorage.setItem("kaya.test.recoveryLibrary", JSON.stringify([{
      id: "p_fixture00", name: "Persistent provider", legacy_entry_id: "m_aaaa0001",
      chat: { base_url: "https://fake.invalid/v1", reasoning_model: "", thinking: "off", max_context_messages: 50 },
      anthropic: null, openai: null, models: [{ id: "first" }, { id: "fake" }],
    }]));
  });
  await page.goto("/");
  await expectSelection(page, "p_fixture00:fake", true);
  await expectRecoveryAfterReload(page);
  await expectSelection(page, "p_fixture00:fake", true);
});
