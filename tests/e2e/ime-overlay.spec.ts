// tests/e2e/ime-overlay.spec.ts
//
// IME 输入 overlay 的 E2E 测试。Chromium + Playwright + tauri-shim,
// 真实跑,不 mock(除了 Tauri IPC 本身,shim 转发 invoke)。
//
// 对应 spec §6 的 14 个 case。Chromium 不完全等于 macOS WKWebView 的
// 行为(尤其 keypress charCode / keyCode=229 / composed=true 这些
// WKWebView 特有的 quirk),所以 E2E 主要覆盖"overlay 路径在浏览器
// 里的正确性"——WKWebView 的特殊 case 留给 dev build 真机手测。
//
// Windows 移植 Phase 3b(2026-08-24):WKWebView 特有 workaround
// (key repeat 合成器、justCommitted 1st Enter swallow)已按
// isMacPlatform() 门控。e2e 跑在 macOS 宿主 Chromium 上,UA 判定为
// macos → 本套件走的仍是 macOS 形态断言;Windows 形态(WebView2)
// 的行为差异留 Windows 真机验证。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { IS_WINDOWS_HOST } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";

type TerminalTestWindow = Window & {
  __zustandStore__?: {
    getState(): {
      terminal: {
        activeTabId: string;
        tabs: Array<{
          id: string;
          activePaneId: string;
          panes: Record<string, { id: string; sessionId: string; status: string }>;
        }>;
      };
    };
  };
  __YH_XTERMS__?: Map<string, import("@xterm/xterm").Terminal>;
};

/** 等 terminal overlay 元素出现并 focus 它。
 *  默认先等任一 pane 的 PTY 会话落地(D1 完成):「○ 就绪」只是 LLM
 *  状态药丸,不代表终端就绪 —— pane.sessionId 落地前 writeToPty 因空
 *  sid 静默丢弃按键(Terminal.tsx `if (!sid) return`),全套件高负载下
 *  「等 就绪 → 立刻敲键盘」的竞态必现(AGENTS.md「异步未落定即读」)。
 *  死 pane 场景(E2E-10)传 waitForSession:false 跳过。 */
async function focusOverlay(page: Page, opts?: { waitForSession?: boolean }) {
  if (opts?.waitForSession !== false) {
    await expect
      .poll(
        () =>
          page.evaluate(() => {
            const store = (window as TerminalTestWindow).__zustandStore__;
            if (!store) return false;
            return store.getState().terminal.tabs.some((t) =>
              Object.values(t.panes ?? {}).some(
                (p) => p.status === "alive" && p.sessionId !== "",
              ),
            );
          }),
        { timeout: 15_000 },
      )
      .toBe(true);
  }
  await page.getByTestId("terminal-overlay").waitFor({ state: "visible" });
  await page.getByTestId("terminal-overlay").focus();
}

/** 取出所有 write_to_shell 的 data 串(按调用顺序拼接) */
async function getWriteData(page: Page): Promise<string> {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log
    .filter((c) => c.cmd === "write_to_shell")
    .map((c) => (c.args as { args: { data: string } }).args.data)
    .join("");
}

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
            sessionId: "e2e-overlay",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
        },
        version: 16,
      }),
    );
  });
});

test("E2E-1: 英文普通字符 + Enter 走 overlay → write_to_shell", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.type("ls");
  await page.keyboard.press("Enter");
  await page.waitForTimeout(200);

  const data = await getWriteData(page);
  expect(data).toContain("l");
  expect(data).toContain("s");
  expect(data).toMatch(/[\r\n]/);
});

test("E2E-2: 方向键 encode 为 VT 转义", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowLeft");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("\x1b[A\x1b[B\x1b[C\x1b[D");
});

test("E2E-3: F1-F4 encode 为 SS3 序列", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("F1");
  await page.keyboard.press("F4");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("\x1bOP\x1bOS");
});

test("E2E-4: Ctrl+C / Ctrl+D / Ctrl+L 编码正确", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("Control+c");
  await page.keyboard.press("Control+d");
  await page.keyboard.press("Control+l");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("\x03\x04\x0c");
});

test("E2E-5: Enter / Backspace / Tab / Esc 各自单独正确", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("Enter");
  await page.keyboard.press("Tab");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Backspace");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("\r\t\x1b\x7f");
});

test("E2E-5c: Enter / Delete 重复按 3 次不会双发(精确计数)", async ({
  page,
}) => {
  // 防 WKWebView window-level capture listener 双发:window listener
  // 先于 overlay listener 跑(capture phase 顺序),如果都 send 同样的
  // data,PTY 会收到 2 倍字节。__yhHandled flag 应该保证只发 1 次。
  // 精确测:Enter 按 3 次,期望 3 个 \\r(不是 6 个);Delete 按 3 次,
  // 期望 3 个 \\x1b[3~(不是 6 个)。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, {
    timeout: 15_000,
  });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("Enter");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Delete");
  await page.keyboard.press("Delete");
  await page.keyboard.press("Delete");
  await page.waitForTimeout(150);

  const data = await getWriteData(page);
  expect(data).toBe("\r\r\r\x1b[3~\x1b[3~\x1b[3~");
});

test("E2E-5d: WKWebView 残留 isComposing=true 状态下结构键仍工作", async ({
  page,
}) => {
  // 真实 WKWebView 回归场景:中文 IME 输入后,isComposing 状态偶尔
  // 卡在 true 不清零。旧 encoder 在 line 67 有 isComposing 早 return,
  // 所有结构键(Enter/Delete/Backspace/Escape/方向键等)都静默失效。
  //
  // 修复:encoder 不再因为 isComposing=true 就 passthrough,结构键
  // 永远走 encode 路径。Chromium 不模拟 WKWebView 这种 sticky 行为,
  // 但我们可以通过构造"键盘事件 with isComposing=true"验证 encoder
  // 路径走对了。
  //
  // 测法:dispatchEvent 合成 isComposing=true 的 keydown,验证
  // write_to_shell 收到正确的字节。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, {
    timeout: 15_000,
  });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 模拟 WKWebView 残留 isComposing=true 状态:dispatchEvent 合成
  // 几个 isComposing=true 的结构键 keydown
  //
  // 注:KeyboardEvent constructor 在 chromium / webkit 里都把
  // isComposing 当作内部 flag,不能通过 init 字典设置。我们用
  // Object.defineProperty 强制把 isComposing 设为 true,模拟
  // WKWebView 残留状态。
  await page.evaluate(() => {
    const overlay = document.querySelector(
      "[data-testid='terminal-overlay']",
    ) as HTMLTextAreaElement;
    for (const key of ["Enter", "Delete", "Backspace", "Escape", "ArrowUp"]) {
      const ev = new KeyboardEvent("keydown", {
        key,
        code: key,
        keyCode: 0,
        ctrlKey: false,
        altKey: false,
        shiftKey: false,
        metaKey: false,
        bubbles: true,
        cancelable: true,
      });
      Object.defineProperty(ev, "isComposing", { value: true });
      overlay.dispatchEvent(ev);
    }
  });
  await page.waitForTimeout(150);

  const data = await getWriteData(page);
  // Enter + Delete + Backspace + Escape + ArrowUp 各自 send 对应字节
  expect(data).toBe("\r\x1b[3~\x7f\x1b\x1b[A");
});

