// Multi-tab terminal E2E (v22 / round-75+).
//
// Verifies user-facing tab strip behavior + the App.tsx window-level
// hotkey dispatcher (⌘T / ⌘W / ⌘1-9 / ⌘0 / ⌘⇧[ / ⌘⇧] / ⌘2 layout /
// modifier / focus guards). Mirrors App.hotkeys.test.tsx (vitest unit)
// so e2e and unit both lock the same user-facing contract.
//
// Coverage map (this file vs App.hotkeys.test.tsx):
//   ✅ ⌘T basic / +shift / +alt                — 3 cases
//   ✅ ⌘W basic / +shift / +alt / no-tabs      — 4 cases
//   ✅ ⌘1 / ⌘3 / ⌘2 layout / ⌘N+1 / +shift     — 5 cases
//   ✅ ⌘0 basic / no-tabs                       — 2 cases
//   ✅ ⌘⇧[ / ⌘⇧] wrap                          — 6 cases
//   ✅ no modifier / ctrl-only / ⌘Z no-mapping  — 3 cases
//   ✅ app hotkeys work with composer focus    — 2 cases (round-79)
//   ✅ app hotkeys work with terminal overlay focus — 3 cases (round-79)
//   ✅ layout hotkey ⌘2 skipped with composer focus — 1 case (round-79)
//   ✅ Tab strip rendering (no hotkey)          — 2 cases
//   ❌ BUG-A stale-closure ⌘3 / ⌘⇧] after ⌘T — internal dep-array
//      concern; stays in unit only (vitest with
//      useStore.setState() can simulate the bug directly).
//   ❌ "tabs persist across reload"              — out of scope:
//      seedStore re-runs on every navigation, so we can't observe
//      reload survival. Would need a separate harness.
// Total e2e hotkey scenarios: 31 (was 3 pre-refactor, was 25 pre-round-79).
// Coverage of unit-test user-facing hotkey scenarios: 31 / 29 = 100%
// (the 2 missing unit scenarios are the BUG-A stale-closure cases,
// which are implementation details that don't have a user-facing
// behavior to assert in e2e).
//
// Spec: docs/superpowers/specs/2026-07-06-multi-tab-terminal-design.md

import { test, expect, type Page, type Locator } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import {
  appChord,
  blurFocusedInputs,
  emptyOutTabs,
  getChatComposer,
  IS_WINDOWS_HOST,
  seedStore,
  setActiveTabByIndex,
} from "./helpers/hotkey";

// ── Seed shapes ───────────────────────────────────────────────────────
//
// Each describe block seeds a different tab count via seedStore().
// Default (1 tab) is set in the top-level beforeEach.

// Per-tab fields beyond {id,title,createdAt} are runtime-only and not
// part of the v22 partialize output, but App.tsx's boot effect reads
// `tab.cwd` directly (line 101) to pass to createShellSession — if
// it's undefined the boot falls back to shell.cwd which IS seeded, so
// the e2e shim path is happy either way. We include them here for
// production parity: a real user upgrade path could land in this
// state if a future change widens partialize to persist cwd.
const TAB_SHAPE = (id: string, title: string, createdAt: number) => ({
  id,
  title,
  createdAt,
  sessionId: "",
  cwd: "~/.kaya",
  hasForeground: false,
  status: "alive" as const,
});

const DEFAULT_SEED = {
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
    tabs: [TAB_SHAPE("tab_seed_1", "shell", 1)],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
};

const THREE_TABS_SEED = {
  ...DEFAULT_SEED,
  terminal: {
    tabs: [
      TAB_SHAPE("tab_a", "shell", 1),
      TAB_SHAPE("tab_b", "tab-b", 2),
      TAB_SHAPE("tab_c", "tab-c", 3),
    ],
    activeTabId: "tab_a",
  },
};

