// Tab 内多窗格分屏 E2E(v31 / 2026-08-11 terminal-panes,Task 9)。
//
// Spec: docs/superpowers/specs/2026-08-11-terminal-panes-design.md
//
// 覆盖(brief 的 5 用例):
//   1. ⌘D 拆 pane:.pane-leaf 1→2,两次 create_shell_session 的 tab_id 不同
//      (每 pane 一个 PTY;Terminal.tsx 传 tab_id = paneId)。
//   2. 双 pane 独立输入/回显不串:write_to_shell 按 pane session 路由,
//      shell:output 只写进 owning pane 的 xterm。
//   3. pane B exit(shim 发 eof)→ 确认后布局收缩回 1 pane。
//   4. ⌘⌥→ 移动 active pane(.pane-leaf.pane-active 的 data-pane-id 变化)。
//   5. 分隔条拖拽改变布局(鼠标事件序列 → leaf 宽度变化)。
//      顺带锁台账②:divider 热区真实可点(z-index/命中没被终端盖住)。
//   6. boot 还原:v31 shape 的持久化双 pane tab(split layout + ratio +
//      不同 cwd)直接 rehydrate,每 pane 各起一个 PTY 并 replay 自己的
//      scrollback。
//   台账①(round-93 高度链)在 test 1 里顺带断言:单 pane 下多了
//   .pane-root/.pane-leaf 两层 wrapper 后,leaf 仍然满铺 .pane-root。
//
// shim 说明:create_shell_session 默认返回固定 "e2e-session",多 pane
// 下同 tab 两个 pane 会共享 session → 路由必串。本文件通过
// setPerTabShellSessionIds(true)(Task 9 给 shim 加的 opt-in 开关)让
// session_id = `e2e-session-<paneId>`,从 leaf 的 data-pane-id 直接推导。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { appAltChord, appChord, IS_WINDOWS_HOST, seedStore } from "./helpers/hotkey";

// 与 tabs.spec.ts 的 DEFAULT_SEED 同形:v22 旧 shape,version 31 migrate
// 把 tab 包成单 pane tab(pane.id === tab.id === "tab_seed_1")。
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
      {
        id: "tab_seed_1",
        title: "shell",
        createdAt: 1,
        sessionId: "",
        cwd: "~/.kaya",
        hasForeground: false,
        status: "alive" as const,
      },
    ],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
};

const PANE_A = "tab_seed_1";
const PANE_B = "pane_seed_b";