test("E2E-5b: Delete / Home / End / Arrow / Insert / PageUp / PageDown 真实键盘 encode", async ({
  page,
}) => {
  // 补 E2E-5 漏的导航键。Delete 在 Chromium 真实键盘下触发
  // keydown.key="Delete" → encoder 的 Home/End/PgUp/PgDn/Ins/Del
  // switch 分支 → send 对应转义。E2E-5 没覆盖这些,容易回归。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("Home");
  await page.keyboard.press("End");
  await page.keyboard.press("Delete");
  await page.keyboard.press("Insert");
  await page.keyboard.press("PageUp");
  await page.keyboard.press("PageDown");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("\x1b[H\x1b[F\x1b[3~\x1b[2~\x1b[5~\x1b[6~");
});

test("E2E-6: 真实键盘输入 Shift+@ 走 keydown → beforeinput 写 PTY", async ({
  page,
}) => {
  // 真实键盘路径(非合成事件):Playwright `keyboard.press("Shift+@")`
  // 触发 keydown(Shift) → keydown(@) → beforeinput(insertText, data="@")
  // → keyup(@) → keyup(Shift)。这一序列在 Chromium 跟 WKWebView 行为
  // 一致(都走"普通字符 + beforeinput"路径,因为没激活 IME)。这是
  // 我们的 IME pass-through handler 的"plain char" 分支。
  //
  // 真正的"IME 激活状态下"的 pass-through 场景(Chinese IME active,
  // keyCode=229, composed=true)Chromium 在测试环境无法模拟 — 需要
  // macOS 真机手测(见 spec §顶部警告)。但 plain char 路径覆盖了
  // 95% 的 case(英文键盘 + Shift 组合键)。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 用 `keyboard.type("%")` 而非 `down("Shift") + press("5")`,因为
  // headless Chromium 的 keyboard layout 在 shift+digit 时不会
  // 翻译 key="5" → key="%"(实测:e.key 仍报 "5")。`type` 直接把
  // 字符作为 keydown 发出,绕开物理键位 → key="%",走我们 encoder 的
  // 字符 passthrough 路径。真实 macOS Chrome / WKWebView 在物理键盘
  // 下 e.key 直接是 "%",行为跟这里一致。
  await page.keyboard.type("%");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("%");
});

test("E2E-7b [chromium-only fallback]: IME pinyin composition 完整事件序列 → 只 compositionend 时发 '你'", async ({
  page,
}) => {
  // ⚠️ 这是 E2E 里**唯一**不能纯真实键盘测的 case。
  //
  // 真实 IME pinyin 事件序列(start → update ×N → end)只在用户**激活了**
  // 中文 IME 的情况下 fire。Chromium 在无语言包 / headless 环境无法
  // 模拟"激活 IME"的状态,`page.keyboard.type("ni")` 只会 fire 普通的
  // keydown + beforeinput,不会 fire composition events。
  //
  // WKWebView 真机可以(用户开 Chinese IME,点 overlay 输 "nihao" 会 fire
  // 真实 composition 序列),但 Playwright + Chromium 不能。
  //
  // 折中:用 dispatchEvent 模拟完整 composition 事件序列,验证**我们的
  // handler 正确处理**。注意这只能验证 handler 逻辑,不能验证
  // "Chromium 真会这样 fire" — 后者需要 chromium 项目方提供 input
  // pipeline 模拟能力,目前没有。
  //
  // 跟 spec §顶部警告一致:**这个 case 通过** ≠ WKWebView 实机通过。
  // release 前必须在 macOS 跑 `npm run tauri:dev` 验。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 完整 IME 事件序列:start → update(update 不写)→ update(update 不写)→ end(写最终结果)
  await page.evaluate(() => {
    const overlay = document.querySelector(
      '[data-testid="terminal-overlay"]',
    ) as HTMLTextAreaElement;
    const dispatchComp = (
      type: "compositionstart" | "compositionupdate" | "compositionend",
      data: string,
    ) => {
      const ev = new Event(type, { bubbles: true }) as Event & { data: string };
      Object.defineProperty(ev, "data", { value: data });
      overlay.dispatchEvent(ev);
    };
    dispatchComp("compositionstart", "");
    dispatchComp("compositionupdate", "n");
    dispatchComp("compositionupdate", "ni");
    dispatchComp("compositionupdate", "nih");
    dispatchComp("compositionupdate", "niha");
    dispatchComp("compositionend", "你");
  });
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("你");
});

test("E2E-7c: emoji picker 同 tick 同步连发 3 次 insertText → 只写 1 次(Chromium 332913417 dedupe)", async ({
  page,
}) => {
  // 用户报告 bug 的最小 E2E:macOS emoji picker 单次选择会 fire 2-3 次
  // beforeinput(insertText, same-data)(Chromium 332913417)。如果不
  // dedupe,emoji 被写多次到 PTY → zsh echo 回 xterm.js → tofu box × N
  // (emoji codepoint 在 SF Mono stack 没 glyph,而 SF Mono stack 缺
  // Apple Color Emoji 兜底 —— 双 bug 叠加)。
  //
  // Playwright + Chromium 不能真实打开 macOS emoji picker(NSPanel
  // 不在 CDP 范围),用 dispatchEvent 模拟同步 burst,验证我们的 handler
  // 会 dedupe 成 1 次 write_to_shell。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 同步连发 3 次 —— 同一 event-loop tick 内
  await page.evaluate(() => {
    const overlay = document.querySelector(
      '[data-testid="terminal-overlay"]',
    ) as HTMLTextAreaElement;
    const dispatchBI = (data: string, inputType: string) => {
      const ev = new Event("beforeinput", {
        bubbles: true,
        cancelable: true,
      }) as Event & { data: string; inputType: string };
      Object.defineProperty(ev, "data", { value: data });
      Object.defineProperty(ev, "inputType", { value: inputType });
      overlay.dispatchEvent(ev);
    };
    // Chromium 332913417 同步触发同一 emoji 3 次
    dispatchBI("👋", "insertText");
    dispatchBI("👋", "insertText");
    dispatchBI("👋", "insertText");
  });
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("👋"); // dedupe 成 1 次,不是 "👋👋👋"
});

