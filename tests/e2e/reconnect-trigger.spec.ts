// tests/e2e/reconnect-trigger.spec.ts
//
// Round-100 regression lock: reconnectShell flips tab.status to
// "pending" + clears sessionId. Terminal.tsx's trigger effect (deps:
// [tab.status]) must fire and re-invoke the D1 closure (stored in
// doCreateRef), which calls createShellSession with measured cols/rows.
//
// Pre-round-100 bug: the D1 effect's deps were [tab.id, tab.cwd] —
// status was excluded to avoid the setTabSessionId-induced cleanup
// that aborts in-flight D1 work. But that also meant reconnectShell's
// status flip was a no-op for D1. The tab would stay "pending" forever
// and the user would see no PTY.
//
// This test forces the eof → reconnect flow and asserts that
// create_shell_session is called AGAIN after the reconnect (proving
// the trigger effect re-fires D1). Without the fix, the create call
// log stays empty after reconnect → test fails.

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";

async function setup(page: Page) {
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
          chatSessionId: "s_reconn",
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
              id: "tab-reconn",
              sessionId: "",
              title: "shell",
              cwd: "/tmp",
              hasForeground: false,
              status: "pending", // v27 migrate path: D1 takes over on first mount
              createdAt: 1,
            }],
            activeTabId: "tab-reconn",
          },
        },
        version: 27,
      }),
    );
  });
  await page.setViewportSize({ width: 1415, height: 900 });
  await page.goto("/");
  await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
  await page.waitForTimeout(1500); // D1 completes
}

async function getCreateShellCalls(page: Page): Promise<Array<{ cols?: number; rows?: number }>> {
  return page.evaluate(() => {
    const w = window as unknown as {
      __YH_E2E__?: { getInvokeLog: () => Array<{ cmd: string; args: unknown }> };
    };
    return (w.__YH_E2E__?.getInvokeLog?.() ?? [])
      .filter((c) => c.cmd === "create_shell_session")
      .map((c) => {
        const inner = (c.args as { args?: unknown })?.args;
        const obj = (inner ?? c.args) as { cols?: number; rows?: number };
        return { cols: obj.cols, rows: obj.rows };
      });
  });
}

test("reconnect: status=pending trigger effect re-fires D1 (round-100 fix)", async ({ page }) => {
  await setup(page);

  // D1 should have run once on initial mount. Capture the initial
  // create_shell_session call count.
  const initialCalls = await getCreateShellCalls(page);
  expect(initialCalls.length, "D1 must run on initial mount").toBe(1);

  // Now simulate reconnect: flip tab to "pending" + clear sessionId,
  // exactly like reconnectShell does. This is the test for whether
  // the trigger effect (deps: [tab.status]) fires and re-runs D1.
  await page.evaluate(() => {
    const w = window;
    const s = w.__zustandStore__;
    if (!s) throw new Error("__zustandStore__ not exposed in test env");
    const state = s.getState();
    // setTerminalTabs lives at the top level of state, not under
    // .terminal (zustand's getState returns the merged slice).
    // v31: status/sessionId 下沉到 pane —— reconnect 语义 = 把 pane 翻
    // "pending" + 清 sessionId(Terminal trigger effect 的 deps 是
    // pane.status)。保留 layout/activePaneId 不动。
    state.setTerminalTabs(
      state.terminal.tabs.map((t) => {
        const pid = t.activePaneId;
        const pane = t.panes[pid];
        return {
          ...t,
          panes: {
            ...t.panes,
            [pid]: { ...pane, sessionId: "", status: "pending" },
          },
        };
      }),
    );
  });

  // Wait for D1 to run (trigger effect → doCreateRef.current)
  await page.waitForTimeout(1500);

  // Now create_shell_session should have been called a SECOND time.
  // Pre-round-100 bug: the trigger effect didn't exist, so D1 never
  // re-fired. create_shell_session call count stayed at 1 → test
  // would fail. Post-round-100 fix: trigger effect fires, D1 calls
  // create_shell_session with measured cols/rows.
  const afterReconnect = await getCreateShellCalls(page);
  expect(
    afterReconnect.length,
    `reconnect must trigger D1: expected 2 create_shell_session calls (initial + reconnect), got ${afterReconnect.length}`,
  ).toBe(2);

  // Both calls should have measured cols (not 200 fallback)
  for (const call of afterReconnect) {
    expect(call.cols, "create_shell_session must include measured cols").toBeDefined();
    expect(call.cols).toBeLessThan(200); // not the 200x50 fallback
  }
});

// Task 3 (mem-leak): boot-race EOF fallback(唯一的 pane EOF 且
// closeOnEofHook 未注册)保留 dead tab,但必须按捕获的旧 session id 异步
// 补关一次;之后 reconnect 拿到新 session,owner 不得 close 新 ID。
test("Task 3: EOF fallback closes the captured old session id exactly once; reconnect new session is never closed", async ({
  page,
}) => {
  await setup(page);
  const initialCalls = await getCreateShellCalls(page);
  expect(initialCalls.length, "D1 must run on initial mount").toBe(1);

  // 正常挂载的 app 永远注册了 closeOnEofHook;DEV-only e2e 探针把它清掉,
  // 才能驱动 boot-race fallback 分支(见 terminalTabs.ts 探针注释)。
  await page.evaluate(() => {
    const w = window as unknown as {
      __kayaEofHookForTests__?: { setCloseOnEofHook: (fn: null) => void };
    };
    if (!w.__kayaEofHookForTests__) {
      throw new Error("__kayaEofHookForTests__ probe missing (DEV-only)");
    }
    w.__kayaEofHookForTests__.setCloseOnEofHook(null);
  });

  // EOF 唯一的 pane → fallback:dead tab 保留 + owner 补关 "e2e-session"。
  await page.evaluate(() => {
    window.__YH_E2E__.sendShellOutput("e2e-session", "", "eof");
  });

  const closeCalls = () =>
    page.evaluate(() =>
      (window.__YH_E2E__.getInvokeLog() ?? [])
        .filter((c) => c.cmd === "close_shell_session")
        .map((c) => (c.args as { session_id?: string })?.session_id),
    );
  await expect
    .poll(async () => (await closeCalls()).length, { timeout: 5000 })
    .toBe(1);
  expect(await closeCalls()).toEqual(["e2e-session"]);

  // reconnect:D1 重跑,这次 create 返回**新** session id。
  await page.evaluate(() => {
    window.__YH_E2E__.setCreateShellSessionId("e2e-session-2");
    const w = window as unknown as {
      __zustandStore__: {
        getState: () => {
          terminal: { tabs: Array<{ id: string; activePaneId: string; panes: Record<string, { id: string; sessionId: string; status: string }> }> };
          setTerminalTabs: (tabs: unknown) => void;
        };
      };
    };
    const state = w.__zustandStore__.getState();
    state.setTerminalTabs(
      state.terminal.tabs.map((t) => {
        const pid = t.activePaneId;
        const pane = t.panes[pid]!;
        return {
          ...t,
          panes: {
            ...t.panes,
            [pid]: { ...pane, sessionId: "", status: "pending" },
          },
        };
      }),
    );
  });

  // 第二次 create 落地(pane 获得新 session id)。
  await expect
    .poll(async () => (await getCreateShellCalls(page)).length, { timeout: 10000 })
    .toBe(2);

  // 给 owner 的迟到收尾留时间,然后总断言:close 只针对原 ID,新 ID
  // 绝不被 close。
  await page.waitForTimeout(500);
  expect(await closeCalls()).toEqual(["e2e-session"]);
});
