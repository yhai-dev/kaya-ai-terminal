import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { appChord } from "./helpers/hotkey";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
});

/**
 * Regression test for layout bug:
 * `.app-root` was `display: flex` without `flex-direction: column`, so
 * `app-topbar` and `app-body` were laid out side-by-side (row direction)
 * instead of stacked vertically. Topbar took ~430px on the left, body
 * (containing chat+terminal) took the right 850px. The user reported
 * this as the "chat panel in the middle, terminal on the right" bug.
 *
 * This test pins the correct layout: topbar on top (full width, ~44px tall),
 * body below (full width, taking remaining height), chat on left of body,
 * terminal on right of body.
 */
test("layout: topbar is on top (full width, short height), body below it (full width)", async ({
  page,
}) => {
  await page.goto("/");
  await page.waitForLoadState("networkidle");
  // networkidle 只保证网络静默,不保证 React 已挂载 —— 主机繁忙时
  // evaluate 会抢到渲染前的 null(2026-09-05 全量 e2e flake,与
  // 下方 portrait 用例同款)。
  await page.waitForSelector(".app-topbar");

  const m = await page.evaluate(() => {
    const get = (sel: string) => {
      const el = document.querySelector(sel) as HTMLElement | null;
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return { x: r.x, y: r.y, w: r.width, h: r.height };
    };
    return {
      viewport: { w: window.innerWidth, h: window.innerHeight },
      topbar: get(".app-topbar"),
      body: get(".app-body"),
      chat: get(".pane-chat"),
      terminal: get(".pane-terminal"),
    };
  });

  // Sanity: all elements must exist
  expect(m.topbar).not.toBeNull();
  expect(m.body).not.toBeNull();
  expect(m.chat).not.toBeNull();
  expect(m.terminal).not.toBeNull();

  // Topbar is at the very top (y near 0) and is full width
  expect(m.topbar!.y).toBeLessThan(5);
  expect(m.topbar!.w).toBeGreaterThan(m.viewport.w * 0.95);
  // Topbar is short (~44px, not full height)
  expect(m.topbar!.h).toBeLessThan(60);
  expect(m.topbar!.h).toBeGreaterThan(30);

  // Body is BELOW the topbar (y >= topbar height)
  expect(m.body!.y).toBeGreaterThanOrEqual(m.topbar!.h - 1);
  // Body is full width
  expect(m.body!.w).toBeGreaterThan(m.viewport.w * 0.95);
  // Body takes remaining vertical space (top to bottom)
  expect(m.body!.h).toBeGreaterThan(m.viewport.h * 0.85);

  // Chat is to the LEFT of the terminal
  expect(m.chat!.x).toBeLessThan(m.terminal!.x);
  // Both are at the same y (same row, both children of body)
  expect(Math.abs(m.chat!.y - m.terminal!.y)).toBeLessThan(2);
  // Chat takes ~45% of body width (45% default with some tolerance)
  expect(m.chat!.w / m.body!.w).toBeGreaterThan(0.4);
  expect(m.chat!.w / m.body!.w).toBeLessThan(0.5);
});

/**
 * Regression test for Tauri fullscreen portrait layout collapse:
 * The chat panel stopped at ~67% of viewport height in Tauri macOS
 * fullscreen portrait (1726×2000), leaving ~33% black gap below the
 * composer. Cause was `flex: 1` on `.app-body` not propagating as a
 * definite height for `.pane { height: 100% }` to resolve against.
 * Fix: CSS Grid `grid-template-rows: 44px 1fr` gives `.app-body` an
 * explicit track height.
 *
 * Locks: body fills (viewport − topbar) and both panes fill body,
 * regardless of orientation / viewport size.
 */