test("E2E-7d: emoji picker 第二次选择(等 microtask flush)→ 累加第 2 次 write(用户真连点)", async ({
  page,
}) => {
  // 跟 E2E-7c 配合:用户连续点 2 次 emoji picker(中间 picker 关/开
  // 通常 >16ms),应该写入 2 次,不误判 dedupe。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.evaluate(() => {
    const overlay = document.querySelector(
      '[data-testid="terminal-overlay"]',
    ) as HTMLTextAreaElement;
    const dispatchBI = (data: string, inputType: string) => {
      const ev = new Event("beforeinput", {
        bubbles: true,
        cancelable: true,
      }) as Event & { data: string; inputType: string };
      Object.defineProperty(ev, "data", { value: data });
      Object.defineProperty(ev, "inputType", { value: inputType });
      overlay.dispatchEvent(ev);
    };
    // 第 1 次 picker burst(同 tick 3 次同步)
    dispatchBI("👋", "insertText");
    dispatchBI("👋", "insertText");
    dispatchBI("👋", "insertText");
  });

  // 等 microtask flush → tickId 推进 → 下一次进入新 tick
  await page.waitForTimeout(20);

  await page.evaluate(() => {
    const overlay = document.querySelector(
      '[data-testid="terminal-overlay"]',
    ) as HTMLTextAreaElement;
    const dispatchBI = (data: string, inputType: string) => {
      const ev = new Event("beforeinput", {
        bubbles: true,
        cancelable: true,
      }) as Event & { data: string; inputType: string };
      Object.defineProperty(ev, "data", { value: data });
      Object.defineProperty(ev, "inputType", { value: inputType });
      overlay.dispatchEvent(ev);
    };
    // 第 2 次 picker — 新 tick,写入
    dispatchBI("👋", "insertText");
    dispatchBI("👋", "insertText"); // 这次又被 dedupe(同 tick 内部)
  });
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  // 第 1 个 tick dedupe 成 1 次,第 2 个 tick 再 dedupe 成 1 次 → 共 2 次
  expect(data).toBe("👋👋");
});

test("E2E-8: Alt+a → ESC + a", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await page.keyboard.press("Alt+a");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("\x1ba");
});

test("E2E-9: ⌘C/Ctrl+C 复制组合键的平台语义(mac 不写 PTY / win 透传 \\x03)", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 平台语义差异(Windows 移植 Phase 3a,这不是换 chord 的问题):
  //   - macOS:⌘C 不写 PTY —— metaKey passthrough,留给浏览器 copy
  //     事件处理(encodeKey 不处理 modifier 组合)。
  //   - Windows:裸 Ctrl+C 无选区时 windowsClipboardCombo 返回 null,
  //     由 encodeKey 透传 \x03(SIGINT,与 readline 约定一致;有选区
  //     才是 copy,选区场景由 terminalKeys 单测覆盖)。
  if (IS_WINDOWS_HOST) {
    await page.keyboard.press("Control+c");
    await page.waitForTimeout(100);
    expect(await getWriteData(page)).toBe("\x03");
  } else {
    // 非 Windows 宿主（macOS 与模拟 macOS UA 的 Linux CI）统一测试 ⌘C（Meta+c）。
    await page.keyboard.press("Meta+c");
    await page.waitForTimeout(100);
    expect(await getWriteData(page)).toBe("");
  }
});

test("E2E-10: shellAlive=false → keydown 不写 PTY", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });

  // 先等首个 pane 的 D1(createShellSession → setPaneSessionId)落定:
  // D1 晚到会经 store.ts setPaneSessionId 把 shellAlive 刷回 true 并
  // 复活 pane 的 sessionId/status,下面 evaluate 翻的 false/dead 会被
  // 异步覆盖,placeholder 永远不切 —— 全套件高负载下必现(2026-09-09
  // 全套件 flake 复盘,「异步未落定即读」反模式)。隔离单跑机器快,
  // D1 通常已落定,所以单跑不现。
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const w = window as unknown as Record<string, unknown>;
          const store = w.__zustandStore__ as
            | { getState: () => { shellAlive: boolean } }
            | undefined;
          return store?.getState().shellAlive ?? false;
        }),
      { timeout: 15_000 },
    )
    .toBe(true);

  // Codex 不依赖活动终端。写入仍按每个 pane 的 sessionId 和状态判定。
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | {
          getState: () => {
            setShellAlive: (v: boolean) => void;
            setTerminalTabs: (tabs: Array<unknown>) => void;
            terminal: { activeTabId: string; tabs: Array<{ id: string }> };
          };
        }
      | undefined;
    if (!store) return;
    const s = store.getState();
    s.setShellAlive(false);
    const deadTabs = s.terminal.tabs.map((t) => ({
      id: t.id,
      createdAt: 1,
      layout: { kind: "leaf", paneId: t.id },
      activePaneId: t.id,
      panes: {
        [t.id]: {
          id: t.id,
          sessionId: "",
          title: "shell",
          cwd: "~/.kaya",
          hasForeground: false,
          status: "dead" as const,
          createdAt: 1,
        },
      },
    }));
    s.setTerminalTabs(deadTabs);
  });

  await expect(page.getByTestId("composer-input")).toBeEditable();
  await expect(page.getByTestId("composer-hint")).toHaveCount(0);
  // pane 已被置 dead(会话为空)—— 跳过 focusOverlay 默认的会话落地等待。
  await focusOverlay(page, { waitForSession: false });
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 即使 shell dead,overlay 仍然 focus,keydown handler 跑但不写
  await page.keyboard.press("Enter");
  await page.waitForTimeout(100);

  const data = await getWriteData(page);
  expect(data).toBe("");
});

