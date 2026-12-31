// 滚轮滚动回归测试(round-147):
// xterm 6.1 的新 scrollable(StandardWheelEvent)优先读合成事件的旧式
// `wheelDeltaY`(定义时)→ deltaY=wheelDeltaY/120。真实滚轮事件的 wheelDeltaY
// 向上为正(+120/格)。Terminal.tsx 的合成 WheelEvent 之前只透传 deltaY(向上
// 为负),浏览器把 deltaY 镜像进 wheelDeltaY → 方向反转:滚轮上滚在底部被钳住
// 不动(scrollTop 不变化),用户报告"滚轮不跟进滚动 / 滚动条滚动时文字混乱"。
// 修复:合成事件透传 wheelDeltaX/Y/Z,保住真实方向约定。
//
// 本测试直接断言滚轮上滚后 scrollTop / ydisp 下降(滚动真的发生且方向正确)。
// 修复前:scrollTop 卡在 scrollHeight-height(底部),ydisp 不动。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const SEED = {
  llm: {
    provider: "openai-compatible",
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "sk-test",
    model: "deepseek-v4-flash",
    reasoningModel: "deepseek-reasoner",
    thinking: false,
    maxContextMessages: 50,
  },
  shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
  terminal: {
    tabs: [
      { id: "tab_seed_1", title: "shell", createdAt: 1, sessionId: "", cwd: "~/.kaya", hasForeground: false, status: "alive" as const },
    ],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
};
const PANE_A = "tab_seed_1";

async function scrollState(page: Page): Promise<{ scrollTop: number; ydisp: number; ybase: number }> {
  return page.evaluate((pid) => {
    const terms = (window as unknown as { __YH_XTERMS__?: Map<string, unknown> }).__YH_XTERMS__;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const term = terms?.get(pid) as any;
    const sc = term?._core?._viewport?._scrollableElement?._scrollable;
    return {
      scrollTop: sc?._state?.scrollTop ?? -1,
      ydisp: term?._core?.buffer?.ydisp ?? -1,
      ybase: term?._core?.buffer?.ybase ?? -1,
    };
  }, PANE_A);
}

for (const webgl of [false, true]) {
  test(`滚轮上滚滚进 scrollback(${webgl ? "WebGL" : "DOM"} renderer)`, async ({ page }) => {
    await installTauriShim(page);
    await page.addInitScript((useWebgl) => {
      window.__YH_E2E__.setPerTabShellSessionIds(true);
      (window as unknown as Record<string, unknown>).__YH_FORCE_DOM_RENDERER__ = !useWebgl;
    }, webgl);
    await seedStore(page, SEED);
    await page.goto("/");
    await waitForBoot(page);

    // 注入大量输出制造 scrollback
    await page.evaluate((sid) => {
      let out = "";
      for (let i = 0; i < 200; i++) out += `SHELL-LINE-${String(i).padStart(3, "0")}\r\n`;
      window.__YH_E2E__.sendShellOutput(sid, out);
    }, `e2e-session-${PANE_A}`);
    await page.waitForTimeout(300);

    const before = await scrollState(page);
    expect(before.ybase).toBeGreaterThan(0); // 确认有 scrollback
    expect(before.ydisp).toBe(before.ybase); // 起始在底部

    // 滚轮上滚
    const leaf = page.locator(`.pane-leaf[data-pane-id="${PANE_A}"]`);
    const box = await leaf.boundingBox();
    await page.mouse.move(box!.x + box!.width / 2, box!.y + box!.height / 2);
    for (let i = 0; i < 8; i++) {
      await page.mouse.wheel(0, -250);
      await page.waitForTimeout(60);
    }
    await page.waitForTimeout(400);

    const after = await scrollState(page);
    // 滚轮上滚 → scrollTop 与 ydisp 必须下降(滚进了 scrollback)。
    // 修复前:scrollTop 卡在底部不变,ydisp 不动。
    expect(after.scrollTop).toBeLessThan(before.scrollTop);
    expect(after.ydisp).toBeLessThan(before.ydisp);
  });
}
