// tests/e2e/terminal-scrollback-protection.spec.ts
//
// round-144 (2026-08-05) + round-145 (2026-08-06): kimi code / Claude Code
// 等 normal-buffer TUI 在 SIGWINCH 时全量重绘, 实测字节序为
// `ESC[?2026h ESC[2J ESC[H ESC[3J <全量重印> ESC[?2026l`(?2026h 同步帧内)。
//
// 本 spec 锁两条(round-145 语义):
//   1) **同步帧内的全量重绘 triplet(2J…3J)放行** —— 恢复真终端 replace
//      语义:3J trim 旧 scrollback, 全量重印重建最新 transcript;重复
//      重绘不累积副本(round-144 无条件剥 3J 会把每次重绘整段追加到
//      scrollback 末尾 —— 2026-08-06 用户报告 "kimi 内容自动追加到上下
//      文末尾" 的根因)。
//   2) **同步帧外的 3J(shell `clear` 的 `ESC[H ESC[2J ESC[3J`)仍剥
//      离** —— 保留 round-144 的 clear 语义:clear 只清可视区(内容随
//      scrollOnEraseInDisplay 进 scrollback), 不清 scrollback。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { IS_WINDOWS_HOST } from "./helpers/hotkey";

async function setup(page: Page, initialViewport = { width: 1415, height: 900 }) {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: { provider: "openai-compatible", baseUrl: "https://api.deepseek.com/v1", apiKey: "sk-test", model: "deepseek-v4-flash", reasoningModel: "deepseek-v4-flash", thinking: false, maxContextMessages: 50 },
          shell: { shell: "/bin/zsh", cwd: "/tmp" },
          scrubLevel: "aggressive",
          debugCapture: false,
          chatSessionId: "s_sbprot",
          chatSessionStartedAt: 1,
          messages: [],
          currentConversationId: "",
          searchProviders: [],
          locale: undefined,
          viewMode: "terminal-focused",
          lastActivePane: "terminal",
          fontSize: 12.5,
          terminal: {
            tabs: [{
              id: "tab-sbprot",
              sessionId: "",
              title: "shell",
              cwd: "/tmp",
              hasForeground: false,
              status: "pending",
              createdAt: 1,
            }],
            activeTabId: "tab-sbprot",
          },
        },
        version: 27,
      }),
    );
  });
  await page.setViewportSize(initialViewport);
  await page.goto("/");
  await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
  await page.waitForTimeout(1500);
}

// React fiber walk → 真实 xterm 实例(dev build)。⚠️ 本 spec 是全仓库唯一
// 用 `__reactFiber` 内省 React 内部结构读 buffer 状态的用例(其余 spec 读
// `.xterm-rows` DOM 或 invoke log)—— 这是唯一能拿到 baseY/viewportY 断言
// 滚动位置的手段;对 React 19 内部结构变更脆弱, 若未来该断言退化为不稳定,
// 优先考虑用公开 API(如 marker / onScroll)替代, 而不是删除本条锁。
const getTermInPage = (): any => {
  const root = document.querySelector(".terminal-body") as HTMLElement | null;
  if (!root) return null;
  const key = Object.keys(root).find((k) => k.startsWith("__reactFiber"));
  if (!key) return null;
  let fiber: any = (root as any)[key];
  const seen = new Set();
  while (fiber) {
    if (seen.has(fiber)) break;
    seen.add(fiber);
    const mps = fiber.memoizedProps;
    if (mps && mps.termRef && mps.termRef.current) return mps.termRef.current;
    // v31: Terminal 的 props 从 { tab } 换成 { tabId, pane } —— 匹配
    // mps.pane(单 pane tab 同样命中)。mps.tab 保留只是防御旧调用点。
    if (mps && (mps.tab || mps.pane) && fiber.memoizedState) {
      let h = fiber.memoizedState;
      while (h) {
        const v = h.memoizedState;
        if (v && v.current && v.current.buffer && typeof v.current.write === "function") return v.current;
        h = h.next;
      }
    }
    fiber = fiber.return;
  }
  return null;
};

async function bufferSnap(page: Page): Promise<Record<string, unknown>> {
  return page.evaluate((fnSrc) => {
    const fn = new Function("return " + fnSrc)();
    const term = fn();
    if (!term) return { found: false };
    const b = term.buffer.normal;
    const lines: string[] = [];
    for (let i = 0; i < b.length; i++) {
      lines.push(b.getLine(i)?.translateToString(true) ?? "");
    }
    return {
      found: true,
      baseY: b.baseY,
      viewportY: b.viewportY,
      length: b.length,
      cols: term.cols,
      rows: term.rows,
      prevCount: lines.filter((l) => l.startsWith("previous-output-")).length,
      redrawCount: lines.filter((l) => l.startsWith("redraw-output-")).length,
      firstVisibleText: (document.querySelector(".xterm-rows > div") as HTMLElement | null)?.textContent?.slice(0, 24) ?? "?",
    };
  }, getTermInPage.toString());
}