test("E2E-10b: window-level keydown 兜底只在 overlay focus 时生效", async ({
  page,
}) => {
  // WKWebView 真实环境 Enter/Delete 在 textarea rows={1} value=""
  // 上不 fire keydown。Terminal.tsx 加了 window capture-phase keydown
  // 兜底,只有当 document.activeElement === overlay 时才走 encodeKey。
  // 这一测验证:
  //   1. overlay focus 时,Enter 走 window 兜底也写 PTY
  //   2. Chat composer focus 时,Enter 不被 window 兜底劫持
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.keyboard.press("Enter");
  await page.waitForTimeout(100);

  const overlayData = await getWriteData(page);
  expect(overlayData).toContain("\r");

  // 切焦点到 Chat composer,Enter 不应再写 PTY
  const composer = page
    .locator("[data-testid='composer-textarea'], .composer-textarea, textarea")
    .first();
  if ((await composer.count()) > 0) {
    await composer.focus();
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
    await page.keyboard.press("Enter");
    await page.waitForTimeout(100);
    const composerData = await getWriteData(page);
    expect(composerData).toBe("");
  }
});

test("E2E-10c: focusin / MutationObserver 抢回焦点(emoji panel 关闭场景)", async ({
  page,
}) => {
  // macOS emoji panel / 系统 IME 关闭后,document.activeElement 可能
  // 不是 overlay(NSPanel 抢焦点但不触发 web 的 focus 系统)。Terminal.tsx
  // 加了 focusin / visibilitychange / MutationObserver 三重兜底,任一
  // 触发都跑 refocus:shell 还活着 + 焦点不在 composer → 抢回 overlay。
  //
  // E2E 模拟 emoji 关闭场景:把焦点 force 切到 body,然后 dispatch
  // 一个 focusin 事件(模拟 emoji 关闭后某个 element 短暂 focus 再丢)
  // —— 期望 overlay.focus() 被 refocus() 调用,activeElement 回到 overlay。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);
  // 真实 emoji panel / 系统 IME 关闭后:activeElement 可能短暂不是
  // overlay(emoji panel 内部元素短暂 focus,或丢到 body)。Terminal.tsx
  // 加了 focusin / visibilitychange / MutationObserver 三重兜底,
  // 任一触发都跑 refocus:shell 还活着 + 焦点不在 composer → 抢回 overlay。
  //
  // 这一测验证兜底工作:blur overlay(模拟焦点丢失)→ 触发 focusin
  // → 期望 refocus 把焦点拿回 overlay。
  await page.evaluate(() => {
    const overlay = document.querySelector(
      "[data-testid='terminal-overlay']",
    ) as HTMLTextAreaElement;
    overlay.blur();
    // dispatch focusin 在 body 上,模拟 emoji 关闭后某个 element 短暂 focus
    document.body.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
  });
  await page.waitForTimeout(100);

  const refocused = await page.evaluate(() => {
    const el = document.activeElement as HTMLElement;
    return el?.getAttribute("data-testid") ?? null;
  });
  // 期望 overlay 已经被 focusin listener 抢回
  expect(refocused).toBe("terminal-overlay");
});

test("E2E-10d: refocus 不抢 INPUT/TEXTAREA/BUTTON 焦点(防 settings 误抢)", async ({
  page,
}) => {
  page.on("console", (msg) => {
    if (msg.text().includes("[YH-TERM] refocus")) {
      console.log("BROWSER:", msg.text());
    }
  });
  // 回归保护:8cc8694 加的 focusin listener 一开始只跳过 Chat composer,
  // 导致打开 Settings → 点 input → 焦点立刻被抢回 overlay,fill 不生效,
  // reasoningModel 等 settings 字段持久化失败。
  //
  // 修复后,refocus 跳过所有 INPUT/TEXTAREA/SELECT/BUTTON/contenteditable。
  //
  // 验证:focus 注入一个 input 元素 → 焦点应该保留在 input 上,
  // 不被 refocus 抢走。
  await page.goto("/");
  await expect(page.locator(".terminal-body").first()).toBeVisible({
    timeout: 15_000,
  });
  await waitForBoot(page, { timeout: 15_000 });

  await page.evaluate(() => {
    const inp = document.createElement("input");
    inp.setAttribute("data-testid", "fake-settings-input");
    document.body.appendChild(inp);
    inp.focus();
  });
  await page.waitForTimeout(300);

  const activeAfterInputFocus = await page.evaluate(() => {
    const el = document.activeElement as HTMLElement;
    return el?.getAttribute("data-testid") ?? null;
  });
  expect(activeAfterInputFocus).toBe("fake-settings-input");
});

test("E2E-11: overlay 是 <textarea> 且样式正确", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  const overlay = page.getByTestId("terminal-overlay");
  await expect(overlay).toBeVisible();
  const tagName = await overlay.evaluate((el) => el.tagName);
  expect(tagName).toBe("TEXTAREA");

  const style = await overlay.evaluate((el) => {
    const s = (el as HTMLElement).style;
    return {
      position: s.position,
      zIndex: s.zIndex,
      background: s.background,
      color: s.color,
      caretColor: s.caretColor,
    };
  });
  expect(style.position).toBe("absolute");
  expect(style.zIndex).toBe("10");
  expect(style.background).toBe("transparent");
  expect(style.color).toBe("transparent");
  expect(style.caretColor).toBe("transparent");
});

test("E2E-12: xterm 的 textarea 被 disable(pointer-events: none + tabIndex: -1)", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  // 等 xterm mount 完
  await page.waitForTimeout(200);

  const xtermTaState = await page.evaluate(() => {
    // xterm 的 textarea 没有 data-testid,我们通过内部 class 找
    const allTextareas = Array.from(
      document.querySelectorAll(".terminal-body textarea"),
    ) as HTMLTextAreaElement[];
    // 找非 overlay 的那个(没有 data-testid="terminal-overlay")
    const xtermTa = allTextareas.find(
      (t) => t.getAttribute("data-testid") !== "terminal-overlay",
    );
    if (!xtermTa) return null;
    return {
      pointerEvents: xtermTa.style.pointerEvents,
      tabIndex: xtermTa.tabIndex,
      ariaHidden: xtermTa.getAttribute("aria-hidden"),
    };
  });
  expect(xtermTaState).not.toBeNull();
  expect(xtermTaState!.pointerEvents).toBe("none");
  expect(xtermTaState!.tabIndex).toBe(-1);
  expect(xtermTaState!.ariaHidden).toBe("true");
});