test("layout: body fills viewport in portrait orientation", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1726, height: 2000 });
  await page.goto("/");
  await page.waitForLoadState("networkidle");
  // 同上:networkidle ≠ React 已挂载,先等 topbar 出现再量布局。
  await page.waitForSelector(".app-topbar");

  const m = await page.evaluate(() => {
    const get = (sel: string) => {
      const el = document.querySelector(sel) as HTMLElement | null;
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return { x: r.x, y: r.y, w: r.width, h: r.height };
    };
    return {
      viewport: { w: window.innerWidth, h: window.innerHeight },
      topbar: get(".app-topbar"),
      body: get(".app-body"),
      chat: get(".pane-chat"),
      terminal: get(".pane-terminal"),
    };
  });

  expect(m.topbar).not.toBeNull();
  expect(m.body).not.toBeNull();
  expect(m.chat).not.toBeNull();
  expect(m.terminal).not.toBeNull();

  // body height = viewport − topbar (44px), ±2px tolerance
  const expected = m.viewport.h - m.topbar!.h;
  expect(m.body!.h).toBeGreaterThan(expected - 2);
  expect(m.body!.h).toBeLessThan(expected + 2);

  // Both panes fill body height (covers the bug where panes stopped at ~67%)
  expect(m.chat!.h).toBeGreaterThan(m.viewport.h * 0.85);
  expect(m.terminal!.h).toBeGreaterThan(m.viewport.h * 0.85);
});

