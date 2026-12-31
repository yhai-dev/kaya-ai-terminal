// Round-90 regression test: verify confirmCloseTab actually invokes the
// dialog in production by exercising the REAL i18next path (the regular
// test file uses a stubbed i18next — see setup.ts). The custom in-app
// modal (round-90c) is driven via the confirmDialog singleton so we can
// inspect what message / position would have been rendered.
//
// We un-mock i18next locally (vi.doUnmock + dynamic re-import) so we can
// call the helper against the actual i18next instance. The dialog
// singleton is still module-level; we call resolveConfirm() to dismiss
// after reading the captured state.
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const CATALOG_DIR = resolve(__dirname, "../../../public/locales");
type Catalog = Record<string, unknown>;
function loadCatalog(locale: string, namespace: string): Catalog {
  try {
    return JSON.parse(
      readFileSync(resolve(CATALOG_DIR, locale, `${namespace}.json`), "utf8"),
    ) as Catalog;
  } catch {
    return {};
  }
}

describe("confirmCloseTab — production path (REAL i18next)", () => {
  beforeEach(() => {
    vi.resetModules();
    vi.doUnmock("i18next");
  });

  afterEach(() => {
    vi.doMock("i18next", () => ({
      default: {
        t: () => "mocked",
        changeLanguage: () => Promise.resolve(),
        language: "zh-CN",
      },
    }));
    vi.resetModules();
  });

  it("i18next.t() returns a string after initI18n('zh-CN') + key resolves to catalog value", async () => {
    const i18n = await import("i18next");
    const { default: realI18n } = i18n;
    await realI18n.init({
      lng: "zh-CN",
      fallbackLng: "zh-CN",
      ns: ["common"],
      defaultNS: "common",
      resources: {
        "zh-CN": {
          common: loadCatalog("zh-CN", "common") as Record<string, unknown>,
        },
      },
      interpolation: { escapeValue: false },
    });

    const result = realI18n.t("tabs.confirmClose", { title: "shell" });
    console.log("[diag] i18n.t returned:", JSON.stringify(result), "type:", typeof result);
    expect(typeof result).toBe("string");
    expect(result.length).toBeGreaterThan(0);
    expect(result).toContain("shell");
  });

  it("confirmCloseTab (REAL i18next) → modal receives a non-empty, fully-interpolated message", async () => {
    const i18n = await import("i18next");
    const { default: realI18n } = i18n;
    await realI18n.init({
      lng: "zh-CN",
      fallbackLng: "zh-CN",
      ns: ["common"],
      defaultNS: "common",
      resources: {
        "zh-CN": {
          common: loadCatalog("zh-CN", "common") as Record<string, unknown>,
        },
      },
      interpolation: { escapeValue: false },
    });

    const { confirmCloseTab } = await import("../tabCloseConfirm");
    const { useStore } = await import("../store");
    // After vi.resetModules, also re-import the dialog singleton from the
    // SAME module graph as confirmCloseTab — otherwise the top-of-file
    // `import "../confirmDialog"` still points to the OLD module
    // instance, and the singleton state is in a separate graph that
    // confirmCloseTab never wrote to.
    const dialog = await import("../confirmDialog");
    useStore.setState({
      terminal: {
        tabs: [{
          id: "x",
          layout: { kind: "leaf" as const, paneId: "x" },
          panes: {
            x: {
              id: "x", sessionId: "s", title: "shell", cwd: "/",
              hasForeground: false, status: "alive" as const, createdAt: 0,
            },
          },
          activePaneId: "x",
          createdAt: 0,
        }],
        activeTabId: "x",
      },
    });

    const promise = confirmCloseTab(
      useStore.getState().terminal.tabs[0]!,
    );
    const state = dialog.getCurrentConfirm();
    console.log("[diag] modal state:", JSON.stringify(state));
    expect(state).not.toBeNull();
    const message = state?.message ?? "";
    expect(typeof message).toBe("string");
    expect(message.length).toBeGreaterThan(0);
    expect(message).toContain("shell");
    // CRITICAL: must NOT contain an unsubstituted placeholder.
    expect(message).not.toContain("{title}");
    expect(message).not.toContain("{{title}}");
    expect(state?.position).toBe("shell-pane-center");
    dialog.resolveConfirm(true);
    await promise;
  });

  it("foreground tab uses confirmCloseWithProcess key (also interpolated)", async () => {
    const i18n = await import("i18next");
    const { default: realI18n } = i18n;
    await realI18n.init({
      lng: "zh-CN",
      fallbackLng: "zh-CN",
      ns: ["common"],
      defaultNS: "common",
      resources: {
        "zh-CN": {
          common: loadCatalog("zh-CN", "common") as Record<string, unknown>,
        },
      },
      interpolation: { escapeValue: false },
    });

    const { confirmCloseTab } = await import("../tabCloseConfirm");
    const { useStore } = await import("../store");
    const dialog = await import("../confirmDialog");
    useStore.setState({
      terminal: {
        tabs: [{
          id: "y",
          layout: { kind: "leaf" as const, paneId: "y" },
          panes: {
            y: {
              id: "y", sessionId: "s", title: "vim-session", cwd: "/",
              hasForeground: true, status: "alive" as const, createdAt: 0,
            },
          },
          activePaneId: "y",
          createdAt: 0,
        }],
        activeTabId: "y",
      },
    });

    const promise = confirmCloseTab(
      useStore.getState().terminal.tabs[0]!,
    );
    const state = dialog.getCurrentConfirm();
    const message = state?.message ?? "";
    expect(message).toContain("vim-session");
    expect(message).toContain("正在运行的进程");
    expect(message).not.toContain("{title}");
    expect(message).not.toContain("{{title}}");
    dialog.resolveConfirm(true);
    await promise;
  });
});