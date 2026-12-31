// E2E helpers for hotkey tests (v22 multi-tab terminal, round-75+).
//
// Windows 移植 Phase 3a(2026-08-24):app 级热键 chord 按平台映射,
// 见下方 appChord / appAltChord。spec 里凡是要触发「应用热键」的
// press 一律走这两个 helper,不再写 ControlOrMeta(后者按 Playwright
// runner 平台解析,win32 上是裸 Ctrl —— 而 Windows flavor 刻意把裸
// Ctrl 透传 PTY,不触发任何 app chord,e2e-windows 曾因此大面积红)。
//
// 注:round-79 已移除 App.tsx 热键 handler 的 INPUT/TEXTAREA form-field
// guard —— app 热键无论焦点在哪都生效。blurFocusedInputs 仍保留,
// 用于让 e.target 确定性落在 body 上(对齐真实用户「先点非输入区
// 再按全局热键」的场景),getChatComposer 用于反向聚焦 composer。

import type { Page } from "@playwright/test";

/** e2e runner 是否 Windows(与页面 flavor 一一对应,见 appChord)。 */
export const IS_WINDOWS_HOST = process.platform === "win32";

/**
 * 应用级热键的 Playwright chord,按 runner 平台映射:
 *   - darwin → `Meta+{key}`(⌘ 系;linux runner 的 UA 也被
 *     playwright.config.ts::HOST_UA 覆盖成 macOS,同样走这条);
 *   - win32  → `Control+Shift+{key}`(Windows flavor 的 app chord
 *     自带 Shift —— 裸 Ctrl+letter 刻意透传 PTY,见
 *     src/lib/platform.ts::appModifierPressed)。
 *
 * `key` 用 Playwright 物理键名,与 App.tsx 的判定对齐:
 *   - 字母:`KeyT` / `KeyW` / `KeyD`(Windows chord 带 Shift 时
 *     e.key 是大写,App.tsx 两个字面量都匹配);
 *   - 数字:`Digit{N}`(**必须**用 e.code 形态 —— Windows chord 自带
 *     Shift,US 布局下 Shift+数字的 e.key 是符号(!@#…),
 *     platform.ts::appHotkeyDigit 在 Windows 读 e.code;macOS 侧
 *     Digit{N} 同样合法,e.key 仍是数字);
 *   - 符号:`Equal` / `Minus` / `BracketLeft` / `BracketRight`
 *     (Windows 带 Shift 时 e.key 分别是 + _ { },App.tsx 的
 *     符号分支两个字面量都匹配)。
 *
 * `opts.shift`(⌘⇧ 变体,如 ⌘⇧[ / ⌘⇧]):darwin 额外拼 Shift;
 * win32 下 shift 已含在基础 chord 里,是 no-op(Ctrl+Shift+[ 直接
 * 命中 appHotkeyShiftVariant 恒 true 的分支)。
 */
export function appChord(key: string, opts?: { shift?: boolean }): string {
  if (IS_WINDOWS_HOST) return `Control+Shift+${key}`;
  return opts?.shift ? `Meta+Shift+${key}` : `Meta+${key}`;
}

/**
 * 「Alt 组合」应用热键(⌘⌥ 方向键 pane 导航 / TabStrip 重排):
 * darwin → `Meta+Alt+{key}`;win32 → `Control+Alt+{key}`
 * (platform.ts::appAltModifierPressed;Windows 侧与主 chord
 * Ctrl+Shift 不同,过不了 App.tsx 主闸,该分支在主闸之前判定)。
 */
export function appAltChord(key: string): string {
  return IS_WINDOWS_HOST ? `Control+Alt+${key}` : `Meta+Alt+${key}`;
}

/**
 * Blur any currently-focused INPUT / TEXTAREA / contentEditable so that
 * `e.target` on the next keydown is body (or another non-form element).
 *
 * Use immediately BEFORE pressing any tab hotkey in e2e:
 *   await blurFocusedInputs(page);
 *   await page.keyboard.press(appChord("KeyT"));
 *
 * Why this is necessary: pre-round-79 the App.tsx hotkey handler had a
 * form-element guard that swallowed ⌘T etc. when a textarea had focus.
 * Round-79 REMOVED that guard (app hotkeys now fire regardless of
 * focus), so blur is no longer strictly required — it remains as a
 * deterministic stand-in for the real-user flow ("click a non-input
 * area, then press the global hotkey") and keeps e.target stable for
 * branches that inspect it (e.g. the ⌘⌥ pane-nav tablist yield).
 */