// v31 column(上下堆叠)变体:关 pane 后幸存 pane 只长 rows、cols 不变 ——
// v2.5.0 review 回归用(关 pane 清屏授权不得泄漏到无关 resize)。
const SEED_V31_COLUMN_SPLIT = {
  llm: SEED.llm,
  shell: SEED.shell,
  terminal: {
    tabs: [
      {
        id: "tab_seed_1",
        layout: {
          kind: "split",
          id: "split_seed_1",
          dir: "column",
          ratio: 0.5,
          first: { kind: "leaf", paneId: "tab_seed_1" },
          second: { kind: "leaf", paneId: "pane_seed_b" },
        },
        panes: {
          tab_seed_1: {
            id: "tab_seed_1",
            title: "shell",
            createdAt: 1,
            cwd: "~/.kaya",
            status: "alive",
          },
          pane_seed_b: {
            id: "pane_seed_b",
            title: "build",
            createdAt: 2,
            cwd: "~/proj/app",
            status: "alive",
          },
        },
        activePaneId: "tab_seed_1",
        createdAt: 1,
      },
    ],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
};

// v31 当前 shape 的持久化双 pane payload(split layout + ratio + 两个
// pane 各持自己的 cwd)。与 partialize(store.ts)写出的 shape 一致:
// pane 只存 id/title/createdAt/cwd/status,sessionId/hasForeground 是
// runtime 字段不落盘。配 seedStore(page, SEED_V31_SPLIT, 31) 使用 ——
// version 31 → 不走 migrate,payload 原样 rehydrate;App.tsx boot 把
// alive+无 sessionId 的 pane 归一成 pending,各 pane 的 Terminal mount
// 走 D1 重建 PTY + replay 自己的 scrollback。
const SEED_V31_SPLIT = {
  llm: SEED.llm,
  shell: SEED.shell,
  terminal: {
    tabs: [
      {
        id: "tab_seed_1",
        layout: {
          kind: "split",
          id: "split_seed_1",
          dir: "row",
          ratio: 0.5,
          first: { kind: "leaf", paneId: "tab_seed_1" },
          second: { kind: "leaf", paneId: "pane_seed_b" },
        },
        panes: {
          tab_seed_1: {
            id: "tab_seed_1",
            title: "shell",
            createdAt: 1,
            cwd: "~/.kaya",
            status: "alive",
          },
          pane_seed_b: {
            id: "pane_seed_b",
            title: "build",
            createdAt: 2,
            cwd: "~/proj/app",
            status: "alive",
          },
        },
        activePaneId: "tab_seed_1",
        createdAt: 1,
      },
    ],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
};

/** 当前可见 tab 的所有 leaf 的 data-pane-id(DOM 顺序)。 */
async function paneIds(page: Page): Promise<string[]> {
  return page
    .locator(".pane-leaf")
    .evaluateAll((els) =>
      els.map((el) => el.getAttribute("data-pane-id") ?? ""),
    );
}

/** 等某个 pane 的 session 建好(setPaneSessionId 落 store)。 */
async function waitPaneSession(page: Page, paneId: string): Promise<void> {
  await expect
    .poll(
      () =>
        page.evaluate((pid) => {
          const w = window as unknown as Record<string, unknown>;
          const store = w.__zustandStore__ as
            | {
                getState: () => {
                  terminal: {
                    tabs: Array<{
                      panes: Record<string, { sessionId: string }>;
                    }>;
                  };
                };
              }
            | undefined;
          const tabs = store?.getState().terminal.tabs ?? [];
          for (const t of tabs) {
            const p = t.panes[pid];
            if (p) return p.sessionId;
          }
          return "";
        }, paneId),
      { timeout: 10_000 },
    )
    .not.toBe("");
}

/** ⌘D(Windows: Ctrl+Shift+D)拆出第二个 pane,返回新 pane 的 id。 */
async function splitAndGetNewPane(page: Page): Promise<string> {
  await page.locator(".terminal-overlay:visible").first().click();
  await page.keyboard.press(appChord("KeyD"));
  await expect(page.locator(".pane-leaf")).toHaveCount(2, {
    timeout: 10_000,
  });
  const ids = await paneIds(page);
  const newId = ids.find((id) => id !== PANE_A);
  expect(newId, "split 后应有一个非 tab_seed_1 的新 pane").toBeTruthy();
  await waitPaneSession(page, newId!);
  return newId!;
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 每 pane 一个 session:id = e2e-session-<paneId>。init script 按注册
  // 序执行,这里紧跟 shim 之后、app boot 之前把开关打开,首个 pane 的
  // D1 createShellSession 也走 per-tab id。
  await page.addInitScript(() => {
    window.__YH_E2E__.setPerTabShellSessionIds(true);
  });
  await seedStore(page, SEED);
});

test("⌘D 拆 pane:leaf 1→2,两个 pane 各有独立 session(tab_id 不同)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  // 台账①:单 pane 高度链 —— .pane-root/.pane-leaf 两层 wrapper 不塌,
  // leaf 满铺 pane-root(round-93 回归:终端必须满铺)。
  await expect(page.locator(".pane-leaf")).toHaveCount(1);
  const fill = await page.evaluate(() => {
    const root = document.querySelector(".pane-root")!.getBoundingClientRect();
    const leaf = document.querySelector(".pane-leaf")!.getBoundingClientRect();
    return { root, leaf };
  });
  expect(fill.root.height).toBeGreaterThan(200);
  expect(Math.abs(fill.leaf.height - fill.root.height)).toBeLessThan(2);
  expect(Math.abs(fill.leaf.width - fill.root.width)).toBeLessThan(2);

  // 先等 pane A 的 boot D1 落定(sessionId 落店 ⇒ 它的 create_shell_session
  // 已进 invoke log)再清台账 —— 「○ 就绪」只是 LLM 药丸;E11(2026-09-18)
  // 起 D1 首试未就绪会有界退避重试,boot create 可能晚于 waitForBoot 落地,
  // 否则 pane A 迟到的 create 会混进下面的 `creates` 断言(异步未落定即读)。
  await waitPaneSession(page, PANE_A);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  const paneB = await splitAndGetNewPane(page);

  // 两次 create_shell_session(boot 的 pane A + split 的 pane B),
  // tab_id 分别是两个 paneId —— 每 pane 一个 PTY。
  const creates = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "create_shell_session")
      .map(
        (c) =>
          (c.args as { args?: { tab_id?: string } }).args?.tab_id ?? "",
      ),
  );
  // clearInvokeLog 在 split 之前,所以只剩 pane B 的一次;断言它带着
  // 新 paneId,且 shim 返回的 session 与 pane A 不同(由 store 侧
  // sessionId 佐证 —— 见下)。
  expect(creates).toEqual([paneB]);
  const sessions = await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => {
        terminal: {
          tabs: Array<{ panes: Record<string, { sessionId: string }> }>;
        };
      };
    };
    const tab = store.getState().terminal.tabs[0]!;
    return Object.values(tab.panes).map((p) => p.sessionId);
  });
  expect(new Set(sessions).size).toBe(2);
  expect(sessions).toContain(`e2e-session-${PANE_A}`);
  expect(sessions).toContain(`e2e-session-${paneB}`);
});

