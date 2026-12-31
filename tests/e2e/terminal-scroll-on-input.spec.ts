// 用户输入回滚底部回归测试(2026-09-05 用户报告):
// 「ps aux 之后,先往上移动一点,再敲其他命令」viewport 不自动回到最新 —
// iTerm2 / xterm.js 默认行为(scrollOnUserInput: true)是任何用户输入都把
// viewport 拉回底部。根因:kaya 用自研 overlay <textarea> + encodeKey 替代了
// xterm 的输入管道(terminalKeys.ts),xterm 内部的 keydown handler /
// triggerDataEvent(scrollOnUserInput 的实现位置)从此不再执行,而 kaya 侧
// 没有任何等价的 scrollToBottom。修复:writeToPty(所有用户输入的唯一漏斗)
// 在写 PTY 前 scrollToBottom;xterm 应答回路(term.onData,round-140)不算
// 用户输入,显式跳过。
// 「ps aux 之后」只是复现条件的前半:必须先有足够输出撑出 scrollback 才能
// 上滚 —— 本测试用 200 行合成输出达到同一前提。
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

async function scrollPos(page: Page): Promise<{ ydisp: number; ybase: number }> {
  return page.evaluate((pid) => {
    const terms = (window as unknown as { __YH_XTERMS__?: Map<string, unknown> }).__YH_XTERMS__;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const term = terms?.get(pid) as any;
    return {
      ydisp: term?._core?.buffer?.ydisp ?? -1,
      ybase: term?._core?.buffer?.ybase ?? -1,
    };
  }, PANE_A);
}

async function scrollUp(page: Page, lines: number) {
  await page.evaluate(
    ({ pid, n }) => {
      const terms = (window as unknown as { __YH_XTERMS__?: Map<string, unknown> }).__YH_XTERMS__;
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      (terms?.get(pid) as any)?.scrollLines(-n);
    },
    { pid: PANE_A, n: lines },
  );
}

test("上滚后键入字符 → viewport 自动回到底部(iTerm2 scrollOnUserInput 语义)", async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setPerTabShellSessionIds(true);
  });
  await seedStore(page, SEED);
  await page.goto("/");
  await waitForBoot(page);

  // 注入大量输出制造 scrollback(等价于用户跑 ps aux)
  await page.evaluate((sid) => {
    let out = "";
    for (let i = 0; i < 200; i++) out += `SHELL-LINE-${String(i).padStart(3, "0")}\r\n`;
    window.__YH_E2E__.sendShellOutput(sid, out);
  }, `e2e-session-${PANE_A}`);
  await page.waitForTimeout(300);

  const atBottom = await scrollPos(page);
  expect(atBottom.ybase).toBeGreaterThan(0);
  expect(atBottom.ydisp).toBe(atBottom.ybase);

  // 用户上滚一点
  await scrollUp(page, 10);
  const scrolled = await scrollPos(page);
  expect(scrolled.ydisp).toBeLessThan(scrolled.ybase);

  // 敲普通字符(走 beforeinput → writeToPty 路径)→ 必须回到底部
  await page.getByTestId("terminal-overlay").focus();
  await page.keyboard.type("a");
  await page.waitForTimeout(200);
  const afterChar = await scrollPos(page);
  expect(afterChar.ydisp).toBe(afterChar.ybase);

  // 再上滚,敲结构键(走 keydown encodeKey "send" 路径)→ 同样回到底部
  await scrollUp(page, 10);
  const scrolled2 = await scrollPos(page);
  expect(scrolled2.ydisp).toBeLessThan(scrolled2.ybase);
  await page.keyboard.press("Enter");
  await page.waitForTimeout(200);
  const afterEnter = await scrollPos(page);
  expect(afterEnter.ydisp).toBe(afterEnter.ybase);
});
