// E2E tests for terminal scrollback persistence and static restart history.
//
// Spec coverage (this file):
//   ✅ Boot path: prepare/read/discard use a per-pane replay lease
//   ✅ Static history completes before early and buffered live output
//   ✅ Multi-chunk history over 512KiB and history-only IPC degradation
//   ✅ Live chunks: persistence gate reaches the backend and chunks
//      are persisted (the shim simulates the Rust dispatcher append)
//   ✅ Close tab: delete_scrollback invoked
//   ✅ Settings toggle: scrollbackPersistence=false syncs the backend
//      (set_scrollback_persistence) and stops appends
//   ✅ Writer-registration race retains the prepared static history
//
// round-143 (97b818e): the per-chunk `append_scrollback` IPC command
// was REMOVED — scrollback appends now run on the Rust dispatcher
// thread inside `create_shell_session` (the bytes already exist
// there). The frontend's remaining persistence roles: pass the
// store's scrollbackPersistence snapshot in CreateSessionArgs at
// session creation, and call `syncScrollbackPersistence` when the
// Settings toggle changes. The shim mirrors the dispatcher append so
// this spec still verifies the persistence gate end-to-end.
//
// Spec: docs/superpowers/specs/2026-07-07-round-89-scrollback-persistence.md

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { appChord, seedStore } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";

const PERSISTED_TAB_ID = "e2e-tab-persist";

// ── Helpers ────────────────────────────────────────────────────────────

async function clearInvokeLog(page: Page) {
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
}

async function getInvokeLog(page: Page) {
  return page.evaluate(() => window.__YH_E2E__.getInvokeLog());
}

async function getScrollback(page: Page, tabId: string) {
  return page.evaluate((id) => window.__YH_E2E__.getScrollback(id), tabId);
}

async function setReadScrollback(
  page: Page,
  tabId: string,
  content: string,
) {
  await page.evaluate(
    ({ id, c }) => window.__YH_E2E__.setReadScrollback(id, c),
    { id: tabId, c: content },
  );
}

async function sendShellOutput(page: Page, sessionId: string, data: string) {
  await page.evaluate(
    ({ sid, d }) => window.__YH_E2E__.sendShellOutput(sid, d),
    { sid: sessionId, d: data },
  );
}

// ── Tests ──────────────────────────────────────────────────────────────