// v21: topbar three-state views / ⌘⇧F + persistence — round-74 collapsible panes
test.describe("layout — collapsible panes (round-74)", () => {
  test.beforeEach(async ({ page }) => {
    await page.goto("/");
    // Wait for the app to boot (PTY + LLM listeners ready).
    // 2026-11-16:聊天头部那个重复的聚焦按钮已移除 —— 顶栏三态视图按钮是
    // 等价的稳定标记(分屏 / 聊天 / 终端)。
    await page.waitForSelector(".workspace-views button");
  });

  // 2026-11-16:聊天头部那个重复的聚焦按钮已移除(只剩会话级动作),
  // 视图切换全部走顶栏三态 / ⌘⇧F / 综合菜单。
  test("chat header has no focus button; topbar three-state drives viewMode", async ({
    page,
  }) => {
    await expect(page.getByTestId("chat-session-actions")).toBeVisible();
    await expect(page.getByTestId("focus-btn")).toHaveCount(0);
    const modes = page.locator(".workspace-views button");
    await expect(modes).toHaveCount(3);
    await modes.nth(1).click();
    await expect(page.locator(".pane-terminal")).toBeHidden();
    await modes.nth(0).click();
    await expect(page.locator(".pane-terminal")).toBeVisible();
    await expect(page.locator(".pane-chat")).toBeVisible();
  });

  test("顶栏三态「聊天」隐藏终端 pane(chat-focused)", async ({ page }) => {
    await page.locator(".workspace-views button").nth(1).click();
    // round-76: pane stays MOUNTED in DOM (preserves xterm scrollback
    // across viewMode flips); only its visibility toggles via the HTML
    // `hidden` attribute. Pre-fix the pane unmounted (count=0) and
    // term.dispose() wiped the xterm scrollback — round-23/round-76
    // regression test in App.layout.test.tsx pins the new invariant.
    await expect(page.locator(".pane-terminal")).toBeHidden();
    // 2026-09-11 regression:`.pane { display: flex }` 会覆盖 UA 的
    // `[hidden] { display: none }`,导致 pane 只是宽 0% 却仍参与布局 ——
    // xterm 的 FitAddon 读到 width≈0 → cols=2,把正在跑的 TUI SIGWINCH
    // 到极小宽度(乱码/卡死)。`toBeHidden()` 会被「宽 0」误判通过,故这里
    // 必须直接断言 computed display 真的是 none。
    const termDisplay = await page
      .locator(".pane-terminal")
      .evaluate((el) => getComputedStyle(el).display);
    expect(termDisplay).toBe("none");
    // Chat pane present, fills remaining width after the always-rendered
    // 4px `.pane-drag-strip` (App.css:246, mousedown flips viewMode back
    // to "split") and the 20px `.chat-rail` glued to the Chat pane's right
    // edge (2026-09-20 用户拍板 A/D:常驻 Chat 收起/展开把手 —— 行为正确,
    // 期望从 viewport − 4 修正为 viewport − 4 − 20)。
    await expect(page.locator(".pane-chat")).toBeVisible();
    await expect(page.getByTestId("chat-rail")).toBeVisible();
    await page.waitForTimeout(250); // wait for 200ms transition + buffer
    const chatBox = await page.locator(".pane-chat").boundingBox();
    const viewport = page.viewportSize();
    const agentsRail = await page.getByTestId("agents-sidebar-rail").boundingBox();
    expect(chatBox!.width).toBeCloseTo(viewport!.width - 4 - 20 - (agentsRail?.width ?? 0), 0);
  });

  // v22 (round-75): ⌘1 and ⌘0 were reassigned from layout (chat-focused /
  // split-mode) to tab switching (first tab / last tab). Layout switching
  // now has two entry points: the topbar `.workspace-views` three-state
  // group (分屏 / 聊天 / 终端, direct target) and ⌘⇧F / 综合菜单「聚焦」
  // (toggle toward the last-active pane).
  // 2026-11-16:聊天头部那个重复的聚焦按钮已移除(与三态直达语义重叠)。
  // The default `lastActivePane` is already "chat" (store initial state),
  // so ⌘⇧F takes the chat branch without an explicit seed.
  test("⌘⇧F focuses chat from split mode (default lastActive=chat)", async ({
    page,
  }) => {
    await page.keyboard.press(appChord("KeyF", { shift: true }));
    // round-76: pane stays mounted; visibility via HTML hidden attribute.
    await expect(page.locator(".pane-terminal")).toBeHidden();
    await expect(page.locator(".pane-chat")).toBeVisible();
  });

  test("⌘⇧F returns to split mode from chat-focused", async ({
    page,
  }) => {
    await page.keyboard.press(appChord("KeyF", { shift: true })); // → chat-focused
    await page.keyboard.press(appChord("KeyF", { shift: true })); // → split
    await expect(page.locator(".pane-chat")).toBeVisible();
    await expect(page.locator(".pane-terminal")).toBeVisible();
    await expect(page.locator(".splitter")).toBeVisible();
  });

  test("⌘⇧F focuses terminal from split mode when lastActive=terminal", async ({
    page,
  }) => {
    // Flip lastActivePane so ⌘⇧F enters terminal-focused instead of
    // chat-focused. Covers the symmetric branch in App.tsx's
    // toggleFocusMode().
    await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { setLastActivePane: (p: "chat" | "terminal") => void } }
        | undefined;
      store?.getState().setLastActivePane("terminal");
    });
    await page.keyboard.press(appChord("KeyF", { shift: true }));
    await expect(page.locator(".pane-chat")).toBeHidden();
    await expect(page.locator(".pane-terminal")).toBeVisible();
  });

  test("顶栏三态「终端」直达 terminal-focused", async ({ page }) => {
    await page.locator(".workspace-views button").nth(2).click();
    await expect(page.locator(".pane-chat")).toBeHidden();
    await expect(page.locator(".pane-terminal")).toBeVisible();
  });

  test("drag splitter still works in split mode (regression)", async ({ page }) => {
    // Pre-condition: split mode
    await expect(page.locator(".splitter")).toBeVisible();
    await page.waitForTimeout(100); // let any prior transition settle before measuring baseline
    const initialChatBox = await page.locator(".pane-chat").boundingBox();
    // Drag the splitter 100px to the right
    const splitterBox = await page.locator(".splitter").boundingBox();
    await page.mouse.move(splitterBox!.x + splitterBox!.width / 2, splitterBox!.y + splitterBox!.height / 2);
    await page.mouse.down();
    await page.mouse.move(splitterBox!.x + 100, splitterBox!.y + splitterBox!.height / 2);
    await page.mouse.up();
    await page.waitForTimeout(300); // wait for 200ms CSS transition + buffer before reading post-drag bbox
    const newChatBox = await page.locator(".pane-chat").boundingBox();
    expect(newChatBox!.width).toBeGreaterThan(initialChatBox!.width);
  });

  test("viewMode persists across page reload", async ({ page }) => {
    // Set focused mode(顶栏三态「聊天」)
    await page.locator(".workspace-views button").nth(1).click();
    await expect(page.locator(".pane-terminal")).toBeHidden();
    // round-118 (2026-07-14): zustand persist is 500ms-debounced
    // (round-114 P0-A). Wait for the trailing-edge flush so reload
    // sees the new viewMode in localStorage — otherwise reload
    // rehydrates from the pre-click value (default "split") and
    // the post-reload assertion sees .pane-terminal visible.
    await page.waitForTimeout(600);
    // Reload
    await page.reload();
    await page.waitForSelector(".workspace-views button");
    // Mode should still be chat-focused (round-76: pane stays
    // mounted, visibility via hidden attribute)
    await expect(page.locator(".pane-terminal")).toBeHidden();
    await expect(page.locator(".pane-chat")).toBeVisible();
  });
});