async function gotoAndBoot(page: Page) {
  await page.goto("/");
  // Wait for the chat composer — it always renders after App boots, so
  // it's a reliable universal "boot finished" signal regardless of
  // whether the tab strip is in tabs-present or empty state.
  await page.locator(".composer textarea").waitFor({ timeout: 15_000 });
}

// ── Default beforeEach ────────────────────────────────────────────────

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, DEFAULT_SEED);
});

// ── Tab strip rendering (no hotkey) ──────────────────────────────────

test("tab strip: shows seeded tab on boot", async ({ page }) => {
  await gotoAndBoot(page);
  const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
  await expect(tabStrip).toBeVisible();
  await expect(tabStrip.getByRole("tab")).toHaveCount(1);
});

test("tab strip: clicking a tab makes it active", async ({ page }) => {
  await gotoAndBoot(page);
  const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
  await page.getByTestId("tab-strip-new").click();
  await expect(tabStrip.getByRole("tab")).toHaveCount(2);
  const tabs = tabStrip.getByRole("tab");
  await tabs.nth(0).click();
  await expect(tabs.nth(0)).toHaveAttribute("aria-selected", "true");
  await expect(tabs.nth(1)).toHaveAttribute("aria-selected", "false");
});

// 2026-11-16 用户截图:顶栏目录原本只在 active pane 的 OSC 7 更新时变化,
// 切 tab 后仍显示上一个 tab 的目录。端到端补一条:鼠标与快捷键切换都让
// 顶栏 basename 跟随。
test("topbar project follows the active tab on click / hotkey", async ({ page }) => {
  await seedStore(page, {
    ...DEFAULT_SEED,
    shell: { shell: "/bin/zsh", cwd: "/Users/me/alpha" },
    terminal: {
      tabs: [
        { ...TAB_SHAPE("tab_alpha", "alpha", 1), cwd: "/Users/me/alpha" },
        { ...TAB_SHAPE("tab_beta", "beta", 2), cwd: "/Users/me/beta" },
      ],
      activeTabId: "tab_alpha",
    },
  });
  await gotoAndBoot(page);
  const project = page.locator(".app-project");
  const tabs = page.getByRole("tablist", { name: "终端标签页" }).getByRole("tab");
  await expect(project).toHaveText("alpha");

  await tabs.nth(1).click();
  await expect(tabs.nth(1)).toHaveAttribute("aria-selected", "true");
  await expect(project).toHaveText("beta");

  await blurFocusedInputs(page);
  await page.keyboard.press(appChord("Digit1"));
  await expect(tabs.nth(0)).toHaveAttribute("aria-selected", "true");
  await expect(project).toHaveText("alpha");
});

// 2026-11-16:split tab 内切 pane,顶栏目录同样跟随(active pane 的 cwd)。
test("topbar project follows the active pane inside a split tab", async ({ page }) => {
  await seedStore(
    page,
    {
      ...DEFAULT_SEED,
      shell: { shell: "/bin/zsh", cwd: "/Users/me/alpha" },
      terminal: {
        tabs: [
          {
            id: "tab_split",
            layout: {
              kind: "split",
              id: "sp1",
              dir: "row",
              ratio: 0.5,
              first: { kind: "leaf", paneId: "pane_a" },
              second: { kind: "leaf", paneId: "pane_b" },
            },
            panes: {
              pane_a: {
                id: "pane_a",
                title: "alpha",
                cwd: "/Users/me/alpha",
                status: "alive",
                createdAt: 1,
              },
              pane_b: {
                id: "pane_b",
                title: "beta",
                cwd: "/Users/me/beta",
                status: "alive",
                createdAt: 2,
              },
            },
            activePaneId: "pane_a",
            createdAt: 1,
          },
        ],
        activeTabId: "tab_split",
      },
    },
    65,
  );
  await gotoAndBoot(page);
  const project = page.locator(".app-project");
  const overlay = (id: string) =>
    page.locator(`textarea.terminal-overlay[data-pane-id="${id}"]`);
  await overlay("pane_b").waitFor({ timeout: 15_000 });
  await expect(project).toHaveText("alpha");

  await overlay("pane_b").click();
  await expect(project).toHaveText("beta");
  await overlay("pane_a").click();
  await expect(project).toHaveText("alpha");
});