test.describe("scrollback persistence (round-89)", () => {
  test.beforeEach(async ({ page }) => {
    await installTauriShim(page);
    // Seed a single tab with the round-89 schema (version: 24 includes
    // the scrollbackPersistence field). The tab id is stable across
    // tests so we can target it for read_scrollback / delete_scrollback
    // assertions without fishing sessionId out of createShellSession.
    await seedStore(page, {
      llm: {
        provider: "openai-compatible",
        baseUrl: "https://api.deepseek.com/v1",
        apiKey: "sk-test",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-reasoner",
        thinking: false,
        maxContextMessages: 50,
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [
          {
            id: PERSISTED_TAB_ID,
            sessionId: "",
            title: "shell",
            cwd: "~/.kaya",
            hasForeground: false,
            status: "alive",
            createdAt: 1,
          },
        ],
        activeTabId: PERSISTED_TAB_ID,
      },
      scrollbackPersistence: true,
    });
  });

  test("boot: static history uses prepare/read/discard replay lease", async ({
    page,
  }) => {
    await page.context().addInitScript(
      ([id, content]) => {
        window.__YH_E2E__.setReadScrollback(id, content);
      },
      [PERSISTED_TAB_ID, "PERSISTED-OUTPUT-FROM-PREVIOUS-SESSION"],
    );

    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    await expect
      .poll(
        async () =>
          (await getInvokeLog(page)).some(
            (c) => c.cmd === "read_scrollback_chunk",
          ),
        { timeout: 10_000 },
      )
      .toBe(true);

    const log = await getInvokeLog(page);
    const prepare = log.find((c) => c.cmd === "prepare_scrollback_replay");
    expect((prepare?.args as { args?: { tab_id?: string } })?.args).toEqual({
      tab_id: PERSISTED_TAB_ID,
    });
    const read = log.find((c) => c.cmd === "read_scrollback_chunk");
    expect((read?.args as { args?: Record<string, unknown> })?.args).toEqual({
      replay_id: `e2e-replay-${PERSISTED_TAB_ID}`,
      offset: 0,
      rows: expect.any(Number),
      cols: expect.any(Number),
    });
    await expect
      .poll(async () =>
        (await getInvokeLog(page)).some((c) =>
          c.cmd === "discard_scrollback_replay"
          && (c.args as { args?: { replay_id?: string } }).args?.replay_id
            === `e2e-replay-${PERSISTED_TAB_ID}`
        ),
      )
      .toBe(true);
  });

  test("boot: >512KiB static history precedes early live output and never closes the new PTY", async ({
    page,
  }) => {
    const OLD = "OLD-HISTORY";
    const NEW = "NEW-LIVE";
    const TAIL = "TAIL-MARKER-AFTER-512K";
    const big = `${OLD}\n${"🦀".repeat(160 * 1024)}\r\n${TAIL}\r\n`;
    await page.context().addInitScript(
      ([id, content]) => {
        window.__YH_E2E__.setReadScrollback(id, content);
        const blocked = new Promise<unknown>((resolve) => {
          (window as unknown as { __releaseHistory: () => void }).__releaseHistory = () => {
            window.__YH_E2E__.clearInvokeResult("read_scrollback_chunk");
            resolve({
              data: "OLD-HISTORY\n",
              next_offset: 12,
              done: false,
              degraded: false,
            });
          };
        });
        window.__YH_E2E__.setInvokeResult("read_scrollback_chunk", blocked);
      },
      [PERSISTED_TAB_ID, big],
    );

    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    await expect
      .poll(async () => {
        const log = await getInvokeLog(page);
        return log.some((c) => c.cmd === "create_shell_session")
          && log.some((c) => c.cmd === "read_scrollback_chunk");
      })
      .toBe(true);

    const rows = page.locator(
      `.pane-leaf[data-pane-id="${PERSISTED_TAB_ID}"] .xterm-rows`,
    );
    await sendShellOutput(page, "e2e-session", `${NEW}\r\n`);
    await expect(rows).not.toContainText(NEW);
    await page.evaluate(() => {
      (window as unknown as { __releaseHistory: () => void }).__releaseHistory();
    });

    await expect
      .poll(
        async () =>
          (await getInvokeLog(page)).filter(
            (c) => c.cmd === "read_scrollback_chunk",
          ).length,
        { timeout: 15_000 },
      )
      .toBeGreaterThanOrEqual(3);
    const offsets = (await getInvokeLog(page))
      .filter((c) => c.cmd === "read_scrollback_chunk")
      .map((c) => {
        const args = (c.args as { args?: { replay_id?: string; offset?: number } }).args;
        return args?.replay_id === `e2e-replay-${PERSISTED_TAB_ID}`
          ? (args.offset ?? -1)
          : -1;
      })
      .filter((offset) => offset >= 0);
    expect(offsets[0]).toBe(0);
    for (let i = 1; i < offsets.length; i++) {
      expect(offsets[i]).toBeGreaterThan(offsets[i - 1]);
    }

    await expect(rows).toContainText(TAIL, { timeout: 10_000 });
    await expect(rows).toContainText(NEW, { timeout: 10_000 });
    const text = await page.evaluate((paneId) => {
      const term = (window as unknown as {
        __YH_XTERMS__?: Map<string, {
          buffer: { active: {
            length: number;
            getLine: (index: number) => { translateToString: (trim: boolean) => string } | undefined;
          } };
        }>;
      }).__YH_XTERMS__?.get(paneId);
      if (!term) return "";
      return Array.from({ length: term.buffer.active.length }, (_, index) =>
        term.buffer.active.getLine(index)?.translateToString(true) ?? "",
      ).join("\n");
    }, PERSISTED_TAB_ID);
    expect(text.indexOf(OLD)).toBeGreaterThanOrEqual(0);
    expect(text.indexOf(OLD)).toBeLessThan(text.indexOf(NEW));
    expect(
      (await getInvokeLog(page)).filter((c) => c.cmd === "close_shell_session"),
    ).toHaveLength(0);

    const overlay = page.locator(".terminal-overlay:visible").first();
    await overlay.click();
    await page.keyboard.type("W");
    await expect
      .poll(async () =>
        (await page.evaluate(() => window.__YH_E2E__.getShellWrites())).some(
          (write) => write.tabId === PERSISTED_TAB_ID && write.data?.includes("W"),
        ),
      )
      .toBe(true);
  });

  test("boot: history IPC rejection is degraded, keeps the shell alive, and accepts input", async ({
    page,
  }) => {
    await page.context().addInitScript((id) => {
      window.__YH_E2E__.setReadScrollback(id, "HISTORY-WILL-FAIL\r\n");
      window.__YH_E2E__.failCommand("read_scrollback_chunk", "e2e-history-read-failed");
    }, PERSISTED_TAB_ID);
    // 2026-11-11:用户要求完全去掉「历史未能完整恢复，已进入新的 shell」。
    // 负向断言不能写成 `toBeHidden()` —— 断言瞬间还没渲染就会假绿。这里
    // 用 sticky 观察器记录该文案**是否曾经**出现在 DOM 里:旧实现必然在
    // 历史读失败后渲染(RED),新实现恒为 false(GREEN)。
    await page.addInitScript((needle) => {
      const w = window as unknown as { __kayaDegradedCopySeen?: boolean };
      w.__kayaDegradedCopySeen = false;
      const scan = () => {
        if (document.body?.textContent?.includes(needle)) {
          w.__kayaDegradedCopySeen = true;
        }
      };
      new MutationObserver(scan).observe(document, {
        childList: true,
        subtree: true,
        characterData: true,
      });
      document.addEventListener("DOMContentLoaded", scan);
    }, "历史未能完整恢复，已进入新的 shell");

    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    await expect
      .poll(async () =>
        (await getInvokeLog(page)).some((c) => c.cmd === "read_scrollback_chunk"),
      )
      .toBe(true);
    await expect
      .poll(() => page.evaluate((id) => {
        const store = (window as unknown as {
          __zustandStore__: {
            getState: () => {
              terminal: { tabs: Array<{ panes: Record<string, { status: string; sessionId: string }> }> };
            };
          };
        }).__zustandStore__;
        const pane = store.getState().terminal.tabs[0]?.panes[id];
        return pane ? { status: pane.status, sessionId: pane.sessionId } : null;
      }, PERSISTED_TAB_ID))
      .toEqual({ status: "alive", sessionId: "e2e-session" });
    expect(
      (await getInvokeLog(page)).filter((c) => c.cmd === "close_shell_session"),
    ).toHaveLength(0);

    const overlay = page.locator(".terminal-overlay:visible").first();
    await overlay.click();
    await page.keyboard.type("K");
    await expect
      .poll(async () =>
        (await page.evaluate(() => window.__YH_E2E__.getShellWrites())).some(
          (write) => write.tabId === PERSISTED_TAB_ID && write.data?.includes("K"),
        ),
      )
      .toBe(true);

    // 降级提示已完全移除:历史读失败后 DOM 里不得出现该文案。
    await expect
      .poll(() =>
        page.evaluate(
          () =>
            (window as unknown as { __kayaDegradedCopySeen?: boolean })
              .__kayaDegradedCopySeen ?? false,
        ),
      )
      .toBe(false);
  });

  test("live chunks: persistence gate reaches the backend and chunks are persisted", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    // The session is created during the boot D1 chain (after 就绪) —
    // poll until the create lands, then verify the frontend passed
    // the store's scrollbackPersistence snapshot (round-143: that
    // snapshot is the persistence gate for the Rust dispatcher).
    await expect
      .poll(
        async () =>
          (await getInvokeLog(page)).some(
            (c) => c.cmd === "create_shell_session",
          ),
        { timeout: 10_000 },
      )
      .toBe(true);
    const bootLog = await getInvokeLog(page);
    const create = bootLog.find((c) => c.cmd === "create_shell_session");
    const createArgs = (
      create?.args as { args?: { scrollback_persistence?: boolean } } | undefined
    )?.args;
    expect(createArgs?.scrollback_persistence).toBe(true);

    await clearInvokeLog(page);
    // Send three PTY chunks as if zsh were running.
    await sendShellOutput(page, "e2e-session", "hello ");
    await sendShellOutput(page, "e2e-session", "world");
    await sendShellOutput(page, "e2e-session", "\n");
    // Let the (simulated) dispatcher append settle.
    await page.waitForTimeout(200);

    const log = await getInvokeLog(page);
    // round-143: the per-chunk append_scrollback IPC round-trip is
    // GONE — appends run on the Rust dispatcher thread, so the
    // frontend must NOT re-send every chunk back over IPC (the perf
    // fix that motivated the move).
    const appends = log.filter((c) => c.cmd === "append_scrollback");
    expect(
      appends.length,
      "append_scrollback IPC must NOT be re-invoked per chunk (round-143)",
    ).toBe(0);

    // The shim mirrors the Rust dispatcher's per-tab disk append —
    // assert it received the same concatenated content.
    const persisted = await getScrollback(page, PERSISTED_TAB_ID);
    expect(persisted).toContain("hello ");
    expect(persisted).toContain("world");
    expect(persisted).toContain("\n");
  });

  test("settings toggle: scrollbackPersistence=false syncs the backend and stops appends", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    // Wait for the boot session create (same reason as the live
    // chunks test) so the toggle below flips an existing session.
    await expect
      .poll(
        async () =>
          (await getInvokeLog(page)).some(
            (c) => c.cmd === "create_shell_session",
          ),
        { timeout: 10_000 },
      )
      .toBe(true);

    // round-143: the store setter alone does NOT sync — the live
    // backend flip lives in Settings.tsx onChange
    // (syncScrollbackPersistence → set_scrollback_persistence). Go
    // through the actual Settings UI so the wiring is exercised.
    await clearInvokeLog(page);
    await page.getByRole("button", { name: "设置" }).click();
    // 2026-10-12 Task 3:默认落地 tab 改为「模型」;scrollback 开关在
    // 「通用」tab,显式切过去(默认视口下可见的是左导航 settings-nav-*)。
    await page.getByTestId("settings-nav-appearance-terminal").click();
    const toggle = page.getByTestId("settings-scrollback-persistence");
    await expect(toggle).toBeVisible();
    // Seeded ON — uncheck to turn persistence off.
    await toggle.uncheck();
    // Let the fire-and-forget sync settle.
    await page.waitForTimeout(200);

    const log = await getInvokeLog(page);
    const syncs = log.filter((c) => c.cmd === "set_scrollback_persistence");
    expect(syncs.length).toBeGreaterThanOrEqual(1);
    expect(syncs[0]?.args).toEqual({ enabled: false });

    // With persistence off, the (simulated Rust dispatcher) append
    // stops — the per-tab log stays empty.
    await sendShellOutput(page, "e2e-session", "no-persist");
    await page.waitForTimeout(200);
    const persisted = await getScrollback(page, PERSISTED_TAB_ID);
    expect(persisted).toBe("");
  });

  test("close tab: delete_scrollback is invoked when user closes the tab", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    await page.waitForTimeout(300);

    // Seed the per-tab log so delete has something to remove.
    await setReadScrollback(page, PERSISTED_TAB_ID, "to-be-deleted");
    await page.waitForTimeout(50);

    await clearInvokeLog(page);
    // v33: 关最后一个 tab = 关 app(confirmAndCloseApp,不走路径上的
    // closeTab/delete_scrollback)。本用例锁定的是「关 tab →
    // delete_scrollback」,所以先 ⌘T 建第二个 tab,再切回第一个
    // (⌘1),此时关它走的仍是 closePane → closeTabCore 路径。
    await page.keyboard.press(appChord("KeyT"));
    await page.waitForTimeout(300);
    await page.keyboard.press(appChord("Digit1"));
    await page.waitForTimeout(200);
    // Round-91: ⌘W 只在焦点在 terminal-overlay (shell) 时关 active tab;
    // 焦点在 body / 新建按钮 → 走 app close confirm 路径(我们不想要那
    // 个 dialog 弹出来污染这个 test)。所以这里先 focus terminal-overlay,
    // 再按 ⌘W 走真正的 closeTab 路径。TabStrip × 按钮也走同一条路,
    // 但 ⌘W + confirm-dialog-ok 流程已经覆盖了 ⌘W 这条 hotkey path。
    await page.locator(".terminal-overlay:visible").first().click();
    await expect(
      page.locator(".terminal-overlay:visible").first(),
    ).toBeFocused();
    await page.keyboard.press(appChord("KeyW"));
    // Round-90: ⌘W → confirmCloseTab dialog → OK → closeTab
    // → delete_scrollback. 点 OK 让 tab 真关掉。
    await page.getByTestId("confirm-dialog-ok").click();
    await page.waitForTimeout(300);

    const log = await getInvokeLog(page);
    const deletes = log.filter(
      (c) => c.cmd === "delete_scrollback",
    ) as Array<{ cmd: string; args: unknown }>;
    expect(deletes.length).toBeGreaterThanOrEqual(1);
    const deleteForTab = deletes.find((d) => {
      const a = d.args as { args?: { tab_id?: string } } | undefined;
      return a?.args?.tab_id === PERSISTED_TAB_ID;
    });
    expect(deleteForTab).toBeTruthy();

    // The shim's log for this tab should be gone.
    const persisted = await getScrollback(page, PERSISTED_TAB_ID);
    expect(persisted).toBe("");
  });

  // Writer registration may lag session-id commit. The bounded deferred-history
  // path must retain the prepared static snapshot until the writer arrives.
  // Observable signals: create + replay-id read complete, while the raw log
  // remains available for a later restart.
  test("race-window: persisted content survives a quick restart pass", async ({
    page,
  }) => {
    // Pre-seed the per-tab log with a previous session's content.
    await page.context().addInitScript(
      ([id, content]) => {
        (window as unknown as { __YH_E2E__: { setReadScrollback: (id: string, content: string) => void } })
          .__YH_E2E__.setReadScrollback(id, content);
      },
      [PERSISTED_TAB_ID, "PERSISTED-AFTER-FIX-MUST-NOT-DROP"],
    );

    await page.goto("/");
    await waitForBoot(page, { timeout: 15_000 });
    await expect
      .poll(async () =>
        (await getInvokeLog(page)).some((c) =>
          c.cmd === "discard_scrollback_replay"
          && (c.args as { args?: { replay_id?: string } }).args?.replay_id
            === `e2e-replay-${PERSISTED_TAB_ID}`
        ),
      )
      .toBe(true);

    // After boot completes, the persisted content for this tab MUST
    // still be available in the shim's per-tab log — the read happened
    // (replay consumed the content) and nothing appended to the empty
    // current shell session's log should have wiped it (round-143:
    // appends run Rust-side and only for output the session actually
    // emits; boot emits nothing). Production Rust reads the log,
    // writes to xterm, leaves the log file untouched — so the shim
    // does the same.
    const persistedAfterBoot = await getScrollback(page, PERSISTED_TAB_ID);
    expect(persistedAfterBoot).toBe("PERSISTED-AFTER-FIX-MUST-NOT-DROP");
  });
});