/**
 * Regression test for the terminal-pane height-chain collapse (round-93).
 *
 * User report (2026-07-08, fullscreen): "全屏状态下(terminal-focused 模式),
 * shell 只占了上半部分空间,滚动条也固定在了中间,下半部分空间完全是空白".
 *
 * Root cause: `<TerminalPanelMulti>` renders each tab wrapped in a
 * `<div data-testid="terminal-panel" className="terminal-panel">` with no
 * inline style. Without explicit styling, the wrapper is `display: block` /
 * `height: auto`, so `.terminal-pane` (which declares `height: 100%`)
 * resolves against an indefinite parent and collapses to its content
 * height — xterm.js mounts with default 24 rows × 18px = ~432px, the
 * locked content propagates back up the chain, ResizeObserver never
 * sees the container grow beyond 432px, fit() never refits. In windowed
 * mode the gap (~90px at 600h) was small enough to ignore; in macOS
 * fullscreen (900h) the gap balloons to ~392px and matches the user
 * report.
 *
 * Fix (round-93): TerminalPanelMulti adds `className="terminal-panel"`;
 * App.css adds `.terminal-panel:not([hidden]) { height: 100%; min-height: 0;
 * display: flex; flex-direction: column }`. The `:not([hidden])` guard
 * is critical — inactive tabs use the HTML `hidden` attribute (= user-agent
 * `[hidden] { display: none }`) to disappear without unmounting, and a
 * naive `.terminal-panel { display: flex }` would override that user-agent
 * rule and re-show every inactive tab's xterm.
 *
 * Lock: with terminal-focused mode active at a tall viewport, the inner
 * `[data-testid="terminal-panel"]`, `.terminal-pane`, and
 * `.terminal-body` all fill `body.h − tabStrip.h`. Pre-fix all three
 * measure ~446px (the locked xterm intrinsic); post-fix they fill the
 * full available height (~824px at 900h viewport).
 */
// Round-93: regression test for the height chain collapse at the
// unstyled `<div data-testid="terminal-panel">` wrapper. The Tauri shim
// + localStorage seed are scoped to this describe so we don't disturb
// the persistence-focused tests above (which check that localStorage
// rehydrate keeps `viewMode` intact across reload — a top-level
// beforeEach that overwrites localStorage on every navigation breaks
// them, as a previous iteration of this test caught).
test.describe("layout — terminal fills fullscreen (round-93)", () => {
  test.beforeEach(async ({ page }) => {
    // Tauri IPC shim — provides create_shell_session stub so the boot IIFE
    // (installShellOutputRouter → createShellSession per tab → setReady) can
    // complete under Vite dev server without a real Tauri runtime.
    // Same setup used by terminal.spec.ts.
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
          // Use an older version so zustand's persist middleware
          // runs the `migrate` body on every page load. This forces the
          // default-tab initialization that produces a usable
          // `terminal.tabs[]` for App.tsx's boot IIFE. If we wrote
          // version: 25 (current) without seeding `terminal` too,
          // versions would match → migrate would NOT run → boot would
          // see `terminal: { tabs: [] }` → no createShellSession calls
          // → `ready=true` with empty tabs → TerminalPanelMulti renders
          // empty → `.terminal-pane` never appears → test times out.
          // Same trick used by `terminal.spec.ts` (version: 16).
          version: 24,
        }),
      );
    });
  });