// 2026-08-26:Windows 的水平分屏(上下,dir "col")键位。Windows 的 app
// chord 自带 Shift,⌘D / ⌘⇧D 无法区分,横切改绑 Ctrl+Shift+S(Stack)。
// 只在 win32 runner 上有意义:macOS UA 下该 chord 未绑定(⌘S 刻意空着),
// e2e-windows leg 覆盖真实判定。
test("Ctrl+Shift+S 水平分屏(Windows-only):leaf 1→2 且上下堆叠(dir col)", async ({
  page,
}) => {
  test.skip(!IS_WINDOWS_HOST, "Ctrl+Shift+S 是 Windows 专属 chord(macOS 走 ⌘⇧D)");
  await page.goto("/");
  await waitForBoot(page);
  await page.locator(".terminal-overlay:visible").first().click();
  // app chord 一律走 helper(AGENTS.md 约定):win32 上映射为 Control+Shift+*。
  await page.keyboard.press(appChord("KeyS"));
  await expect(page.locator(".pane-leaf")).toHaveCount(2, { timeout: 10_000 });
  // col 方向 = 上下堆叠:第二个 leaf 的 top 低于第一个,left 对齐。
  const boxes = await page.locator(".pane-leaf").evaluateAll((els) =>
    els.map((el) => {
      const r = el.getBoundingClientRect();
      return { top: r.top, left: r.left };
    }),
  );
  expect(boxes[1]!.top).toBeGreaterThan(boxes[0]!.top);
  expect(Math.abs(boxes[1]!.left - boxes[0]!.left)).toBeLessThan(2);
});

// 2026-08-29(v2.1.9)Windows 真机回归:Ctrl+Shift+D 的 chord 曾先被
// Terminal 的 window capture handler 编成 \x04(EOT)写进 PTY(App 的
// dispatcher 注册晚于子组件 effect,defaultPrevented 守卫来不及生效),
// pwsh 空行收到 EOT 直接退出 —— 「分屏后窗格假死」。锁定:split chord
// 按下期间不得有任何 write_to_shell。macOS 上 ⌘D 走 metaKey passthrough
// 本就不写,本条的有效覆盖在 e2e-windows leg。
test("分屏 chord 不泄漏 control byte 进 PTY(v2.1.9 Windows 回归)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);
  await page.locator(".terminal-overlay:visible").first().click();
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.keyboard.press(appChord("KeyD"));
  await expect(page.locator(".pane-leaf")).toHaveCount(2, { timeout: 10_000 });
  const writes = await page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "write_to_shell"),
  );
  expect(writes).toEqual([]);
});