test("E2E-12b: xterm fontFamily chain 包含 Apple Color Emoji(emoji glyph 兜底)", async ({
  page,
}) => {
  // 跟 E2E-7c 配套 —— 即便 same-tick dedupe 漏掉某个跨 tick burst,
  // emoji codepoint 也需要 Apple Color Emoji 来渲染,否则在 SF Mono
  // stack 里就是 tofu box(emoji picker 多次写入重叠看起来像
  // <ffffffff>)。
  //
  // xterm.js 6.0.0 默认 DOM renderer(我们没装 @xterm/addon-canvas),
  // 在挂字符的 div 上用 inline style "font-family: ..." 设置字体。我们
  // 等 xterm 有内容时,扫描 .xterm 子树里所有元素的 inline font-family,
  // 找包含 "Apple Color Emoji" 的。
  //
  // macOS-only font name — Linux/Windows 的 chromium 上没这个
  // font,浏览器静默跳过;这条 PASS 只因为 Terminal.tsx 传了正确
  // 字符串,跟实际字体在系统上是否可用无关。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForTimeout(300);

  // 给 xterm 写点内容,逼它把 font-family 应用到字符 div
  await focusOverlay(page);
  await page.evaluate(() => {
    // 从 window.__YH_E2E__ 派发 shell:output 让 xterm 拿到点东西
    // (inject 模拟 PTY 输出,触发 xterm 渲染)
    const helpers = (
      window as unknown as {
        __YH_E2E__?: { sendShellOutput?: (s: string, d: string) => void };
      }
    ).__YH_E2E__;
    if (helpers && typeof helpers.sendShellOutput === "function") {
      // D1 重跑 createShellSession 后 tab 的 sessionId 是 shim 固定返回的
      // "e2e-session"(seed 的 "e2e-overlay" 只在旧 singular shape 里,迁移
      // 成 tab 时已被清空)—— 用实际 session id 写,chunk 才能路由进 xterm。
      helpers.sendShellOutput("e2e-session", "test glyphs\n");
    }
  });
  await page.waitForTimeout(200);

  // xterm 6.1.0-beta.300(round-143 升级)的 DOM renderer 把 fontFamily
  // 链以**生成的 CSS 规则**应用在 `.xterm-rows / span` 上
  // (`.xterm-dom-renderer-owner-* .xterm-rows { font-family: ... }`),
  // 不再是 6.0.0 时代逐字符 div 的 inline style。computed style 会返回
  // 完整字体链,断言链里含 Apple Color Emoji 即可 —— 与实机字体是否
  // 可用无关(见 E2E-7c 注释)。
  const fontFamily = await page.evaluate(() => {
    const rowsEl = document.querySelector(".xterm-rows") as HTMLElement | null;
    return rowsEl ? getComputedStyle(rowsEl).fontFamily : "";
  });
  expect(fontFamily).toMatch(/apple color emoji/i);
});

test("E2E-13: mousedown 转发到 xterm-screen(同样 clientX/Y)", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForTimeout(200);

  // 在 .xterm-screen 上装 spy 监听 mousedown
  await page.evaluate(() => {
    const screen = document.querySelector(".xterm-screen") as HTMLElement | null;
    (window as unknown as { __mousedownSpy?: (e: MouseEvent) => void }).__mousedownSpy = () => {};
    if (screen) {
      screen.addEventListener("mousedown", (e) => {
        (window as unknown as { __mousedownSpyLast?: { x: number; y: number } }).__mousedownSpyLast = {
          x: e.clientX,
          y: e.clientY,
        };
      });
    }
  });

  // 在 overlay 上派发 mousedown
  const overlay = page.getByTestId("terminal-overlay");
  const box = await overlay.boundingBox();
  if (!box) throw new Error("overlay not visible");
  await page.mouse.click(box.x + 30, box.y + 20);

  // 验证 .xterm-screen 收到了 mousedown,clientX/Y 大致匹配
  const received = await page.evaluate(
    () => (window as unknown as { __mousedownSpyLast?: { x: number; y: number } }).__mousedownSpyLast,
  );
  expect(received).toBeTruthy();
  // xterm 内部坐标计算会有 1-2 像素误差(我们用真实 clientX/Y)
  expect(Math.abs(received!.x - (box.x + 30))).toBeLessThan(5);
  expect(Math.abs(received!.y - (box.y + 20))).toBeLessThan(5);
});

test("E2E-14: wheel 转发到 xterm-screen 并 preventDefault 阻止页面滚动", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForTimeout(200);

  // 在 .xterm-screen 上装 spy 监听 wheel
  await page.evaluate(() => {
    const screen = document.querySelector(".xterm-screen") as HTMLElement | null;
    (window as unknown as { __wheelCount?: number }).__wheelCount = 0;
    if (screen) {
      screen.addEventListener("wheel", () => {
        (window as unknown as { __wheelCount?: number }).__wheelCount =
          ((window as unknown as { __wheelCount?: number }).__wheelCount ?? 0) + 1;
      });
    }
  });

  // 在 overlay 上 wheel(先 move 到 overlay 中心,然后 wheel)
  const overlay = page.getByTestId("terminal-overlay");
  const box = await overlay.boundingBox();
  if (!box) throw new Error("overlay not visible");
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.wheel(0, 100);

  const count = await page.evaluate(
    () => (window as unknown as { __wheelCount?: number }).__wheelCount,
  );
  expect(count).toBeGreaterThanOrEqual(1);
});

test("E2E-15: contextmenu 被 document-level reloadBlocker 拦截,xterm-screen 收不到 event", async ({ page }) => {
  // Round-133: WebView 右键菜单第一项是 Reload,触发 reload 走 PTY 资源
  // 泄漏路径(老 zsh / master FD / ZDOTDIR / scrollback log 全部不清理)。
  // 修法:reloadBlocker 在 document capture phase 吃所有 contextmenu,
  // e.stopImmediatePropagation() 让 .xterm-screen / Terminal.tsx::handleContextMenu
  // 根本收不到 event。E2E-15 改测新契约:contextmenu 被拦截,
  // .xterm-screen contextmenu listener 不触发(跟 Terminal.test.tsx:3708 vitest
  // 测试一致,后者额外断言 defaultPrevented=true)。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForTimeout(200);

  await page.evaluate(() => {
    const screen = document.querySelector(".xterm-screen") as HTMLElement | null;
    (window as unknown as { __contextCount?: number }).__contextCount = 0;
    if (screen) {
      screen.addEventListener("contextmenu", () => {
        (window as unknown as { __contextCount?: number }).__contextCount =
          ((window as unknown as { __contextCount?: number }).__contextCount ?? 0) + 1;
      });
    }
  });

  const overlay = page.getByTestId("terminal-overlay");
  const box = await overlay.boundingBox();
  if (!box) throw new Error("overlay not visible");
  await page.mouse.click(box.x + 30, box.y + 20, { button: "right" });

  // 给一点时间让 capture-phase stopImmediatePropagation 链跑完
  await page.waitForTimeout(50);

  const count = await page.evaluate(
    () => (window as unknown as { __contextCount?: number }).__contextCount,
  );
  // 新契约:contextmenu 被 document-level reloadBlocker 拦截,
  // .xterm-screen 收不到 contextmenu event。
  expect(count).toBe(0);
});

