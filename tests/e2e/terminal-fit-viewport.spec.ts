import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

// 2026-10-12 回归:终端最后一行被裁掉 ~13px(用户实报「tab 最底部只显示
// 一半」,Windows 本机 + e2e Chromium 同复现)。根因:FitAddon.
// proposeDimensions 读的是 xterm 元素**父级**(.terminal-body)的
// computed height —— 在 `box-sizing: border-box` 下包含父级自身的
// 6px+8px 垂直 padding,而它只减 xterm 元素自己的 padding(0),于是
// 可用高度被高估 14px:rows = floor(883/18) = 49,49×18 = 882px 的
// screen 塞进 869px 的容器,最后一行被 .terminal-body 的
// overflow:hidden 裁掉大半。修复:xterm 挂到 .terminal-body 内一个
// 无 padding 的 .terminal-fit 包裹层上,FitAddon 量到的就是真实
// 内容区高度。本 spec 锁定:screen 高度(rows×cell)不得超过容器。
test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-test",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: "e2e-session",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
        },
        version: 16,
      }),
    );
  });
});

async function measureOverflow(page: import("@playwright/test").Page) {
  return page.evaluate(() => {
    const w = window as unknown as { __YH_XTERMS__?: Map<string, any> };
    const term = w.__YH_XTERMS__?.values().next().value;
    if (!term) return { error: "no term" as const };
    // cellH 读的是 xterm beta 私有内部字段(6.1.0-beta.300 无稳定性
    // 承诺):升级 xterm 时若此 spec 以 NaN 断言失败,先查这里的字段路径。
    const cellH = term._core?._renderService?.dimensions?.css?.cell
      ?.height as number;
    const containerH = (term.element as HTMLElement).clientHeight;
    const screenH = term.rows * cellH;
    return {
      rows: term.rows,
      cellH,
      containerH,
      screenH,
      overflow: screenH - containerH,
    };
  });
}

for (const vp of [
  { width: 1680, height: 959 },
  { width: 1440, height: 900 },
  { width: 1280, height: 803 },
]) {
  test(`terminal fit: screen rows*cell 不溢出容器 (${vp.width}x${vp.height})`, async ({
    page,
  }) => {
    await page.setViewportSize(vp);
    await page.goto("/");
    await expect(page.locator(".terminal-body")).toBeVisible({
      timeout: 15_000,
    });
    await waitForBoot(page, { timeout: 15_000 });
    // 不睡固定墙钟(时序反模式 §3「异步未落定即读」):fit 经
    // fonts.ready → RO → scheduleFit debounce 链落定,boot 期侧栏/面板
    // 挂载还会短暂改变容器几何(settling 期间 rows 非单调,2026-10-13
    // 发版 review round-2 实测)—— 双向收敛条件都放进 poll 谓词,直到
    // 溢出同时满足上界与下界才放行;poll 之后不再留单次点读断言(点读
    // 会撞上「容器已变大、rows 还停在中间态」的瞬态)。fonts 未就绪时
    // cellH/overflow 为 NaN,比较为 false 继续等。
    await expect
      .poll(
        async () => {
          const m = await measureOverflow(page);
          const overflow = m.overflow ?? Number.NaN;
          const cellH = m.cellH ?? 18;
          // screen(rows×cell)必须 ≤ 容器(上界,否则末行被
          // overflow:hidden 裁切),且余量 < 1 cell(下界,否则没铺满)。
          return overflow <= 0.5 && overflow > -cellH;
        },
        { timeout: 10_000 },
      )
      .toBe(true);
  });
}