test("双 pane 独立输入、回显不串", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  const paneB = await splitAndGetNewPane(page);
  const sessionA = `e2e-session-${PANE_A}`;
  const sessionB = `e2e-session-${paneB}`;

  // ── 输入路由:在 pane A 键入,write_to_shell 全部带 sessionA ──
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page
    .locator(`.pane-leaf[data-pane-id="${PANE_A}"] .terminal-overlay`)
    .click();
  await page.keyboard.type("echo A");
  await page.keyboard.press("Enter");
  await expect
    .poll(async () => {
      const log = await page.evaluate(() =>
        window.__YH_E2E__.getInvokeLog(),
      );
      return log.filter((c) => c.cmd === "write_to_shell").length;
    })
    .toBeGreaterThan(0);
  const writesA = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "write_to_shell")
      .map(
        (c) =>
          (c.args as { args?: { session_id?: string } }).args
            ?.session_id ?? "",
      ),
  );
  expect(new Set(writesA)).toEqual(new Set([sessionA]));

  // ── 切到 pane B 键入,全部带 sessionB ──
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page
    .locator(`.pane-leaf[data-pane-id="${paneB}"] .terminal-overlay`)
    .click();
  await page.keyboard.type("echo B");
  await expect
    .poll(async () => {
      const log = await page.evaluate(() =>
        window.__YH_E2E__.getInvokeLog(),
      );
      return log.filter((c) => c.cmd === "write_to_shell").length;
    })
    .toBeGreaterThan(0);
  const writesB = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "write_to_shell")
      .map(
        (c) =>
          (c.args as { args?: { session_id?: string } }).args
            ?.session_id ?? "",
      ),
  );
  expect(new Set(writesB)).toEqual(new Set([sessionB]));

  // ── 输出路由:发给 sessionA 的字节只出现在 pane A 的 xterm ──
  await page.evaluate(
    ([sidA, sidB]) => {
      window.__YH_E2E__.sendShellOutput(sidA!, "AAA-only-output\r\n");
      window.__YH_E2E__.sendShellOutput(sidB!, "BBB-only-output\r\n");
    },
    [sessionA, sessionB],
  );
  const rowsA = page.locator(
    `.pane-leaf[data-pane-id="${PANE_A}"] .xterm-rows`,
  );
  const rowsB = page.locator(
    `.pane-leaf[data-pane-id="${paneB}"] .xterm-rows`,
  );
  await expect(rowsA).toContainText("AAA-only-output");
  await expect(rowsA).not.toContainText("BBB-only-output");
  await expect(rowsB).toContainText("BBB-only-output");
  await expect(rowsB).not.toContainText("AAA-only-output");
});

test("pane exit(eof)→ 确认后布局收缩回 1 pane", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  const paneB = await splitAndGetNewPane(page);

  // pane B 的 shell 退出 → EOF 走 closeOnEofHook → confirmClosePane 弹窗
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "", "eof");
  }, `e2e-session-${paneB}`);
  const okBtn = page.getByTestId("confirm-dialog-ok");
  await expect(okBtn).toBeVisible({ timeout: 5_000 });
  await okBtn.click();

  // 布局收缩:只剩 pane A
  await expect(page.locator(".pane-leaf")).toHaveCount(1, {
    timeout: 5_000,
  });
  const ids = await paneIds(page);
  expect(ids).toEqual([PANE_A]);
});

test("⌘⌥→ 移动 active pane(.pane-active 的 data-pane-id 变化)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);
  const paneB = await splitAndGetNewPane(page);

  // split 后 active 是新 pane(Task 5: activePaneId 切到 split 出的 pane)
  const activeLeaf = page.locator(".pane-leaf.pane-active");
  await expect(activeLeaf).toHaveCount(1);
  expect(await activeLeaf.getAttribute("data-pane-id")).toBe(paneB);

  // 点击 pane A 置焦(Task 7: mousedown 先置 activePaneId)
  await page
    .locator(`.pane-leaf[data-pane-id="${PANE_A}"] .terminal-overlay`)
    .click();
  await expect(
    page.locator(`.pane-leaf.pane-active[data-pane-id="${PANE_A}"]`),
  ).toHaveCount(1);

  // ⌘⌥→(Windows: Ctrl+Alt+→):焦点导航到右侧 pane B(焦点在
  // terminal overlay 上,非 tablist,App.tsx capture handler 不让位)
  await page.keyboard.press(appAltChord("ArrowRight"));
  await expect(
    page.locator(`.pane-leaf.pane-active[data-pane-id="${paneB}"]`),
  ).toHaveCount(1);
});