async function sendShell(page: Page, data: string) {
  await page.evaluate((d) => {
    (window as unknown as { __YH_E2E__: { sendShellOutput: (s: string, d: string, k?: string) => void } })
      .__YH_E2E__.sendShellOutput("e2e-session", d, "stdout");
  }, data);
}

test.describe("scrollback survives TUI resize redraw (round-144/145)", () => {
  test("sync-frame full redraw replaces scrollback instead of appending (round-145)", async ({ page }) => {
    await setup(page);

    // 1. 200 行 shell 输出 → 真实 scrollback
    for (let i = 0; i < 200; i++) {
      await sendShell(page, `previous-output-${i}\r\n`);
    }
    await page.waitForTimeout(500);
    const before = await bufferSnap(page);
    expect(before.found).toBe(true);
    expect(before.prevCount).toBe(200);
    expect((before.baseY as number) > 0).toBe(true);

    // 2. 窗口宽度变化(cols 变)→ kaya scheduleFit 写 ED 2J + SIGWINCH
    await page.setViewportSize({ width: 800, height: 900 });
    await page.waitForTimeout(1000);

    // 3. kimi code 的 SIGWINCH 全量重绘(实测捕获字节序, ?2026h 同步帧内):
    //    2J + H + 3J + 全量重印(80 行)。round-145: 3J 放行 → replace 语义,
    //    旧 scrollback 被 trim, 重印重建最新内容。
    const redrawFrame =
      "\x1b[?2026h\x1b[2J\x1b[H\x1b[3J" +
      Array.from({ length: 80 }, (_, i) => `redraw-output-${i}\r\n`).join("") +
      "\x1b[?2026l";
    await sendShell(page, redrawFrame);
    await page.waitForTimeout(500);

    const after = await bufferSnap(page);
    // Lock 1: 旧 scrollback 被 3J trim(replace 语义 —— 重绘 TUI 拥有整个
    // buffer;真实 kimi 会把全量 transcript 重印回来, 这里用 80 行模拟)。
    expect(
      after.prevCount,
      `同步帧全量重绘后旧 scrollback 应被 trim, 实际 prevCount=${after.prevCount}`,
    ).toBe(0);
    // Lock 2: 重印内容完整重建(80 行全在 buffer 里)。
    expect(
      after.redrawCount,
      `重印内容必须完整, 实际 redrawCount=${after.redrawCount}`,
    ).toBe(80);

    // 4. 第二次全量重绘(下次 resize)—— round-144 的 bug 会把整段再追加
    //    一份(80→160);round-145 replace 语义下副本不累积。
    await sendShell(page, redrawFrame);
    await page.waitForTimeout(500);
    const second = await bufferSnap(page);
    expect(
      second.redrawCount,
      `重复全量重绘不得累积副本, 实际 redrawCount=${second.redrawCount}`,
    ).toBe(80);
  });

  test("bare shell clear (ESC[H ESC[2J ESC[3J, no sync frame) still preserves scrollback (round-144)", async ({ page }) => {
    await setup(page);

    for (let i = 0; i < 200; i++) {
      await sendShell(page, `previous-output-${i}\r\n`);
    }
    await page.waitForTimeout(500);
    const before = await bufferSnap(page);
    expect(before.prevCount).toBe(200);

    // macOS `clear`(ncurses)字节序 —— 无 ?2026 同步包裹 → 3J 仍剥离,
    // 2J 清可视区(scrollOnEraseInDisplay 把被清行滚进 scrollback),
    // 用户滚动历史完整保留。
    // 2026-10-10 Windows 平台分支:ConPTY 吞 ?2026h,帧判定不可用,
    // Windows 上 ED3 一律按完整清屏意图放行(见 terminalTabs.ts 文件头
    // 同日期一节)—— 裸 clear 连 scrollback 一起清(真终端 replace
    // 语义,「clear 误清 scrollback 代价 < 重绘重复刷屏」的刻意取舍)。
    await sendShell(page, "\x1b[H\x1b[2J\x1b[3J");
    await page.waitForTimeout(500);

    const after = await bufferSnap(page);
    if (IS_WINDOWS_HOST) {
      expect(
        after.prevCount,
        `Windows 上裸 clear 的 3J 放行, scrollback 被 trim, 实际 prevCount=${after.prevCount}`,
      ).toBe(0);
    } else {
      expect(
        after.prevCount,
        `裸 clear 的 3J 必须仍被剥离, scrollback 完整, 实际 prevCount=${after.prevCount}`,
      ).toBe(200);
      expect(
        (after.baseY as number) > 0,
        `baseY 不得塌缩为 0(3J 被剥离), 实际 baseY=${after.baseY}`,
      ).toBe(true);
    }
  });
});
