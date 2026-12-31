import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

// i18next is mocked globally in src/test/setup.ts (round-90) so
// confirmCloseTab can call `i18n.t(...)` and get a real zh-CN-resolved
// string in jsdom.
// The custom in-app confirm modal (round-90c) is driven via the
// confirmDialog singleton — tests inspect / resolve it directly
// instead of mocking a separate dialog API.

import type { TerminalPane, TerminalTab } from "../store";
import { confirmClosePane, confirmCloseTab } from "../tabCloseConfirm";
import {
  getCurrentConfirm,
  resolveConfirm,
  __resetConfirmDialogForTests,
} from "../confirmDialog";

/**
 * v31: title/hasForeground 下沉到 pane。overrides 里的 pane 字段
 * (title/hasForeground/...) 落到唯一 pane 上,`id` 落到 tab 上;
 * 单 pane tab 下 confirmCloseTab 等价于确认这个唯一 pane(多 pane
 * 的 ANY-pane hasForeground 语义见 splitTab 用例)。
 */
function tab(
  overrides: { id?: string } & Partial<TerminalPane> = {},
): TerminalTab {
  const { id = "tab-1", ...paneOver } = overrides;
  const paneId = "pane-1";
  return {
    id,
    layout: { kind: "leaf", paneId },
    panes: {
      [paneId]: {
        id: paneId,
        sessionId: "sess-1",
        title: "build",
        cwd: "/tmp",
        hasForeground: false,
        status: "alive",
        createdAt: 0,
        ...paneOver,
      },
    },
    activePaneId: paneId,
    createdAt: 0,
  };
}

/** v31 split tab:两个 pane,active 是 pane-a。 */
function splitTab(over: {
  activeHasForeground?: boolean;
  otherHasForeground?: boolean;
}): TerminalTab {
  const mk = (id: string, title: string, hasForeground: boolean) => ({
    id,
    sessionId: `sess-${id}`,
    title,
    cwd: "/tmp",
    hasForeground,
    status: "alive" as const,
    createdAt: 0,
  });
  return {
    id: "tab-split",
    layout: {
      kind: "split",
      id: "split-1",
      dir: "row",
      ratio: 0.5,
      first: { kind: "leaf", paneId: "pane-a" },
      second: { kind: "leaf", paneId: "pane-b" },
    },
    panes: {
      "pane-a": mk("pane-a", "shell-a", over.activeHasForeground ?? false),
      "pane-b": mk("pane-b", "vim-b", over.otherHasForeground ?? false),
    },
    activePaneId: "pane-a",
    createdAt: 0,
  };
}