// ── Tab close button visibility(2026-09-26 误触修复)─────────────────
// × 此前常驻可见:命中区(20×20px)远大于视觉字形(~9px)且无底色,窄
// tab 上右侧约 1/3 的点击面都是「关闭」—— 点 tab 切换时频繁误触弹关闭
// 确认框。修复:× 仅在 tab hover / active / focus-within(键盘焦点落进
// ×)时可见且可点,其余时刻 opacity 0 + pointer-events none —— 光藏视觉
// 不摘命中区等于没修,两者都要断言。

test.describe("tab close button: hover-reveal(2026-09-26)", () => {
  const closeComputed = (tab: Locator, prop: "opacity" | "pointerEvents") =>
    tab
      .locator("[data-tab-close]")
      .evaluate((el, p) => getComputedStyle(el)[p], prop);

  test("inactive tab: × hidden and unclickable until hover", async ({
    page,
  }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabs = page
      .getByRole("tablist", { name: "终端标签页" })
      .getByRole("tab");
    const inactive = tabs.nth(1); // tab_b,active 是 tab_a
    await expect(inactive).toHaveAttribute("aria-selected", "false");
    // 未 hover:不可见 + 命中区摘除
    expect(await closeComputed(inactive, "opacity")).toBe("0");
    expect(await closeComputed(inactive, "pointerEvents")).toBe("none");
    // hover:可见 + 恢复可点
    await inactive.hover();
    expect(await closeComputed(inactive, "opacity")).toBe("1");
    expect(await closeComputed(inactive, "pointerEvents")).toBe("auto");
    // 移开:重新隐藏
    await page.getByTestId("tab-strip-new").hover();
    expect(await closeComputed(inactive, "opacity")).toBe("0");
    expect(await closeComputed(inactive, "pointerEvents")).toBe("none");
  });

  test("active tab: × always visible without hover", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabs = page
      .getByRole("tablist", { name: "终端标签页" })
      .getByRole("tab");
    const active = tabs.nth(0); // tab_a
    await expect(active).toHaveAttribute("aria-selected", "true");
    expect(await closeComputed(active, "opacity")).toBe("1");
    expect(await closeComputed(active, "pointerEvents")).toBe("auto");
  });
});

// ── ⌘T — new tab ─────────────────────────────────────────────────────
// Windows 移植 Phase 3a(2026-08-24):app 热键 press 全部走
// helpers/hotkey.ts::appChord —— darwin 解析为 Meta+*(⌘ 系,与原
// ControlOrMeta 在 macOS 上的行为等价),win32 解析为 Control+Shift+*
// (Windows flavor 的 app chord;裸 Ctrl+* 刻意透传 PTY,不触发 app
// chord —— 这也是 e2e-windows 上 ControlOrMeta 全灭的原因,裸
// Control 在 Windows flavor 下过不了 appModifierPressed 主闸)。

test.describe("hotkey: ⌘T", () => {
  test("⌘T creates a new tab with cwd inherited from active", async ({
    page,
  }) => {
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("KeyT"));
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
    await expect(tabStrip.getByRole("tab").nth(1)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘T with shift held does NOT create a tab", async ({ page }) => {
    // macOS-only 负向契约:Windows chord 自带 Shift(Ctrl+Shift+T 就是
    // ⌘T 本身),「带 shift 不触发」在 Windows 上无从表达,跳过。
    test.skip(IS_WINDOWS_HOST, "Windows chord 自带 Shift,无此负向形态");
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press("ControlOrMeta+Shift+t");
    await expect(tabStrip.getByRole("tab")).toHaveCount(1);
  });

  test("⌘T with alt held does NOT create a tab", async ({ page }) => {
    // ⌘⌥T(darwin Meta+Alt+T:alt disqualify)/ Ctrl+Alt+T(win32:
    // 过不了 Ctrl+Shift 主闸)—— 两平台都是 no-op,保留 ControlOrMeta。
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press("ControlOrMeta+Alt+t");
    await expect(tabStrip.getByRole("tab")).toHaveCount(1);
  });
});

