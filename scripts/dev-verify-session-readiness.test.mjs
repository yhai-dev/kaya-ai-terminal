import { test } from "node:test";
import assert from "node:assert/strict";
import { createPage } from "../tests/live/webdriver-page.mjs";
import { prepareWorkspaceTab } from "../tests/live/scenarios/kimi.mjs";

test("workspace input waits for the pane PTY session to be registered", async () => {
  let pane = "old";
  const element = { click: async () => {}, isDisplayed: async () => true, execute: async () => {} };
  const browser = {
    $: (selector) => selector.includes("modal--settings")
      ? { click: async () => {}, isDisplayed: async () => true }
      : element,
    $$: async () => [],
    performActions: async () => {},
    executeAsync: async (script, request) => {
      let result;
      await script(request, (value) => { result = value; });
      return result;
    },
    deleteSession: async () => {},
  };
  globalThis.window = {
    __verifyReadOnly: async (request) => {
      if (request.operation === "active_pane") {
        const current = pane;
        pane = "new";
        return { ok: true, value: current };
      }
      if (request.operation === "pane_session_id") return { ok: true, value: null };
      return { ok: true, value: "/tmp/test-home" };
    },
  };
  try {
    const page = await createPage({ browser });
    await assert.rejects(prepareWorkspaceTab({
      signal: new AbortController().signal,
      runHome: "/tmp/test-home",
      sessionTimeoutMs: 5,
    }), /wait_for_timeout/);
    await page.close();
  } finally {
    delete globalThis.window;
  }
});