test("分隔条拖拽改变布局(leaf 宽度变化)", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await splitAndGetNewPane(page);

  const divider = page.locator(".pane-divider--row");
  await expect(divider).toBeVisible();
  const leafA = page.locator(`.pane-leaf[data-pane-id="${PANE_A}"]`);
  const widthBefore = (await leafA.boundingBox())!.width;

  // 台账②:热区真实可点 —— mouse.down 落在 divider 上即触发
  // pointerdown(z-index 若被终端盖住,这里拖不动、宽度不变,测试红)。
  const box = (await divider.boundingBox())!;
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + 120, box.y + box.height / 2, { steps: 5 });
  await page.mouse.up();

  await expect
    .poll(async () => (await leafA.boundingBox())!.width)
    .toBeGreaterThan(widthBefore + 50);
  // 拖完布局仍是 2 pane,divider 还在
  await expect(page.locator(".pane-leaf")).toHaveCount(2);
  await expect(divider).toBeVisible();
});

test("boot 还原持久化双 pane tab(v31 shape):每 pane 各起一个 PTY、各自 scrollback 重放", async ({
  page,
}) => {
  // 覆盖 beforeEach 的 v22 SEED —— 后注册的 init script 生效(seedStore
  // 文档:LAST seed wins)。version 31 → 不走 migrate,v31 shape 原样
  // rehydrate(split layout + 两个 pane + ratio + 不同 cwd)。
  await seedStore(page, SEED_V31_SPLIT, 31);
  // 每 pane 模拟上一 session 的投影后历史;prepare 按 paneId 各建一份
  // 有界快照,后续 read 只能使用对应的 replay_id。
  await page.context().addInitScript(
    ([a, b]) => {
      window.__YH_E2E__.setReadScrollback(a, "SCROLLBACK-OF-PANE-A\r\n");
      window.__YH_E2E__.setReadScrollback(b, "SCROLLBACK-OF-PANE-B\r\n");
    },
    [PANE_A, PANE_B],
  );

  await page.goto("/");
  await waitForBoot(page);

  // ── 布局还原:2 个 leaf,data-pane-id 与持久化的两个 paneId 一致 ──
  await expect(page.locator(".pane-leaf")).toHaveCount(2, {
    timeout: 10_000,
  });
  expect(await paneIds(page)).toEqual([PANE_A, PANE_B]);

  // ── 两个 pane 各自的 D1 都完成(session 落 store)──
  await waitPaneSession(page, PANE_A);
  await waitPaneSession(page, PANE_B);

  // ── 两次 create_shell_session,tab_id 分别是两个持久化 paneId,
  //    cwd 是各 pane 自己的持久化值(不是全局 shell.cwd)──
  const creates = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "create_shell_session")
      .map((c) => {
        const a = (c.args as { args?: { tab_id?: string; cwd?: string } })
          .args;
        return { tab_id: a?.tab_id ?? "", cwd: a?.cwd ?? "" };
      }),
  );
  expect(creates).toHaveLength(2);
  expect(creates).toContainEqual({ tab_id: PANE_A, cwd: "~/.kaya" });
  expect(creates).toContainEqual({ tab_id: PANE_B, cwd: "~/proj/app" });

  // prepare/read/discard 都进同一份 wire 日志;轮询到两个 pane 的完整
  // 生命周期落定,避免在「已落店、未 read」窗口读取空快照。
  await expect
    .poll(
      async () => {
        const log = await page.evaluate(() =>
          window.__YH_E2E__.getInvokeLog(),
        );
        return log.filter((c) => c.cmd === "read_scrollback_chunk").length;
      },
      { timeout: 10_000 },
    )
    .toBe(2);
  const expectedReplayIds = [`e2e-replay-${PANE_A}`, `e2e-replay-${PANE_B}`];
  await expect
    .poll(
      async () => {
        const discarded = await page.evaluate(() =>
          window.__YH_E2E__.getInvokeLog()
            .filter((call) => call.cmd === "discard_scrollback_replay")
            .map((call) =>
              (call.args as { args?: { replay_id?: string } }).args?.replay_id ?? "",
            ),
        );
        return expectedReplayIds.every((id) => discarded.includes(id));
      },
      { timeout: 10_000 },
    )
    .toBe(true);
  const wire = await page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog().map((call) => ({
      cmd: call.cmd,
      args: (call.args as { args?: Record<string, unknown> }).args ?? {},
    })),
  );
  const prepares = wire
    .filter((c) => c.cmd === "prepare_scrollback_replay")
    .map((c) => c.args.tab_id);
  expect(prepares.sort()).toEqual([PANE_A, PANE_B].sort());
  const reads = wire
    .filter((c) => c.cmd === "read_scrollback_chunk")
    .map((c) => c.args.replay_id);
  expect(reads.sort()).toEqual([
    `e2e-replay-${PANE_A}`,
    `e2e-replay-${PANE_B}`,
  ].sort());
  const discards = wire
    .filter((c) => c.cmd === "discard_scrollback_replay")
    .map((c) => c.args.replay_id);
  expect(discards.sort()).toEqual([...reads].sort());

  // ── 各 pane 的静态历史只写进自己的 xterm ──
  const rowsA = page.locator(
    `.pane-leaf[data-pane-id="${PANE_A}"] .xterm-rows`,
  );
  const rowsB = page.locator(
    `.pane-leaf[data-pane-id="${PANE_B}"] .xterm-rows`,
  );
  await expect(rowsA).toContainText("SCROLLBACK-OF-PANE-A");
  await expect(rowsA).not.toContainText("SCROLLBACK-OF-PANE-B");
  await expect(rowsB).toContainText("SCROLLBACK-OF-PANE-B");
  await expect(rowsB).not.toContainText("SCROLLBACK-OF-PANE-A");
});