test("layout: terminal pane fills viewport in terminal-focused mode (round-93 hypothesis)", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto("/");
    await waitForBoot(page);

  // Enter terminal-focused mode via the topbar three-state button
  // (2026-11-16:聊天头部那个按 lastActivePane 折叠的聚焦按钮已移除;
  // 「按最后活跃 pane」语义走 ⌘⇧F / 综合菜单「聚焦」)。
  await page.waitForSelector(".workspace-views button");
  await page.locator(".workspace-views button").nth(2).click();
  // Panes stay mounted; terminal-focused hides Chat with CSS.
  await expect(page.locator(".pane-terminal")).toBeVisible();
  await expect(page.locator(".pane-chat")).toBeHidden();

  // Wait for the actual <Terminal> (post-boot). <TerminalBooting /> renders
  // `.terminal-pane`/`.terminal-body` too, so we use the overlay textarea
  // (`[data-testid="terminal-overlay"]`) which is unique to <Terminal>.
  await page.waitForSelector('[data-testid="terminal-overlay"]', {
    timeout: 15_000,
  });
  // Settle CSS transitions + ResizeObserver storm (80ms debounce + RAF).
  await page.waitForTimeout(300);

  const m = await page.evaluate(() => {
    const get = (sel: string) => {
      const el = document.querySelector(sel) as HTMLElement | null;
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return { x: r.x, y: r.y, w: r.width, h: r.height };
    };
    // The active tab's wrapper — TerminalPanelMulti renders multiple
    // `<div data-testid="terminal-panel">` (one per tab); the visible
    // active one is the one without the HTML `hidden` attribute.
    const allPanels = Array.from(
      document.querySelectorAll('[data-testid="terminal-panel"]'),
    );
    const activePanel = allPanels.find(
      (p) => !(p as HTMLElement).hasAttribute("hidden"),
    );
    return {
      viewport: { w: window.innerWidth, h: window.innerHeight },
      topbar: get(".app-topbar"),
      body: get(".app-body"),
      paneTerminal: get(".pane-terminal"),
      tabStrip: get(".tab-strip"),
      terminalPanel: activePanel
        ? {
            x: activePanel.getBoundingClientRect().x,
            y: activePanel.getBoundingClientRect().y,
            w: activePanel.getBoundingClientRect().width,
            h: activePanel.getBoundingClientRect().height,
          }
        : null,
      terminalPane: get(".terminal-pane"),
      terminalBody: get(".terminal-body"),
    };
  });

  expect(m.topbar).not.toBeNull();
  expect(m.body).not.toBeNull();
  expect(m.paneTerminal).not.toBeNull();
  expect(m.terminalPanel).not.toBeNull();
  expect(m.terminalPane).not.toBeNull();
  expect(m.terminalBody).not.toBeNull();

  // The available height inside the terminal pane = body height − tabStrip
  // (TabStrip is 32px nominal, but we measure it directly to allow for any future change).
  const availableH = m.body!.h - (m.tabStrip?.h ?? 32);

  // .terminal-panel (rendered by TerminalPanelMulti) must fill the available
  // space, not collapse. Pre-fix this is the broken layer.
  expect(m.terminalPanel!.h).toBeGreaterThan(availableH * 0.85);
  // .terminal-pane (rendered by <Terminal>) must also fill — its
  // `height: 100%` declaration only resolves when its parent has definite height.
  expect(m.terminalPane!.h).toBeGreaterThan(availableH * 0.85);
  // .terminal-body must also fill — its `flex: 1` only grows when
  // .terminal-pane has definite height.
  expect(m.terminalBody!.h).toBeGreaterThan(availableH * 0.85);
  });

  /**
   * Round-93 follow-up: verify the user's focus flow works in split mode.
   *
   * The user reported that after round-93, clicking in the shell pane no
   * longer focused the IME overlay, which broke the focus shortcut
   * (⌘⇧F / the app-menu 聚焦 item routes to terminal-focused only when
   * lastActivePane === "terminal", which is set by
   * Terminal.tsx::writeToPty — i.e. on
   * actual typing into the shell). This test replays the click chain
   * in Chromium so we can prove or disprove the regression from CI.
   *
   * Pre-condition: default `split` mode, lastActivePane initialized to
   * "chat" (matches fresh install + initial store state).
   */
  test("focus: clicking shell overlay keeps overlay as document.activeElement (round-93 follow-up)", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page);

    // Click into the active terminal overlay — should focus it
    // (Terminal.tsx onMouseDown handler calls overlay.focus()).
    const visibleOverlay = page
      .locator(".terminal-overlay:visible")
      .first();
    await visibleOverlay.click();

    // Wait one frame for focusin propagation + xterm focus-steal rebalance.
    await page.waitForTimeout(100);

    const focusState = await page.evaluate(() => {
      const allOverlays = Array.from(
        document.querySelectorAll(".terminal-overlay"),
      ) as HTMLElement[];
      const visibleOverlays = allOverlays.filter(
        (o) => !o.hasAttribute("hidden") && o.offsetParent !== null,
      );
      const overlayMatches =
        document.activeElement === visibleOverlays[0];
      return {
        activeTag: document.activeElement?.tagName ?? null,
        activeClass:
          document.activeElement?.className ?? null,
        activeTestid:
          document.activeElement?.getAttribute("data-testid") ?? null,
        overlayCount: allOverlays.length,
        visibleOverlayCount: visibleOverlays.length,
        overlayMatches,
      };
    });

    // The IME overlay is the user-facing "shell focus" — clicks must
    // land here. If xterm steals focus and the refocus handler doesn't
    // grab it back, this fails.
    expect(focusState.activeTestid).toBe("terminal-overlay");
    expect(focusState.overlayMatches).toBe(true);
  });

  /**
   * Round-94 (2026-07-09): user flow regression — clicking the shell
   * without typing must update lastActivePane to "terminal", so the
   * next ⌘⇧F / app-menu 聚焦 routes to terminal-focused (not
   * chat-focused).
   *
   * Pre-fix: setLastActivePane("terminal") was only called from
   * writeToPty in Terminal.tsx, so a click-then-focus flow
   * saw a stale lastActivePane="chat" and always went to
   * chat-focused. User report (round-93 follow-up): "点 shell → 聚焦
   * → 永远只进 chat-focused".
   *
   * Fix evolution (NOT a single fix — three rounds):
   *   - round-94: Terminal.tsx focusin handler called setLastActivePane
   *     in 4 branches. Worked for the user-reported case.
   *   - round-96: REVERTED that — too broad. Programmatic focusin
   *     (xterm init, shellAlive reconnect, tab sessionId mount, body
   *     focus after modal close) was ALSO firing setLastActivePane,
   *     silently flipping chat routing when the user clicked the
   *     topbar background.
   *   - round-96 (cont'd): the correct fix is the mousedown site only
   *     — Terminal.tsx terminal-body.onMouseDown (and overlay.onMouseDown
   *     via bubbling from terminal-body) both call setLastActivePane.
   *     focusin branches own focus stealing, NOT routing.
   *   - round-97 (this lock's strengthening): the test below does a
   *     REAL mousedown click on the terminal overlay (the
   *     `.terminal-overlay:visible` click below), which exercises the
   *     mousedown-site fix path end-to-end. The early
   *     version of this test asserted focusin handler behavior
   *     implicitly; the round-97 strengthening explicitly verifies
   *     the mousedown-site contract.
   *
   * Lock-in: pre-fix this sequence routes to chat-focused; post-fix
   * it routes to terminal-focused.
   */
  test("focus: shell click → ⌘⇧F routes to terminal-focused (round-94)", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page);

    // Pre-condition: default lastActivePane is "chat" (matches fresh
    // install). If the user reloads mid-test, this resets.
    await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { setLastActivePane: (p: "chat" | "terminal") => void } }
        | undefined;
      store?.getState().setLastActivePane("chat");
    });

    // Click in the shell — mousedown handler (Terminal.tsx
    // terminal-body.onMouseDown, reached by bubbling from
    // overlay.onMouseDown) is what updates lastActivePane to
    // "terminal". This is the round-96 mousedown-site fix path,
    // NOT the focusin handler. (`focusin` does fire as a side-
    // effect of the click, but it does NOT update
    // lastActivePane — see Terminal.tsx:1525-1533 + the
    // round-96-onwards refocus branches 2/3/4.)
    await page.locator(".terminal-overlay:visible").first().click();
    await page.waitForTimeout(100);

    const lastActiveAfterClick = await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { lastActivePane: string } }
        | undefined;
      return store?.getState().lastActivePane;
    });
    expect(lastActiveAfterClick).toBe("terminal");

    // Now press ⌘⇧F — must route to terminal-focused, not chat-focused.
    await page.keyboard.press(appChord("KeyF", { shift: true }));
    await page.waitForTimeout(200);

    const finalViewMode = await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { viewMode: string } }
        | undefined;
      return store?.getState().viewMode;
    });
    expect(finalViewMode).toBe("terminal-focused");

    // Chat stays mounted but is hidden.
    await expect(page.locator(".pane-chat")).toBeHidden();
    await expect(page.locator(".pane-terminal")).toBeVisible();
  });

  /**
   * Round-96 (2026-07-09): Regression introduced by round-94's
   * `setLastActivePane("terminal")` in the focusin handler's DEFAULT
   * branch (Terminal.tsx:1611).
   *
   * The round-94 fix added `setLastActivePane("terminal")` to 4 branches
   * of the focusin handler. Branches 1-3 (overlay-already-focused /
   * xterm-helper-textarea steal / other-tab-overlay steal) correctly
   * fire only when shell-area focus is the user's target. Branch 4
   * (default, "rebuild focus after a blur lands on body / topbar /
   * non-input element") fires whenever focusin lands on a non-input
   * element — INCLUDING when the user clicks the topbar background or
   * after closing the Settings modal (focusin lands on body).
   *
   * The bug: split mode + lastActivePane="chat" (from a recent click
   * on the chat composer) → user clicks ANY non-input area (topbar
   * background, chat-pane background, anywhere outside form elements
   * or panel containers) → Terminal.tsx focusin default branch fires
   * → `setLastActivePane("terminal")` flips the routing state without
   * any user intent to interact with the shell. Next ⌘⇧F / app-menu
   * 聚焦 routes to terminal-focused even though the user wanted to
   * stay in split / chat.
   *
   * Lock: click the topbar background (a non-input element outside
   * all panel containers) while lastActivePane="chat" → assertion is
   * `lastActivePane === "chat"` (NOT flipped). The original
   * round-94 test was scoped to "user clicks the shell overlay", which
   * the buggy code passes by coincidence (branch 1 fires), leaving
   * this regression uncovered.
   *
   * Pre-fix: this test FAILS — focusin default branch flips
   * lastActivePane to "terminal".
   * Post-fix: this test PASSES — branch 4 only fires setLastActivePane
   * when the focus event was a user-initiated shell interaction (or
   * is removed entirely; see Terminal.tsx round-96 patch).
   */
  test("focus: non-shell click does NOT flip lastActivePane to terminal (round-96 regression lock)", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForBoot(page);

    // Set lastActivePane = "chat" (simulates "user just clicked chat"
    // — the case the test should hold true for).
    await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { setLastActivePane: (p: "chat" | "terminal") => void } }
        | undefined;
      store?.getState().setLastActivePane("chat");
    });

    // Click an empty area of the topbar — non-input, outside all
    // panel containers — focusin lands on body. This is the
    // non-user-action case the bug exploits.
    //
    // Note: topbar is a flex row of buttons; clicking the actual
    // buttons triggers BUTTON-skip in the handler (no flip). To
    // exercise the bug we need to click the topbar's BLANK area
    // between elements. .app-topbar has gap=12px so there's a
    // ~12px-wide invisible target. As a more reliable target,
    // we click the chat-pane background area instead — it's a
    // non-input element in `.chat` (panel container class).
    // That itself should trip the panel-container skip branch.
    // So instead we click the body itself by focusing via JS,
    // simulating what happens when the topbar background or any
    // non-input element gets focus:
    await page.evaluate(() => {
      // Blur whatever was focused (chat composer or terminal overlay)
      // and refocus body. This simulates focus moving to a
      // non-form-element area (topbar background, chat-pane bg,
      // post-Settings-modal close, etc.).
      (document.activeElement as HTMLElement | null)?.blur();
      document.body.tabIndex = -1;
      document.body.focus();
    });
    await page.waitForTimeout(100);

    let lastActive = await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { lastActivePane: string } }
        | undefined;
      return store?.getState().lastActivePane;
    });
    expect(lastActive).toBe("chat");

    // Round-97 strengthening: real user-action mousedown on the
    // topbar (NOT a button, NOT the chat pane background, NOT a
    // synthetic `body.focus()`). The topbar is a flex row with
    // gap=12px; clicking the empty gap area between the title and
    // the first button hits the topbar's background element, which
    // bubbles to body but never reaches the terminal overlay. This
    // exercises the real DOM path a user would trigger: real
    // mousedown event → focus reset → focusin on body. A
    // regression that adds setLastActivePane to a body-level OR
    // topbar-level mousedown handler would silently break the
    // invariant — body.focus() didn't catch it (no real mousedown
    // was fired), but this real click does.
    //
    // Find a click point on the topbar that's not on any button:
    // the very left edge (before the "kaya" title). The title is
    // a 13px-font span starting at padding-left=12px; clicking at
    // clientX=2 lands inside the topbar but before the title.
    const tbBox = await page.evaluate(() => {
      const tb = document.querySelector(".app-topbar") as HTMLElement | null;
      if (!tb) return null;
      const r = tb.getBoundingClientRect();
      return { x: r.x, y: r.y + r.height / 2 };
    });
    expect(tbBox).not.toBeNull();
    await page.mouse.click(tbBox!.x + 2, tbBox!.y);
    await page.waitForTimeout(100);

    lastActive = await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { lastActivePane: string } }
        | undefined;
      return store?.getState().lastActivePane;
    });
    // The real mousedown test — lastActivePane should still be
    // 'chat' even after a real topbar-background click. This
    // covers the failure mode where a body-level mousedown
    // handler ran setLastActivePane('terminal') (which would
    // have slipped past the synthetic-body.focus() lock above).
    expect(lastActive).toBe("chat");
  });
});


