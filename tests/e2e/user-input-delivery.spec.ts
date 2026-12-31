import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";

test("fixed Channel failure is visible and only explicit Ctrl+C carries recovery", async ({ page }) => {
  await installTauriShim(page);
  await page.goto("/");
  await expect(page.locator(".terminal-body").first()).toBeVisible({ timeout: 15000 });
  await expect.poll(() => page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__?: { getState(): { terminal: { tabs: Array<{ panes: Record<string, { sessionId: string; status: string }> }> } } } }).__zustandStore__;
    return store?.getState().terminal.tabs.some(tab => Object.values(tab.panes ?? {}).some(pane => pane.status === "alive" && Boolean(pane.sessionId))) ?? false;
  })).toBe(true);
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const internal = w.__TAURI_INTERNALS__ as { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
    const original = internal.invoke;
    const inputs: Array<{ data: string; input_sequence: string; manual_cancel?: boolean }> = [];
    w.__inputDeliveryFixture = inputs;
    internal.invoke = async (cmd, payload) => {
      if (cmd !== "write_to_shell") return original(cmd, payload);
      const p = payload as { args: typeof inputs[number]; completion: { toJSON(): string } };
      inputs.push(p.args);
      const id = p.completion.toJSON().slice(12);
      const callback = w[`_tauri_cb_${id}`] as (data: unknown) => void;
      callback({ index: 0, message: { code: p.args.manual_cancel ? "written" : "write_domain_busy", high_water: p.args.input_sequence } });
      callback({ index: 1, end: true });
    };
  });
  await page.locator(".terminal-body").first().click();
  await page.keyboard.type("x");
  await expect(page.getByText(/输入未完整送达|Input was not fully delivered/)).toBeVisible();
  await page.keyboard.press("Control+c");
  await expect.poll(() => page.evaluate(() => {
    const values = (window as unknown as { __inputDeliveryFixture: Array<{ manual_cancel?: boolean }> }).__inputDeliveryFixture;
    return values.some(value => value.manual_cancel === true);
  })).toBe(true);
  const inputs = await page.evaluate(() => (window as unknown as { __inputDeliveryFixture: Array<{ data: string; input_sequence: string; manual_cancel?: boolean }> }).__inputDeliveryFixture);
  const recovery = inputs.find(value => value.manual_cancel)!;
  expect(recovery.data).toBe("\x03");
  expect(inputs.filter(value => value.data !== "\x03").every(value => !value.manual_cancel)).toBe(true);
  expect(BigInt(recovery.input_sequence)).toBeGreaterThan(BigInt(inputs[0].input_sequence));
});