export async function blurFocusedInputs(page: Page): Promise<void> {
  await page.evaluate(() => {
    const active = document.activeElement as HTMLElement | null;
    if (!active) return;
    const tag = active.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || active.isContentEditable) {
      active.blur();
    }
  });
}

/**
 * Return a Locator for the chat composer's textarea. Click it to focus
 * the composer (反向聚焦用 —— round-79 已移除 App.tsx 热键 handler 的
 * INPUT/TEXTAREA guard,app 热键无论焦点在哪都生效;本 helper 只用于
 * 把焦点确定性放回 composer,见文件头注释)。
 */
export function getChatComposer(page: Page) {
  return page.locator(".composer textarea");
}

/**
 * Seed localStorage with the persisted store shape. Call BEFORE page.goto
 * so the addInitScript runs before app boot reads from localStorage.
 *
 * `state` is the AppState object (see src/lib/store.ts); the helper
 * wraps it in `{ state, version }` and writes to the `kaya` key.
 * `version` defaults to 22 (legacy shape → exercises the v22→current
 * migration); pass the current persist version(见
 * src/lib/store.ts 的 `version:` 字段)to seed a current-shape
 * payload that rehydrates directly with no migration.
 *
 * Each call adds a fresh init script — Playwright runs them in order
 * on every navigation, so the LAST seedStore call's state wins on boot
 * AND on every subsequent reload. This is what makes per-test seed
 * overrides possible (see e.g. THREE_TABS_SEED in tabs.spec.ts).
 *
 * Note: this means "tabs persist across reload" cannot be tested with
 * this helper — the init script re-seeds on every navigation. That test
 * would need a separate harness that lets localStorage survive reloads
 * untouched (not implemented; out of scope for hotkey coverage).
 */
export async function seedStore(
  page: Page,
  state: Record<string, unknown>,
  version = 22,
): Promise<void> {
  await page.addInitScript(
    ({ s, v }) => {
      localStorage.setItem(
        "kaya",
        JSON.stringify({ state: s, version: v }),
      );
    },
    { s: state, v: version },
  );
}

/**
 * Drive the in-memory zustand store to `tabs: []` so the empty-state
 * TabStrip renders. Used by the no-tabs hotkey tests (⌘W / ⌘0 /
 * ⌘⇧[ with no tabs) — the v22 migration always creates at least one
 * tab at boot, so we can't seed this state via localStorage.
 *
 * Same functional-form spread as setActiveTabByIndex — see comment there
 * for why we can't pass `{ terminal: { tabs: [], activeTabId: "" } }`
 * directly (zustand's shallow merge would drop fields persist reads).
 */
export async function emptyOutTabs(page: Page): Promise<void> {
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | {
          getState: () => {
            terminal: { activeTabId: string; tabs: Array<{ id: string }> };
          };
          setState: (
            updater: (s: {
              terminal: { activeTabId: string; tabs: Array<{ id: string }> };
            }) => { terminal: { activeTabId: string; tabs: Array<{ id: string }> } },
          ) => void;
        }
      | undefined;
    if (!store) return;
    store.setState((s) => ({ terminal: { ...s.terminal, tabs: [], activeTabId: "" } }));
  });
}

/**
 * Set the active tab by index, bypassing the click → React → DOM path.
 * Used by hotkey e2e tests where the preceding `tab.click()` is racy
 * under full-suite load (the React re-render that flips aria-selected
 * doesn't always land before the next `page.keyboard.press`, and the
 * hotkey reads stale activeTabId via getState() — fail mode: ⌘N
 * selects the wrong tab). Direct store mutation is sync and the
 * follow-up `toHaveAttribute` retry covers the React render.
 *
 * Implementation note: setState uses the FUNCTIONAL form so we can
 * spread `s.terminal` and preserve `tabs[]`. Zustand does a shallow
 * merge — `setState({ terminal: { activeTabId } })` would REPLACE
 * terminal and drop tabs, which then crashes the persist middleware's
 * partialize when it tries `s.terminal.tabs.map(...)`.
 */
export async function setActiveTabByIndex(
  page: Page,
  index: number,
): Promise<void> {
  await page.evaluate((i) => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | {
          getState: () => {
            terminal: { tabs: Array<{ id: string }>; activeTabId: string };
          };
          setState: (
            updater: (s: {
              terminal: { tabs: Array<{ id: string }>; activeTabId: string };
            }) => { terminal: { tabs: Array<{ id: string }>; activeTabId: string } },
          ) => void;
        }
      | undefined;
    if (!store) return;
    const tab = store.getState().terminal.tabs[i];
    if (tab) {
      store.setState((s) => ({
        terminal: { ...s.terminal, activeTabId: tab.id },
      }));
    }
  }, index);
}