test("关 active pane 后焦点还给临近 pane(2026-09-02)", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  const paneB = await splitAndGetNewPane(page);
  // split 后 active 是新 pane B;点击其 overlay 置焦,⌘W 关它
  const overlayB = page.locator(
    `.pane-leaf[data-pane-id="${paneB}"] .terminal-overlay`,
  );
  await overlayB.click();
  await expect(overlayB).toBeFocused();
  await page.keyboard.press(appChord("KeyW"));
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(page.locator(".pane-leaf")).toHaveCount(1, { timeout: 5_000 });
  // 焦点落在临近 pane(pane A)的 overlay,不再回落 <body>
  await expect(
    page.locator(`.pane-leaf[data-pane-id="${PANE_A}"] .terminal-overlay`),
  ).toBeFocused();
});

/** 读 pane 的 xterm 可视区文本(__YH_XTERMS__ 是 Terminal.tsx 的 DEV 暴露)。 */
async function viewportText(page: Page, paneId: string): Promise<string> {
  return page.evaluate((pid) => {
    const w = window as unknown as {
      __YH_XTERMS__?: Map<
        string,
        {
          rows: number;
          buffer: {
            active: {
              viewportY: number;
              getLine: (i: number) => { translateToString: (trim: boolean) => string } | undefined;
            };
          };
        }
      >;
    };
    const t = w.__YH_XTERMS__?.get(pid);
    if (!t) return "";
    const buf = t.buffer.active;
    const lines: string[] = [];
    for (let i = buf.viewportY; i < buf.viewportY + t.rows; i++) {
      lines.push(buf.getLine(i)?.translateToString(true) ?? "");
    }
    return lines.join("\n");
  }, paneId);
}

// 2026-10-30:关 pane 只改变布局；剩余 pane 的内容由 xterm reflow 保留。
test("关 pane 后剩余 pane 保留既有终端内容", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);
  await waitPaneSession(page, PANE_A);

  // pane A 写一行残影标记,确认进了可视区
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "GHOST-MARKER-ABCDE\r\n");
  }, `e2e-session-${PANE_A}`);
  await expect
    .poll(() => viewportText(page, PANE_A), { timeout: 5_000 })
    .toContain("GHOST-MARKER-ABCDE");

  // 分屏再关掉新 pane，pane A 的格数变化不得擦除既有内容。
  const paneB = await splitAndGetNewPane(page);
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "", "eof");
  }, `e2e-session-${paneB}`);
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(page.locator(".pane-leaf")).toHaveCount(1, { timeout: 5_000 });

  // 尺寸提交落定后，标记仍在可视区。
  await expect
    .poll(() => viewportText(page, PANE_A), { timeout: 5_000 })
    .toContain("GHOST-MARKER-ABCDE");
});