// ── ⌘W — close active tab ────────────────────────────────────────────

test.describe("hotkey: ⌘W", () => {
  test("⌘W closes the active tab", async ({ page }) => {
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await page.getByTestId("tab-strip-new").click();
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
    // Round-91: ⌘W only closes the active tab when focus is in the
    // terminal-overlay (shell). Click the overlay to put focus there.
    await page.locator(".terminal-overlay:visible").first().click();
    await expect(
      page.locator(".terminal-overlay:visible").first(),
    ).toBeFocused();
    await page.keyboard.press(appChord("KeyW"));
    // Round-90: ⌘W → confirmCloseTab dialog. Click OK to actually close.
    await page.getByTestId("confirm-dialog-ok").click();
    await expect(tabStrip.getByRole("tab")).toHaveCount(1);
  });

  test("⌘W with shift held does NOT close a tab", async ({ page }) => {
    // macOS-only(同 ⌘⇧T:Windows chord 自带 Shift,无此负向形态)。
    test.skip(IS_WINDOWS_HOST, "Windows chord 自带 Shift,无此负向形态");
    await gotoAndBoot(page);
    await page.getByTestId("tab-strip-new").click();
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press("ControlOrMeta+Shift+w");
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
  });

  test("⌘W with alt held does NOT close a tab", async ({ page }) => {
    await gotoAndBoot(page);
    await page.getByTestId("tab-strip-new").click();
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press("ControlOrMeta+Alt+w");
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
  });

  test("⌘W with no tabs is a safe no-op", async ({ page }) => {
    await gotoAndBoot(page);
    // v22 migration always creates ≥1 tab at boot, so we drive the
    // empty-tabs state via __zustandStore__.
    await emptyOutTabs(page);
    await expect(page.getByTestId("tab-strip-new-empty")).toBeVisible();
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("KeyW"));
    // No throw, still empty.
    await expect(page.getByTestId("tab-strip-new-empty")).toBeVisible();
  });
});

// ── ⌘1-⌘9 — select tab at index ─────────────────────────────────────

test.describe("hotkey: ⌘1-⌘9", () => {
  test("⌘1 with 3 tabs selects the FIRST tab", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Move active to tab[2] directly via the store — the click path
    // is racy under full-suite load (the React re-render that flips
    // aria-selected doesn't always land before the next keypress).
    // Direct store mutation is sync; the follow-up `toHaveAttribute`
    // retry covers the React render before the hotkey fires.
    await setActiveTabByIndex(page, 2);
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("Digit1"));
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘3 with 3 tabs selects the THIRD tab", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("Digit3"));
    await expect(tabStrip.getByRole("tab").nth(2)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘2 selects the SECOND tab (round-81: ⌘N all switch tabs)", async ({
    page,
  }) => {
    // round-81 reassigned ⌘2 from "terminal-focused layout" to "select
    // tab at index 1" so all ⌘1-⌘9 behave the same way (iTerm2 /
    // Chrome / VSCode convention). Layout switching is owned by the
    // topbar .workspace-views three-state group (plus ⌘⇧F) — ⌘2 no
    // longer touches viewMode.
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Move active to tab[0] first so ⌘2 has a meaningful target.
    await setActiveTabByIndex(page, 0);
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("Digit2"));
    // ⌘2 now selects tab[1] (the second tab), and tab[0] loses aria-selected.
    await expect(tabStrip.getByRole("tab").nth(1)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "false",
    );
    // Layout unchanged — ⌘2 no longer affects viewMode.
    await expect(page.locator(".pane-chat")).toBeVisible();
  });

  test("⌘N when N > tabs.length is a no-op (clamped)", async ({ page }) => {
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("Digit5")); // 1 tab only
    // Active tab unchanged.
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘N with shift held does NOT select a tab", async ({ page }) => {
    // macOS-only(同 ⌘⇧T:Windows chord 自带 Shift,无此负向形态)。
    test.skip(IS_WINDOWS_HOST, "Windows chord 自带 Shift,无此负向形态");
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press("ControlOrMeta+Shift+1");
    // Active stays at tab[0] from seed (⌘1 + shift → no-op).
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });
});