describe("confirmCloseTab", () => {
  beforeEach(() => {
    __resetConfirmDialogForTests();
  });

  afterEach(() => {
    __resetConfirmDialogForTests();
  });

  it("returns true when user accepts (idle tab)", async () => {
    const promise = confirmCloseTab(
      tab({ hasForeground: false, title: "shell" }),
    );
    // The modal must be open with our title + position.
    const state = getCurrentConfirm();
    expect(state).not.toBeNull();
    expect(state?.position).toBe("shell-pane-center");
    expect(state?.title).toBe("shell");
    // Simulate user clicking OK.
    resolveConfirm(true);
    expect(await promise).toBe(true);
  });

  it("returns false when user cancels (idle tab)", async () => {
    const promise = confirmCloseTab(
      tab({ hasForeground: false, title: "shell" }),
    );
    resolveConfirm(false);
    expect(await promise).toBe(false);
  });

  it("interpolates tab.title into the prompt message", async () => {
    const promise = confirmCloseTab(tab({ title: "npm-install" }));
    const state = getCurrentConfirm();
    expect(state?.message).toContain("npm-install");
    resolveConfirm(true);
    await promise;
  });

  it("uses the foreground-process wording when hasForeground=true", async () => {
    const promise = confirmCloseTab(tab({ hasForeground: true, title: "vim" }));
    const state = getCurrentConfirm();
    // Default test locale is zh-CN — foreground path includes "正在运行的进程".
    expect(state?.message).toContain("正在运行的进程");
    resolveConfirm(true);
    await promise;
  });

  it("uses the idle wording when hasForeground=false (no foreground marker)", async () => {
    const promise = confirmCloseTab(tab({ hasForeground: false, title: "shell" }));
    const state = getCurrentConfirm();
    expect(state?.message).not.toContain("正在运行的进程");
    resolveConfirm(true);
    await promise;
  });

  it("split tab: non-active pane hasForeground=true → foreground wording (whole-tab close kills all panes)", async () => {
    // round-2 review fix: TabStrip × → closeTab kills ALL panes, so the
    // warning must trigger when ANY pane runs a foreground process —
    // e.g. vim in pane B while idle pane A is active.
    const promise = confirmCloseTab(
      splitTab({ activeHasForeground: false, otherHasForeground: true }),
    );
    const state = getCurrentConfirm();
    expect(state?.message).toContain("正在运行的进程");
    // Title 仍取 active pane(TabStrip 显示的就是它)。
    expect(state?.title).toBe("shell-a");
    resolveConfirm(true);
    await promise;
  });

  it("split tab: no pane hasForeground → idle wording", async () => {
    const promise = confirmCloseTab(
      splitTab({ activeHasForeground: false, otherHasForeground: false }),
    );
    const state = getCurrentConfirm();
    expect(state?.message).not.toContain("正在运行的进程");
    resolveConfirm(true);
    await promise;
  });

  it("uses shell-pane-center position (not app-center)", async () => {
    const promise = confirmCloseTab(tab({ title: "shell" }));
    expect(getCurrentConfirm()?.position).toBe("shell-pane-center");
    resolveConfirm(true);
    await promise;
  });

  it("cancelling (resolveConfirm(false)) does NOT call closeTab — verified by caller's .then guard", async () => {
    // Documented caller pattern:
    //   void confirmCloseTab(tab).then((ok) => { if (ok) void closeTab(id); });
    // Cancel resolves false → closeTab not called. Locks the round-90c
    // user-reported bug fix: 'clicking cancel still closed the tab'.
    const closeTab = vi.fn<(id: string) => void>();
    const t = tab({ title: "shell" });
    void confirmCloseTab(t).then((ok) => {
      if (ok) closeTab(t.id);
    });
    resolveConfirm(false);
    // microtask tick to let .then run
    await Promise.resolve();
    await Promise.resolve();
    expect(closeTab).not.toHaveBeenCalled();
  });

  it("accepting (resolveConfirm(true)) DOES call closeTab", async () => {
    const closeTab = vi.fn<(id: string) => void>();
    const t = tab({ id: "shell", title: "shell" });
    void confirmCloseTab(t).then((ok) => {
      if (ok) closeTab(t.id);
    });
    resolveConfirm(true);
    await Promise.resolve();
    await Promise.resolve();
    expect(closeTab).toHaveBeenCalledWith("shell");
  });

  it("JSON catalog uses {{title}} (double brace) — i18next default placeholder syntax", () => {
    // Round-90 regression: the JSON used to have `{title}` (single brace),
    // which i18next does NOT substitute by default → dialog showed literal
    // "{title}" to the user. Lock the source-of-truth shape here so a
    // future copy-paste from i18next docs (which uses {{name}}) doesn't
    // accidentally re-introduce the single-brace form.
    const { readFileSync } = require("node:fs") as typeof import("node:fs");
    const { resolve } = require("node:path") as typeof import("node:path");
    for (const locale of ["zh-CN", "en"]) {
      const cat = JSON.parse(
        readFileSync(
          resolve(__dirname, `../../../public/locales/${locale}/common.json`),
          "utf8",
        ),
      ) as { tabs: { confirmClose: string; confirmCloseWithProcess: string; confirmClosePane: string; confirmClosePaneWithProcess: string } };
      expect(cat.tabs.confirmClose).toContain("{{title}}");
      expect(cat.tabs.confirmCloseWithProcess).toContain("{{title}}");
      expect(cat.tabs.confirmClose).not.toMatch(/[^{]\{title\}/);
      expect(cat.tabs.confirmCloseWithProcess).not.toMatch(/[^{]\{title\}/);
      // 2026-09-18(E03):pane 级文案(多 pane 的 ⌘W/EOF 路径)同契约。
      expect(cat.tabs.confirmClosePane).toContain("{{title}}");
      expect(cat.tabs.confirmClosePaneWithProcess).toContain("{{title}}");
      expect(cat.tabs.confirmClosePane).not.toMatch(/[^{]\{title\}/);
      expect(cat.tabs.confirmClosePaneWithProcess).not.toMatch(/[^{]\{title\}/);
    }
  });

  it("customTitle 存在时确认文案用自定义名(与 TabStrip 显示一致)", async () => {
    // 终审 I-2:tab 重命名后 TabStrip 显示 customTitle,× 关闭整 tab
    // 的确认弹窗也必须显示同一个名字(v40 前用 pane.title,显示旧名)。
    const t = { ...tab({ title: "npm-install" }), customTitle: "构建机" };
    const promise = confirmCloseTab(t);
    const state = getCurrentConfirm();
    expect(state?.title).toBe("构建机");
    expect(state?.message).toContain("构建机");
    expect(state?.message).not.toContain("npm-install");
    resolveConfirm(true);
    await promise;
  });

  it("falls back to the neutral shell title when activePaneId is stale (corrupt state)", async () => {
    // v40 起标题统一走 tabEffectiveTitle(与 TabStrip 同源):
    // activePaneId 悬空时 getActivePane 返回 undefined,标题回落中性
    // "shell"(TabStrip 此刻显示的也是它)——不再是旧的第一 pane 兜底。
    const t: TerminalTab = {
      id: "tab-stale",
      layout: { kind: "leaf", paneId: "pane-1" },
      panes: {
        "pane-1": {
          id: "pane-1",
          sessionId: "sess-1",
          title: "first-pane",
          cwd: "/tmp",
          hasForeground: false,
          status: "alive",
          createdAt: 0,
        },
      },
      activePaneId: "missing-pane",
      createdAt: 0,
    };
    const promise = confirmCloseTab(t);
    const state = getCurrentConfirm();
    expect(state?.title).toBe("shell");
    resolveConfirm(true);
    await promise;
  });

  it("uses the neutral shell fallback when the tab has no panes at all", async () => {
    // Both getActivePane AND Object.values(tab.panes)[0] are nullish —
    // confirm must not throw, and must fall back to a neutral "shell"
    // placeholder title (round-2 review: confirm 绝不能因 store 形状异常
    // 而跳过).
    const t: TerminalTab = {
      id: "tab-empty",
      layout: { kind: "leaf", paneId: "missing" },
      panes: {},
      activePaneId: "missing",
      createdAt: 0,
    };
    const promise = confirmCloseTab(t);
    const state = getCurrentConfirm();
    expect(state).not.toBeNull();
    expect(state?.title).toBe("shell");
    // Empty panes → no foreground process → idle wording (not the
    // foreground "正在运行的进程" marker).
    expect(state?.message).not.toContain("正在运行的进程");
    resolveConfirm(true);
    await promise;
  });
});

describe("confirmClosePane(R4-J1:标题取 tabEffectiveTitle,与 TabStrip 一致)", () => {
  beforeEach(() => {
    __resetConfirmDialogForTests();
  });

  afterEach(() => {
    __resetConfirmDialogForTests();
  });

  it("有 customTitle 时 ⌘W/EOF 路径确认文案用 customTitle(不再用 pane 的 OSC 标题)", async () => {
    // 单 pane tab 经 ⌘W 关闭时 tree-empty 分支移除整 tab,弹窗文案是
    // 「关闭 Tab "{{title}}"」——此前显示 pane.title(如 "zsh"),与
    // TabStrip × 路径(customTitle)名字不一致。
    const t = { ...tab({ title: "zsh" }), customTitle: "构建机" };
    const pane = t.panes["pane-1"]!;
    const promise = confirmClosePane(t, pane);
    const state = getCurrentConfirm();
    expect(state?.title).toBe("构建机");
    expect(state?.message).toContain("构建机");
    expect(state?.message).not.toContain("zsh");
    resolveConfirm(true);
    expect(await promise).toBe(true);
  });

  it("无 customTitle 时回落 active pane 标题;hasForeground 仍按 pane 粒度", async () => {
    const t = tab({ title: "npm-install", hasForeground: true });
    const pane = t.panes["pane-1"]!;
    const promise = confirmClosePane(t, pane);
    const state = getCurrentConfirm();
    expect(state?.title).toBe("npm-install");
    // pane 级措辞:该 pane 有前台进程 → foreground 文案
    expect(state?.message).toContain("正在运行的进程");
    resolveConfirm(false);
    expect(await promise).toBe(false);
  });

  it("split tab(E03):多 pane 时 ⌘W 弹窗是窗格级文案,标题取被关 pane 自己的标题", async () => {
    // ⌘W/EOF 关的是当前窗格而非整 tab:此前复用 tab 级文案「关闭 Tab
    // "shell-a"」,确认后实际只关一格,文案与行为错位(E03)。多 pane 时
    // 改用窗格级文案,明示其它窗格保留;标题取被关 pane 的标题(用户据此
    // 对号入座)。
    const t = splitTab({ activeHasForeground: false, otherHasForeground: true });
    const promise = confirmClosePane(t, t.panes["pane-b"]!);
    const state = getCurrentConfirm();
    expect(state?.title).toBe("vim-b");
    expect(state?.message).toContain("窗格");
    expect(state?.message).toContain("vim-b");
    expect(state?.message).toContain("其他窗格");
    expect(state?.message).not.toContain("关闭 Tab");
    // hasForeground 仍按被关 pane 粒度(vim-b 在跑 → 前台进程警告保留)
    expect(state?.message).toContain("正在运行的进程");
    resolveConfirm(true);
    await promise;
  });

  it("split tab(E03):多 pane 且无前台进程 → 窗格级 idle 文案", async () => {
    const t = splitTab({});
    const promise = confirmClosePane(t, t.panes["pane-a"]!);
    const state = getCurrentConfirm();
    expect(state?.title).toBe("shell-a");
    expect(state?.message).toContain("关闭窗格");
    expect(state?.message).toContain("其他窗格");
    expect(state?.message).not.toContain("正在运行的进程");
    expect(state?.message).not.toContain("关闭 Tab");
    resolveConfirm(false);
    expect(await promise).toBe(false);
  });
});

// Helper: track closeTab calls without importing vi in this scope.