test("粘贴跟随同一 pane 的 DEC 2004 开关，密码提示只收到原文", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await focusOverlay(page);
  const { id, sessionId } = await page.evaluate(() => {
    const { tabs, activeTabId } = (window as TerminalTestWindow).__zustandStore__!.getState().terminal;
    const tab = tabs.find(t => t.id === activeTabId)!;
    const pane = tab.panes[tab.activePaneId];
    return { id: pane.id, sessionId: pane.sessionId };
  });

  // 模拟 shell 编辑命令 → 运行 SSH → 返回 shell。使用合成粘贴事件，不访问系统剪贴板。
  for (const enabled of [true, false, true]) {
    await page.evaluate(({ sessionId, enabled }) => {
      window.__YH_E2E__.sendShellOutput(sessionId, enabled ? "\x1b[?2004h" : "\x1b[?2004l");
    }, { sessionId, enabled });
    await expect.poll(() => page.evaluate(
      id => (window as TerminalTestWindow).__YH_XTERMS__?.get(id)?.modes.bracketedPasteMode, id,
    )).toBe(enabled);

    const text = " A+/=密码🎉 ";
    await page.getByTestId("terminal-overlay").evaluate((overlay, text) => {
      window.__YH_E2E__.clearInvokeLog();
      const clipboardData = new DataTransfer();
      clipboardData.setData("text/plain", text);
      overlay.dispatchEvent(new ClipboardEvent("paste", { clipboardData, bubbles: true, cancelable: true }));
    }, text);
    await expect.poll(() => getWriteData(page)).toBe(enabled ? "\x1b[200~" + text + "\x1b[201~" : text);
  }
});

test("xterm 备用输入框也只粘贴一次，分块遵守写入上限，弹窗打开时零写入", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await focusOverlay(page);
  const result = await page.locator(".xterm-helper-textarea").evaluate(helper => {
    const paste = () => {
      const clipboardData = new DataTransfer();
      clipboardData.setData("text/plain", "中".repeat(24 * 1024));
      helper.dispatchEvent(new ClipboardEvent("paste", { clipboardData, bubbles: true, cancelable: true }));
    };
    const writes = () => window.__YH_E2E__.getShellWrites().map(w => w.data ?? "");
    const before = writes().length;
    // 真实焦点到达 helper 后、应用 focusin 抢回 overlay 前派发。
    let helperFocused = false;
    helper.addEventListener("focus", () => {
      helperFocused = document.activeElement === helper;
      paste();
    }, { once: true });
    (helper as HTMLTextAreaElement).focus();
    const chunks = writes().slice(before);
    const modal = document.createElement("div");
    modal.className = "confirm-dialog-overlay";
    document.body.appendChild(modal);
    paste();
    modal.remove();
    return {
      helperFocused,
      sizes: chunks.map(chunk => new TextEncoder().encode(chunk).length),
      exact: chunks.join("") === "中".repeat(24 * 1024),
      blockedWrites: writes().length - before - chunks.length,
    };
  });
  expect(result).toEqual({ helperFocused: true, sizes: [60 * 1024, 12 * 1024], exact: true, blockedWrites: 0 });
});

test("Windows 弹窗接管 xterm 备用输入框的 Ctrl+C/V，不拦截终端应答", async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "userAgent", { value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
  });
  await page.goto("/");
  await waitForBoot(page);
  await focusOverlay(page);
  for (const className of ["confirm-dialog-overlay", "modal-mask"]) {
    const result = await page.getByTestId("terminal-overlay").evaluate(async (overlay, className) => {
      const id = overlay.getAttribute("data-pane-id")!;
      const term = (window as TerminalTestWindow).__YH_XTERMS__!.get(id)!;
      const helper = term.textarea!;
      await new Promise<void>(done => term.write("\r\nselection", done));
      const row = term.buffer.active.baseY + term.buffer.active.cursorY;
      const modal = document.createElement("div");
      modal.className = className;
      document.body.appendChild(modal);
      const bubbled: string[] = [];
      const onKey = (event: KeyboardEvent) => {
        if (!event.defaultPrevented) bubbled.push(event.key);
      };
      window.addEventListener("keydown", onKey);
      const before = window.__YH_E2E__.getShellWrites().length;
      let focusedWithSelection = 0;
      helper.addEventListener("focus", () => {
        // 在应用的 focusin 处理器抢回焦点前经过真实 xterm keydown 编码路径。
        for (const key of ["c", "v", "C", "V"]) {
          term.select(0, row, 9);
          if (document.activeElement === helper && term.getSelection() === "selection") focusedWithSelection++;
          helper.dispatchEvent(new KeyboardEvent("keydown", {
            key, code: `Key${key.toUpperCase()}`, keyCode: key.toUpperCase().charCodeAt(0),
            ctrlKey: true, shiftKey: key === key.toUpperCase(), bubbles: true, cancelable: true,
          }));
        }
      }, { once: true });
      helper.focus();
      window.removeEventListener("keydown", onKey);
      await new Promise<void>(done => term.write("\x1b[5n", done));
      modal.remove();
      const writes = window.__YH_E2E__.getShellWrites().slice(before).map(w => w.data);
      return { focusedWithSelection, bubbled, writes };
    }, className);
    expect(result).toEqual({ focusedWithSelection: 4, bubbled: ["c", "v", "C", "V"], writes: ["\x1b[0n"] });
    await focusOverlay(page);
  }
});

