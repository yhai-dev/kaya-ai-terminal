import { test } from "node:test";
import assert from "node:assert/strict";
import { createPage, terminalType } from "../tests/live/webdriver-page.mjs";

test("terminal input emits beforeinput through the actual overlay", async () => {
  const calls = [];
  const element = {
    click: async () => {},
    isDisplayed: async () => true,
    dispatchEvent(event) { calls.push([event.type, event.data ?? event.key]); },
    execute: async (script, value) => script(element, value),
  };
  const browser = {
    $: () => element,
    performActions: async (sequence) => { calls.push(["actions", ...sequence[0].actions.map((a) => a.value)]); },
    deleteSession: async () => {},
  };
  globalThis.KeyboardEvent = class { constructor(type, init) { this.type = type; this.key = init.key; } };
  globalThis.InputEvent = class { constructor(type, init) { this.type = type; this.data = init.data; } };
  try {
    const page = await createPage({ browser });
    await terminalType("pane-1", "a\n", { delay: 0 });
    assert.deepEqual(calls, [
      ["keydown", "a"], ["beforeinput", "a"], ["keyup", "a"],
      ["actions", "", ""],
    ]);
    await page.close();
  } finally {
    delete globalThis.KeyboardEvent;
    delete globalThis.InputEvent;
  }
});