// ── ⌘0 — reset font size to default (round-98) ──────────────────────
// round-98: ⌘0 is repurposed from "select last tab" (round-77) to
// "reset terminal font size to FONT_SIZE_DEFAULT". The user
// explicitly approved the conflict with round-77's ⌘0 → last-tab
// binding because macOS-standard ⌘0 = reset zoom (Chrome / VSCode /
// iTerm2). Last-tab is reachable via ⌘⇧] (next with wrap).

test.describe("hotkey: ⌘0 (round-98 = reset font size)", () => {
  test("⌘0 with 3 tabs does NOT change active tab (round-98)", async ({ page }) => {
    // Pre-round-98 this test asserted the LAST tab becomes active.
    // Post-round-98, ⌘0 only touches fontSize — activeTabId is
    // untouched. Seed the store with 3 tabs and an active first
    // tab, then press ⌘0, then assert the FIRST tab is still
    // active (not the last).
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    // Sanity check: first tab is active before the hotkey.
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await page.keyboard.press(appChord("Digit0"));
    // After ⌘0: first tab is still active (last tab is NOT).
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(tabStrip.getByRole("tab").nth(2)).not.toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘0 with no tabs is a safe no-op (just resets font)", async ({ page }) => {
    await gotoAndBoot(page);
    await emptyOutTabs(page);
    await expect(page.getByTestId("tab-strip-new-empty")).toBeVisible();
    await blurFocusedInputs(page);
    // Must not throw on empty array index access.
    await page.keyboard.press(appChord("Digit0"));
    // No tabs → no active tab → no selection change.
    await expect(page.getByTestId("tab-strip-new-empty")).toBeVisible();
  });
});

// ── ⌘⇧[ / ⌘⇧] — cycle prev / next with wrap ─────────────────────────

test.describe("hotkey: ⌘⇧[ / ⌘⇧] cycle", () => {
  test("⌘⇧[ cycles to PREVIOUS tab", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Active is tab_a (idx 0) by default — set to tab_c (idx 2) so
    // prev has room. Direct store mutation (see setActiveTabByIndex
    // helper comment) — the click path is racy under full-suite load.
    await setActiveTabByIndex(page, 2);
    // Wait for the DOM to reflect tab_c as active — the helper updates
    // the store synchronously but React's render is async, and the
    // follow-up hotkey reads getState() which doesn't wait for React.
    // The intermediate `toHaveAttribute` retry absorbs the render gap.
    await expect(tabStrip.getByRole("tab").nth(2)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("BracketLeft", { shift: true }));
    await expect(tabStrip.getByRole("tab").nth(1)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘⇧[ at the FIRST tab wraps to the LAST tab", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Wait for boot effect to land activeTabId="tab_a" via both the DOM
    // (aria-selected) AND the store directly. Under full-suite load the
    // intermediate DOM-only wait sometimes passes while the store is
    // still mid-update from boot's setTerminalTabs.
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await page.waitForFunction(
      () => (window as unknown as { __zustandStore__: { getState: () => { terminal: { activeTabId: string } } } }).__zustandStore__.getState().terminal.activeTabId === "tab_a",
    );
    // Active is tab_a (idx 0); prev of 0 = (0-1+3) % 3 = 2.
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("BracketLeft", { shift: true }));
    await expect(tabStrip.getByRole("tab").nth(2)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘⇧] cycles to NEXT tab", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Wait for boot effect to land activeTabId="tab_a" (default).
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    // Active is tab_a (idx 0) by default.
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("BracketRight", { shift: true }));
    await expect(tabStrip.getByRole("tab").nth(1)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘⇧] at the LAST tab wraps to the FIRST tab", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Move to last (idx 2) via direct store mutation — see
    // setActiveTabByIndex helper comment for why this is more reliable
    // than click() under full-suite load.
    await setActiveTabByIndex(page, 2);
    await expect(tabStrip.getByRole("tab").nth(2)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await blurFocusedInputs(page);
    await page.keyboard.press(appChord("BracketRight", { shift: true }));
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘⇧[ with no tabs does not throw", async ({ page }) => {
    await gotoAndBoot(page);
    // Wait for boot effect to land before emptying tabs — emptyOutTabs
    // is racy against boot's setTerminalTabs otherwise.
    await expect(page.getByRole("tab").first()).toBeVisible();
    await emptyOutTabs(page);
    await expect(page.getByTestId("tab-strip-new-empty")).toBeVisible();
    await blurFocusedInputs(page);
    // Must not throw on empty array.
    await page.keyboard.press(appChord("BracketLeft", { shift: true }));
    await expect(page.getByTestId("tab-strip-new-empty")).toBeVisible();
  });

  test("⌘[ without shift does NOT cycle", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    // Bare Ctrl+[ is not a registered hotkey — should be a no-op.
    await page.keyboard.press("ControlOrMeta+[");
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });
});