test("跨行显示的 xterm 选区复制后粘贴，密文字符和首尾空格保持不变", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await focusOverlay(page);
  // 只使用内存中的 DataTransfer。让实际 xterm 负责软换行、选区与取文。
  const result = await page.getByTestId("terminal-overlay").evaluate(async overlay => {
    const id = overlay.getAttribute("data-pane-id")!;
    const term = (window as TerminalTestWindow).__YH_XTERMS__!.get(id)!;
    const text = " " + "aB9+/".repeat(Math.ceil(term.cols / 5)) + "== ";
    await new Promise<void>(done => term.write("\x1b[?2004l\r\n", done));
    const start = term.buffer.active.baseY + term.buffer.active.cursorY;
    await new Promise<void>(done => term.write(text, done));
    term.select(0, start, text.length);
    const clipboardData = new DataTransfer();
    const event = (type: string) => new ClipboardEvent(type, { clipboardData, bubbles: true, cancelable: true });
    const before = window.__YH_E2E__.getShellWrites().length;
    overlay.dispatchEvent(event("copy"));
    term.clearSelection();
    overlay.dispatchEvent(event("paste"));
    const writes = window.__YH_E2E__.getShellWrites().slice(before);
    return {
      copied: clipboardData.getData("text/plain") === text,
      exact: writes.length === 1 && writes[0].data === text,
    };
  });
  expect(result).toEqual({ copied: true, exact: true });
});

test("E2E-16: 真实粘贴快捷键 → navigator.clipboard 文本写到 PTY", async ({
  page,
}) => {
  // 真实路径:navigator.clipboard.writeText() + 平台 paste 快捷键触发
  // OS 真实 paste 事件,带真实 clipboardData,我们的 paste handler 读 →
  // writeToShell。Playwright 默认 chromium 设备授权 clipboard-write 权限。
  //
  // 关键:必须用 ControlOrMeta(Playwright 按平台自动选 — Mac=Meta/Cmd,
  // Linux/Windows=Control)。早期版本用 Meta+v 在 Linux CI 上静默
  // 失败 — Linux Chromium 的粘贴快捷键是 Ctrl+V,不是 Super+V,
  // Meta+v 不触发 paste event → clipboardData 空 → handlePaste 早
  // return → data="" → 测试假阳性期望 "git status" 失败。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 真实 OS clipboard。await writeText 等的是浏览器侧 Promise resolve,
  // 不保证 OS clipboard 已 commit —— headless Chromium 在某些版本 /
  // 平台(尤其 Mac)上 writeText resolve 时 OS clipboard 还没同步好,
  // 紧跟的 paste 事件读 e.clipboardData 拿到空 → handlePaste 早
  // return → write_to_shell 没调 → 测试间歇性失败(observed in
  // env-flake 2026-07-05,3/3 attempts 同症状)。
  // 修复:readText() poll,确保 OS clipboard 真有值再发 paste 键。
  await page.evaluate(() => navigator.clipboard.writeText("git status"));
  await expect
    .poll(() => page.evaluate(() => navigator.clipboard.readText()), {
      timeout: 2_000,
      intervals: [20, 50, 100],
      message:
        "OS clipboard must contain 'git status' after writeText (headless Chromium race)",
    })
    .toBe("git status");
  // Ctrl+Shift+V 在 Windows 也必须由原生事件触发，不能靠测试手工派发 paste。
  // 非 Windows 宿主（macOS 与模拟 macOS UA 的 Linux CI）均走 ⌘V（Meta+v）；
  // Linux 宿主上 Playwright 不会为 Meta+v 填充 macEditingCommands，直接走同一条
  // CDP Input.dispatchKeyEvent + commands:["paste"] 触发 Chromium 原生 paste。
  if (IS_WINDOWS_HOST) {
    for (const shortcut of ["Control+v", "Control+Shift+v"]) {
      await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
      await page.keyboard.press(shortcut);
      await expect.poll(() => getWriteData(page)).toBe("git status");
    }
  } else if (process.platform === "linux") {
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
    const cdp = await page.context().newCDPSession(page);
    try {
      await cdp.send("Input.dispatchKeyEvent", {
        type: "rawKeyDown",
        modifiers: 4, // Meta
        windowsVirtualKeyCode: 86, // KeyV
        code: "KeyV",
        key: "v",
        commands: ["paste"],
      });
      await cdp.send("Input.dispatchKeyEvent", {
        type: "keyUp",
        modifiers: 4,
        windowsVirtualKeyCode: 86,
        code: "KeyV",
        key: "v",
      });
    } finally {
      await cdp.detach();
    }
    await expect.poll(() => getWriteData(page)).toBe("git status");
  } else {
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
    await page.keyboard.press("Meta+v");
    await expect.poll(() => getWriteData(page)).toBe("git status");
  }
});

test("E2E-17: 无 xterm 选区时复制组合键保持平台控制键语义", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await focusOverlay(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 真实键盘:⌘C(mac)/ Ctrl+C(win)。平台语义差异同 E2E-9:
  // macOS 无选区 → copy handler 放行,没有 writeToShell;
  // Windows 无选区 → Ctrl+C 透传 \x03(SIGINT)。
  if (IS_WINDOWS_HOST) {
    await page.keyboard.press("Control+c");
    await page.waitForTimeout(100);
    expect(await getWriteData(page)).toBe("\x03");
  } else {
    // 非 Windows 宿主（macOS 与模拟 macOS UA 的 Linux CI）统一测试 ⌘C（Meta+c）。
    await page.keyboard.press("Meta+c");
    await page.waitForTimeout(100);
    const data = await getWriteData(page);
    expect(data).toBe("");
  }
});

test("E2E-15: 点 terminal-body 后 xterm.js 抢焦点 → refocus 抢回 overlay → Enter 落 PTY", async ({
  page,
}) => {
  // 真机 bug(2026-07-01):用户报告 Enter / Delete 经常需要按多次才生效。
  // 根因:xterm.js 6.0.0 的 bindMouse mousedown listener 调
  // term.focus() → textarea.focus(),任何点击 terminal-body 都让
  // xterm-helper-textarea 拿到焦点。我们的 IME overlay keydown handler
  // 派发到 overlay(不是 xterm 的 textarea),Enter 落到 xterm 的 _keyDown
  // → triggerDataEvent 但我们没订阅 onData → 字节丢。
  //
  // 修复:Terminal.tsx 的 refocus effect 在通用 TEXTAREA 守卫之前
  // 识别 xterm-helper-textarea class,如果是 xterm 抢的焦点就立刻抢回
  // overlay,后续 keydown 才落到 overlay → 走我们的 handler → 写 PTY。
  //
  // 测试:真实 click terminal-body → xterm.js 抢焦点(若 Chromium 行为
  // 跟 WKWebView 一致)或没抢(若 Chromium 不抢);手动 focus
  // xterm-helper-textarea 模拟抢焦点场景 → refocus 必须把焦点抢回
  // overlay → 按 Enter → 验证 \r 写 PTY。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });
  await page.waitForTimeout(200);

  // 先点一下 terminal-body 让 overlay 拿到焦点(xterm.js mousedown
  // 抢焦点是同步的,所以点完一次 activeElement 可能是 xterm textarea,
  // 也可能还是 overlay 取决于 Chromium/WKWebView 行为)
  await page.locator(".terminal-body").click();
  await page.waitForTimeout(100);

  // 强制把焦点模拟到 xterm-helper-textarea 上,覆盖 Chromium / WKWebView
  // 行为差异,确保 refocus effect 路径一定被触发。
  await page.evaluate(() => {
    const xtermTa = document.querySelector(
      ".xterm-helper-textarea",
    ) as HTMLTextAreaElement | null;
    if (xtermTa) {
      xtermTa.focus();
    }
  });
  await page.waitForTimeout(100);

  // 验证 refocus 把焦点抢回了 overlay(这是修复的核心 invariant)
  const finalActiveTestId = await page.evaluate(() => {
    const el = document.activeElement as HTMLElement | null;
    return el?.getAttribute("data-testid") ?? null;
  });
  expect(finalActiveTestId).toBe("terminal-overlay");

  // 真实键盘按 Enter,验证 keydown → write_to_shell 链路通畅
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.keyboard.press("Enter");
  await page.waitForTimeout(150);

  const data = await getWriteData(page);
  expect(data).toContain("\r");
});