/**
 * 2026-09-20 Chat rail(用户拍板 A,同日拍板 D 改位置):20px 把手贴在
 * Chat 面板右缘(splitter 左侧;terminal-focused 下落在 docked
 * AgentsSidebar 与 terminal 左缘之间)—— split 下 ‹ 收起 Chat(=
 * terminal-focused,与顶栏三态 / ⌘⇧F 同一 viewMode 状态机),terminal-focused
 * 下 › 展开回 split。给 terminal-focused 补可发现的进出入口(此前只有
 * 4px 隐形 drag-strip)。
 */
test("Chat rail:‹ 收起 Chat 进 terminal-focused,› 展开回 split", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  const rail = page.getByTestId("chat-rail");
  await expect(rail).toBeVisible();
  await expect(rail).toHaveText("‹");
  await expect(page.locator(".pane-chat")).toBeVisible();
  const readMode = () =>
    page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as
        | { getState: () => { viewMode: string } }
        | undefined;
      return store?.getState().viewMode;
    });

  // ‹ 收起 → terminal-focused:Chat 面板隐藏但保留,rail 变 ›。
  await rail.click();
  await expect(page.locator(".pane-chat")).toBeHidden();
  await expect(rail).toHaveText("›");
  expect(await readMode()).toBe("terminal-focused");

  // › 展开 → 回 split,Chat 恢复。
  await rail.click();
  await expect(page.locator(".pane-chat")).toBeVisible();
  await expect(rail).toHaveText("‹");
  expect(await readMode()).toBe("split");
});