// 同场景的反向锁(round-144 保护不回归):前台有进程(hasForeground=true,
// 如 xray/tail 这类不响应 SIGWINCH 重绘的程序)时,关 pane 依然【不清】,
// 否则屏幕永久空白。
test("关 pane 后剩余 pane 前台有进程时不清屏(round-144 保护)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);
  await waitPaneSession(page, PANE_A);

  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "LOG-LINE-KEEP-ME\r\n");
    // OSC 0 标题置为 vim → detectForegroundProcess → hasForeground=true
    window.__YH_E2E__.sendShellOutput(sid, "\x1b]0;vim\x07");
  }, `e2e-session-${PANE_A}`);
  await expect
    .poll(() => viewportText(page, PANE_A), { timeout: 5_000 })
    .toContain("LOG-LINE-KEEP-ME");
  // 等 hasForeground 落店(OSC 0 → title → detect → store)
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const w = window as unknown as Record<string, unknown>;
          const store = w.__zustandStore__ as {
            getState: () => {
              terminal: {
                tabs: Array<{
                  panes: Record<string, { hasForeground?: boolean }>;
                }>;
              };
            };
          };
          const tab = store.getState().terminal.tabs[0]!;
          return tab.panes["tab_seed_1"]?.hasForeground;
        }),
      { timeout: 5_000 },
    )
    .toBe(true);

  const paneB = await splitAndGetNewPane(page);
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "", "eof");
  }, `e2e-session-${paneB}`);
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(page.locator(".pane-leaf")).toHaveCount(1, { timeout: 5_000 });

  // refit 落定后内容必须还在(给足 RO → rAF → fit 的时间再断言)
  await page.waitForTimeout(500);
  expect(await viewportText(page, PANE_A)).toContain("LOG-LINE-KEEP-ME");
});

// v2.5.0 review 回归(授权泄漏):纵向(column)堆叠关 pane,幸存 pane 只
// 长 rows、cols 不变 → 本次 refit 不清屏,授权必须就地作废;旧实现泄漏
// true,下一次无关 resize(窗口改宽,cols 变)带陈旧授权强制 ED 2J,空闲
// shell 的可视内容被抹掉(round-144 空屏事故类)。
test("纵向关 pane 后无关 resize 不清屏(关 pane 授权不泄漏)", async ({
  page,
}) => {
  await seedStore(page, SEED_V31_COLUMN_SPLIT, 31);
  await page.goto("/");
  await waitForBoot(page);
  await waitPaneSession(page, PANE_A);
  await waitPaneSession(page, PANE_B);

  // pane A 写一行标记,确认进了可视区
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "VERTICAL-KEEP-MARKER\r\n");
  }, `e2e-session-${PANE_A}`);
  await expect
    .poll(() => viewportText(page, PANE_A), { timeout: 5_000 })
    .toContain("VERTICAL-KEEP-MARKER");

  // 关 pane B(column):pane A rows 变、cols 不变，不注入清屏。
  await page.evaluate((sid) => {
    window.__YH_E2E__.sendShellOutput(sid, "", "eof");
  }, `e2e-session-${PANE_B}`);
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(page.locator(".pane-leaf")).toHaveCount(1, { timeout: 5_000 });
  // 等关 pane refit 落定(> RESIZE_DEBOUNCE_MS 250ms,同时让后续 resize
  // 走 immediate 分支 —— 陈旧授权当年正是在这条分支被消费的)
  await page.waitForTimeout(600);
  expect(await viewportText(page, PANE_A)).toContain("VERTICAL-KEEP-MARKER");

  // 无关 resize:改窗口宽度 → pane A cols 变。陈旧授权若泄漏,这次 fit
  // 会强制 ED 2J 把标记抹出可视区。
  const colsBefore = await page.evaluate((pid) => {
    const w = window as unknown as {
      __YH_XTERMS__?: Map<string, { cols: number }>;
    };
    return w.__YH_XTERMS__?.get(pid)?.cols ?? 0;
  }, PANE_A);
  const size = page.viewportSize()!;
  await page.setViewportSize({ width: size.width - 280, height: size.height });
  // 先等 fit 真的发生(cols 变化落定),再等一个 debounce 窗口让「如果
  // 要清」的那次清屏完成,最后才断言 —— 不用绝对墙钟赌时序
  await expect
    .poll(
      () =>
        page.evaluate((pid) => {
          const w = window as unknown as {
            __YH_XTERMS__?: Map<string, { cols: number }>;
          };
          return w.__YH_XTERMS__?.get(pid)?.cols ?? 0;
        }, PANE_A),
      { timeout: 5_000 },
    )
    .not.toBe(colsBefore);
  await page.waitForTimeout(300);
  expect(await viewportText(page, PANE_A)).toContain("VERTICAL-KEEP-MARKER");
});