test("E2E-13b: 真实 mousedown 转发到 xterm 时,detail 字段必须 = 1", async ({
  page,
}) => {
  // 锁住 detail 透传 invariant(2026-07-02 真机 regression):
  // xterm.js 的 SelectionService.handleMouseDown 用 event.detail 区分
  // single / double / triple click:
  //   if (event.detail === 1) { this._handleSingleClick(event); }
  //   else if (event.detail === 2) { this._handleDoubleClick(event); }
  //   else if (event.detail === 3) { this._handleTripleClick(event); }
  // MouseEvent 构造默认 detail = 0,我们 forwardMouseEvent 必须显式
  // 透传 e.detail —— 否则 detail=0 → 三个 handler 都不跑 → selection
  // 永远建不起来 → drag 完全没反应。
  //
  // 注意:本测试只锁"detail 字段确实传到 xterm-screen"这一层 invariant,
  // 不验证 selection 真的建立(selection 建立涉及 xterm char-size 测量
  // + renderer 初始化 + SelectionService 内部状态,Playwright headless
  // Chromium 跑这套路径不可靠,留给真机 WKWebView 验证)。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  // 装 spy 监听 .xterm-screen 上的 mousedown,验证 detail 字段
  await page.evaluate(() => {
    type SpyEntry = { type: string; detail: number; button: number; buttons: number };
    const w = window as unknown as { __yhSpyDetail?: SpyEntry[] };
    w.__yhSpyDetail = [];
    const screen = document.querySelector(".xterm-screen");
    if (screen) {
      screen.addEventListener("mousedown", (e) => {
        const me = e as MouseEvent;
        w.__yhSpyDetail!.push({
          type: me.type,
          detail: me.detail,
          button: me.button,
          buttons: me.buttons,
        });
      });
    }
  });

  const overlay = page.getByTestId("terminal-overlay");
  const box = await overlay.boundingBox();
  if (!box) throw new Error("overlay not visible");

  // 真实单击:detail=1(原生 click 计数)
  await page.mouse.move(box.x + 30, box.y + 30);
  await page.mouse.down();
  await page.mouse.up();
  await page.waitForTimeout(100);

  const spy = await page.evaluate(
    () => (window as unknown as { __yhSpyDetail?: unknown[] }).__yhSpyDetail,
  );
  expect(Array.isArray(spy) && spy.length > 0).toBe(true);
  const entry = (spy as { detail: number; button: number; buttons: number }[])[0];
  // **关键 invariant**:detail 必须 = 1
  expect(entry.detail).toBe(1);
  expect(entry.button).toBe(0);
  expect(entry.buttons).toBe(1);
});

test("E2E-13c: overlay 架构下 Cmd+A 不会触发 xterm.selectAll()(xterm textarea 不拿焦点)", async ({
  page,
}) => {
  // 这是 overlay 架构的**已知取舍**(2026-07-02 用户报告 + E2E 验证):
  // xterm.js 的 keyboard handler(Cmd+A → selectAll、Cmd+C → copyHandler)
  // 都绑在 xterm 自己的 .xterm-helper-textarea 上,那个 textarea 现在
  // pointer-events: none + tabIndex: -1,overlay 永远不让 xterm textarea
  // 拿焦点。结果:按 Cmd+A,浏览器默认"select all in overlay textarea"
  // 跑(空 textarea,无视觉反馈),xterm.selectAll() 永远不被调用。
  //
  // 这条测试锁住当前架构的事实状态,提醒未来加 "Cmd+A → term.selectAll()"
  // explicit forwarding 时改这条断言(expected: xterm 选区真的建起来)。
  await page.goto("/");
  await expect(page.locator(".terminal-body")).toBeVisible({ timeout: 15_000 });
  await waitForBoot(page, { timeout: 15_000 });

  await focusOverlay(page);

  // 确认 activeElement 是 overlay,不是 xterm-helper-textarea
  const focusInfo = await page.evaluate(() => {
    const ae = document.activeElement as HTMLElement | null;
    return {
      tag: ae?.tagName ?? null,
      testid: ae?.getAttribute("data-testid") ?? null,
      isXtermTextarea: ae?.classList?.contains("xterm-helper-textarea") ?? false,
    };
  });
  expect(focusInfo.testid).toBe("terminal-overlay");
  expect(focusInfo.isXtermTextarea).toBe(false);

  // 按 Cmd+A:overlay keydown → imeState passthrough(无 modifier 守卫漏 cmd+a)
  // → encodeKey passthrough(metaKey=true) → 浏览器 default 跑 "select all
  // in textarea"(空 overlay,无视觉反馈)
  await page.keyboard.press("ControlOrMeta+a");
  await page.waitForTimeout(150);
  // 这条只验证焦点状态不变(overlay 仍是焦点,Cmd+A 没让 xterm textarea
  // 拿焦点)。如果未来加 Cmd+A → term.selectAll() forwarding,
  // 焦点行为不变,但 xterm 选区会建起来 —— 那时把这条断言加上
  // "xterm.hasSelection() === true" 的对照 case。
  const focusAfter = await page.evaluate(() => {
    const ae = document.activeElement as HTMLElement | null;
    return ae?.getAttribute("data-testid") ?? null;
  });
  expect(focusAfter).toBe("terminal-overlay");
});