// ── Modifier guards ──────────────────────────────────────────────────

test.describe("hotkey: modifier guards", () => {
  test("plain 't' with no modifier does NOT create a tab", async ({
    page,
  }) => {
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    await page.keyboard.press("t");
    await expect(tabStrip.getByRole("tab")).toHaveCount(1);
  });

  test("bare Ctrl/⌘+T 的平台契约:win32 透传不触发,darwin 建 tab", async ({
    page,
  }) => {
    // Windows 移植 Phase 3a:Windows flavor 的 app chord 是 Ctrl+Shift+*,
    // 裸 Ctrl+T 刻意透传 PTY(round-118 设计意图不变 —— readline
    // transpose / fzf 等需要 Ctrl+letter),不得触发 createTab;
    // macOS 上 ⌘T 仍是 app chord。本用例前身断的是 round-118 的
    // 「metaKey || ctrlKey 都触发」旧契约,Phase 3a 后 Windows 侧
    // 语义反转,按平台分支断言。
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await blurFocusedInputs(page);
    if (IS_WINDOWS_HOST) {
      await page.keyboard.press("Control+t");
      await expect(tabStrip.getByRole("tab")).toHaveCount(1);
    } else {
      await page.keyboard.press(appChord("KeyT"));
      await expect(tabStrip.getByRole("tab")).toHaveCount(2);
    }
  });

  test("⌘Z (no mapping) is a no-op", async ({ page }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Move to last first so any unexpected ⌘Z behavior would change visible state.
    await tabStrip.getByRole("tab").nth(2).click();
    await blurFocusedInputs(page);
    await page.keyboard.press("ControlOrMeta+z");
    // Active stays at tab[2]; tab count stays at 3.
    await expect(tabStrip.getByRole("tab").nth(2)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(tabStrip.getByRole("tab")).toHaveCount(3);
  });
});

// ── App-level hotkeys:work regardless of focus (macOS standard) ─────
//
// Round-79 (2026-07-07) regression: User reported ⌘T / ⌘W / ⌘0 / ⌘1-9
// "全部不生效". Root cause: App.tsx's hotkey handler had a form-element
// guard at the TOP — `if (target.tagName === "TEXTAREA") return;` —
// that fired whenever the terminal overlay or chat composer had focus
// (the user's normal state). Combined with the handler being registered
// in bubble phase (where it fires LAST), Cmd+T/W/0/1 never reached
// preventDefault, and the browser's default ran (in dev: opens new
// tab; in Tauri: no-op).
//
// Fix: App.tsx hotkey handler is now in capture phase + the form-field
// guard was REMOVED for registered app hotkeys. macOS standard behavior
// (iTerm2 / WezTerm / VSCode / Chrome): ⌘T/W/1/0/⇧[/⇧] are global app
// shortcuts, they fire regardless of which pane has focus. The chat
// composer's draft text is preserved because Cmd+T doesn't trigger a
// send — it just opens a new tab. Cmd+Z (no mapping) still falls
// through naturally to the textarea for native undo.
//
// These tests exercise the BUGGY scenario: focus the chat composer
// (TEXTAREA, target = TEXTAREA), press ⌘T/⌘W, expect new tab created
// / tab closed. Pre-fix: skipped (bug). Post-fix: works.

test.describe("hotkey: app-level hotkeys work regardless of focus", () => {
  test("⌘T creates a new tab even when chat composer (TEXTAREA) has focus", async ({
    page,
  }) => {
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    const composer = getChatComposer(page);
    await composer.click();
    await composer.fill("draft");
    // Active element is now the composer <textarea>. ⌘T must STILL
    // create a new tab — App.tsx capture handler must run before any
    // form-field guard short-circuits it.
    await page.keyboard.press(appChord("KeyT"));
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
    // Composer's draft text is preserved (Cmd+T doesn't submit/clear).
    await expect(composer).toHaveValue("draft");
  });

  test("⌘W in chat composer (TEXTAREA, focus NOT in shell) → app close confirm", async ({
    page,
  }) => {
    // Round-91: 用户在 chat composer(也是 TEXTAREA)写消息时按 ⌘W,
    // 不再走 close-tab 路径(旧 round-79 行为是错的,用户在 chat
    // 里也想 ⌘W 关 tab 是反直觉的),而是弹 app close confirm。
    // 等价于 macOS 标准 Close Window 行为。
    await gotoAndBoot(page);
    await page.getByTestId("tab-strip-new").click();
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
    const composer = getChatComposer(page);
    await composer.click();
    await composer.fill("draft");
    await page.keyboard.press(appChord("KeyW"));
    // App close confirm 弹出(不是 tab close confirm)。标题是 "kaya"。
    await expect(page.getByTestId("confirm-dialog")).toBeVisible();
    await expect(page.locator("#confirm-dialog-title")).toHaveText("kaya");
    // ⌘W 走 app close 路径,**没关 tab**。
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
    // Cancel 掉 dialog 让测试继续(不真的关 app)。
    await page.getByTestId("confirm-dialog-cancel").click();
    // Composer's draft text 保留(Cmd+W 不清输入)。
    await expect(composer).toHaveValue("draft");
  });

  test("⌘T creates a new tab when terminal overlay (TEXTAREA) has focus", async ({
    page,
  }) => {
    // The user's primary scenario from the 2026-07-07 bug report:
    // terminal overlay focused, ⌘T pressed, expected new tab. Pre-fix:
    // event reached App.tsx bubble handler, form guard returned early,
    // browser default ran. Post-fix: capture handler intercepts first.
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // Click the terminal body to focus the overlay.
    await page.locator(".terminal-overlay").click();
    // Confirm focus is on the overlay (the round-79 fix).
    await expect(page.locator(".terminal-overlay")).toBeFocused();
    await page.keyboard.press(appChord("KeyT"));
    await expect(tabStrip.getByRole("tab")).toHaveCount(2);
  });

  test("⌘1 selects the Nth tab when terminal overlay (TEXTAREA) has focus", async ({
    page,
  }) => {
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    // v22 mounts N terminals (one per tab) but only the active one is
    // visible. Filter to the visible overlay so we click the focused pane.
    await page.locator(".terminal-overlay:visible").first().click();
    await expect(page.locator(".terminal-overlay:visible").first()).toBeFocused();
    // Active is tab_a (idx 0) by seed. ⌘2 is layout (terminal-focused),
    // ⌘3 should select tab_c (idx 2).
    await page.keyboard.press(appChord("Digit3"));
    await expect(tabStrip.getByRole("tab").nth(2)).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  test("⌘0 does NOT change active tab when terminal overlay (TEXTAREA) has focus (round-98)", async ({
    page,
  }) => {
    // round-98: ⌘0 resets font size; it does NOT change activeTabId
    // even when focus is in the terminal overlay. The user explicitly
    // approved the conflict with the round-77 ⌘0 → last-tab binding.
    // Last-tab is reachable via ⌘⇧] (next with wrap).
    await seedStore(page, THREE_TABS_SEED);
    await gotoAndBoot(page);
    const tabStrip = page.getByRole("tablist", { name: "终端标签页" });
    await page.locator(".terminal-overlay:visible").first().click();
    await expect(page.locator(".terminal-overlay:visible").first()).toBeFocused();
    // Sanity: first tab is active.
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await page.keyboard.press(appChord("Digit0"));
    // After ⌘0: first tab still active (NOT the last).
    await expect(tabStrip.getByRole("tab").nth(0)).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(tabStrip.getByRole("tab").nth(2)).not.toHaveAttribute(
      "aria-selected",
      "true",
    );
  });
});

// ── Layout hotkeys (⌘2) still respect form-field focus ──────────────
//
// Round-79 follow-up: ⌘2 = "terminal-focused" viewMode. We DO want to
// skip this when the user is typing in the chat composer (it would
// visually collapse the chat pane mid-typing). Tab hotkeys (⌘T/W/1/0
// /⇧[/⇧]) work regardless of focus — they're global app shortcuts.
// Layout hotkeys are different — they're view-state changes, less
// "urgent" than tab actions.

test.describe("hotkey: layout hotkeys respect focus", () => {
  test("⌘2 (terminal-focused) is skipped when chat composer has focus", async ({
    page,
  }) => {
    await gotoAndBoot(page);
    const composer = getChatComposer(page);
    await composer.click();
    await composer.fill("draft");
    await page.keyboard.press(appChord("Digit2"));
    // ⌘2 is a layout hotkey — when the user is typing in chat, we
    // don't want to collapse the chat pane mid-input.
    await expect(page.locator(".pane-chat")).toBeVisible();
    await expect(composer).toHaveValue("draft");
  });
});

// ── v40: tab 双击重命名 ─────────────────────────────────────────────

test("tab 重命名:双击编辑提交 + 重名拒绝(2026-09-02)", async ({ page }) => {
  await gotoAndBoot(page);
  await page.getByTestId("tab-strip-new").click();
  const tabs = page.getByRole("tablist").getByRole("tab");
  await expect(tabs).toHaveCount(2);
  // 双击第二个 tab 的标题,改名
  await tabs.nth(1).locator(".tab-strip-tab-title").dblclick();
  const input = page.getByTestId("tab-rename-input");
  await input.fill("构建机");
  await input.press("Enter");
  await expect(tabs.nth(1).locator(".tab-strip-tab-title")).toHaveText("构建机");
  // 第一个 tab 改成重名 → toast + 留在编辑态
  await tabs.nth(0).locator(".tab-strip-tab-title").dblclick();
  const input0 = page.getByTestId("tab-rename-input");
  await input0.fill("构建机");
  await input0.press("Enter");
  await expect(page.getByText(/已存在名为/)).toBeVisible();
  await expect(page.getByTestId("tab-rename-input")).toBeVisible();
  // Escape 取消,原名不变
  await input0.press("Escape");
  // R2-G11:编辑态必须退出 —— 只断言标题没变的话,Escape handler 整个
  // 失效(停在编辑态)也能过。
  await expect(page.getByTestId("tab-rename-input")).toBeHidden();
  await expect(tabs.nth(0).locator(".tab-strip-tab-title")).not.toHaveText("构建机");
});