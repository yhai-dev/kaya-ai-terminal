import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForForegroundTerminalReady } from "./helpers/foregroundAgent";
import { seedStore } from "./helpers/hotkey";
import type { Page } from "@playwright/test";
import type { useStore } from "../../src/lib/store";

type Store = typeof useStore;
const kimi = {
  id: "kimi-code", display_name: "Kimi Code", homepage: null, installed: false,
  version: null, install_methods: [{ kind: "npm", command: "synthetic-install", available: true, recommended: true }],
  can_uninstall: false, can_update: true, launch_command: "kimi", resume_command: "kimi --continue",
  detect_command: "kimi", extra_commands: [], aliases: ["kimi-code"], bin_path: null,
  runtime_visible: null, repair_available: false,
};

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, {
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    terminal: {
      tabs: [{
        id: "tab_seed_1", layout: { kind: "leaf", paneId: "pane-1" },
        panes: { "pane-1": { id: "pane-1", title: "kimi", createdAt: 1, cwd: "~/.kaya", status: "alive" } },
        activePaneId: "pane-1", createdAt: 1,
      }],
      activeTabId: "tab_seed_1",
    },
    codingMode: true, shellAlive: true, viewMode: "split", lastActivePane: "terminal",
    agentsSidebarOpen: true,
  }, 66);
});

async function writes(page: Page) {
  return page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter(({ cmd }) =>
    /^(create_shell_session|write_to_shell|terminal_write|agents_install_start|agents_model_bind|control_grant_respond|peer_grant_respond)$/.test(cmd)));
}

async function bootAgent(page: Page) {
  await page.addInitScript(() => {
    window.__YH_E2E__.setAgentStatusSnapshot([{
      tab_id: "pane-1", agent_id: "kimi-code", display_name: "Kimi Code",
      state: "running", excerpt: "", options: [],
    }]);
    window.__YH_E2E__.setInvokeResult("model_library_overview", {
      bindings: { "kimi-code": { provider_id: "p_c0de0002", model_id: "kimi-k2-0905-preview", via_gateway: true } },
      key_present: { p_c0de0001: true, p_c0de0002: true },
    });
  });
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await expect(page.getByTestId("agents-sidebar-item-pane-1")).toBeVisible();
  await page.getByTestId("composer-input").fill("保留这份工作区草稿");
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("agents-sidebar-item-pane-1").locator("summary").click();
  await page.getByTestId("agents-default-settings-pane-1").click();
  await expect(page.getByTestId("agent-model-settings-kimi-code")).toBeVisible();
}

for (const surface of ["settings", "tool"] as const) {
  test(`Agent 浮层打开后进入 ${surface}，Tab/Escape 由可见页面处理且工作区保留`, async ({ page }) => {
    await page.setViewportSize({ width: 960, height: 700 });
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    const composer = page.getByTestId("composer-input");
    await composer.fill("浮层切页也保留草稿");
    const composerNode = await composer.elementHandle();
    const terminalNode = await page.locator(".terminal-body").first().elementHandle();
    await page.getByTestId("agents-sidebar-rail").click();
    await expect(page.locator(".agents-sidebar--overlay")).toBeVisible();
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

    if (surface === "settings") {
      await page.getByTestId("settings-btn").click();
    } else {
      await page.getByTestId("task-panel-toggle").click();
    }
    const activeSurface = page.locator(`[data-app-surface="${surface}"]`);
    await expect(activeSurface).toBeVisible();
    await activeSurface.locator(".settings-return").focus();
    await page.keyboard.press("Tab");
    const nextControl = surface === "settings"
      ? activeSurface.getByRole("searchbox")
      : activeSurface.getByRole("navigation").getByRole("button", { name: "任务清单", exact: true });
    await expect.soft(nextControl).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(activeSurface).toHaveCount(0);
    await expect(composer).toHaveValue("浮层切页也保留草稿");
    await expect(page.getByTestId("agents-sidebar-rail")).toBeVisible();
    expect(await composerNode!.evaluate((node) =>
      node === document.querySelector('[data-testid="composer-input"]'))).toBe(true);
    expect(await terminalNode!.evaluate((node) =>
      node === document.querySelector(".terminal-body"))).toBe(true);
    expect(await writes(page)).toEqual([]);
  });

  test(`窄屏 ${surface} 分类抽屉接管焦点，Escape 只收起分类`, async ({ page }) => {
    await page.setViewportSize({ width: 560, height: 760 });
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    await page.getByTestId(surface === "settings" ? "settings-btn" : "task-panel-toggle").click();
    const activeSurface = page.locator(`[data-app-surface="${surface}"]`);
    const toggle = activeSurface.locator(".settings-nav-toggle");
    const categories = activeSurface.locator(".settings-navigation");
    await toggle.click();
    await expect(categories).toBeFocused();
    await page.keyboard.press("Tab");
    await expect(surface === "settings" ? categories.getByRole("searchbox")
      : categories.getByRole("button").first()).toBeFocused();
    await categories.getByRole("button").last().focus();
    await page.keyboard.press("Tab");
    expect(await page.evaluate(() => !!document.activeElement?.closest(".settings-content"))).toBe(false);
    await page.keyboard.press("Escape");
    await expect(categories).toBeHidden();
    await expect(toggle).toBeFocused();
    await expect(activeSurface).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(activeSurface).toHaveCount(0);
  });

  test(`窄屏 ${surface} 分类抽屉让位给上层菜单和待处理且顶栏可用`, async ({ page }) => {
    await page.setViewportSize({ width: 560, height: 760 });
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    await page.getByTestId(surface === "settings" ? "settings-btn" : "task-panel-toggle").click();
    const activeSurface = page.locator(`[data-app-surface="${surface}"]`);
    const toggle = activeSurface.locator(".settings-nav-toggle");
    const categories = activeSurface.locator(".settings-navigation");
    await toggle.click();
    for (const target of ["app-menu", "pending-decisions"] as const) {
      await page.getByTestId(`${target}-toggle`).click();
      const overlay = page.getByTestId(target === "app-menu" ? target : "pending-decisions-drawer");
      await expect(overlay).toBeVisible();
      await page.keyboard.press("Escape");
      await expect(overlay).toHaveCount(0);
      await expect(categories).toBeVisible();
      await expect(page.getByTestId(`${target}-toggle`)).toBeFocused();
    }
    await page.keyboard.press("Escape");
    await expect(categories).toBeHidden();
    // 分类关闭不抢回用户已经移到顶栏的焦点。
    await expect(page.getByTestId("pending-decisions-toggle")).toBeFocused();
    await toggle.click();
    await page.getByTestId(surface === "settings" ? "task-panel-toggle" : "settings-btn").click();
    await expect(activeSurface).toHaveCount(0);
    await expect(page.locator(`[data-app-surface="${surface === "settings" ? "tool" : "settings"}"]`)).toBeVisible();
  });

  test(`窄屏 ${surface} 分类在窗口变宽后清理遮罩且编辑区重新可聚焦`, async ({ page }) => {
    await page.setViewportSize({ width: 560, height: 760 });
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    await page.getByTestId(surface === "settings" ? "settings-btn" : "task-panel-toggle").click();
    const activeSurface = page.locator(`[data-app-surface="${surface}"]`);
    await activeSurface.locator(".settings-nav-toggle").click();
    await page.setViewportSize({ width: 1100, height: 760 });
    await expect(activeSurface.locator(".settings-nav-backdrop")).toHaveCount(0);
    const control = activeSurface.locator('.settings-content input:visible:not(:disabled), .settings-content button:visible:not(:disabled)').first();
    await control.focus();
    await expect(control).toBeFocused();
    await page.setViewportSize({ width: 560, height: 760 });
    await expect(activeSurface.locator(".settings-navigation")).toBeHidden();
    await expect(activeSurface.locator(".settings-nav-toggle")).toHaveAttribute("aria-expanded", "false");
  });

  test(`窄屏 ${surface} 分类导航保留草稿确认的 Escape 优先级`, async ({ page }) => {
    await page.setViewportSize({ width: 560, height: 760 });
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    await page.getByTestId(surface === "settings" ? "settings-btn" : "task-panel-toggle").click();
    const activeSurface = page.locator(`[data-app-surface="${surface}"]`);
    if (surface === "settings") await activeSurface.locator(".settings-provider-picker").selectOption("p_c0de0001");
    const input = page.getByTestId(surface === "settings" ? "settings-profile-name" : "task-panel-add-input");
    await input.fill("分类切换前的草稿");
    await activeSurface.locator(".settings-nav-toggle").click();
    const categories = activeSurface.locator(".settings-navigation");
    const destination = surface === "settings" ? page.getByTestId("settings-nav-shortcuts")
      : categories.getByRole("button", { name: "定时任务", exact: true });
    await destination.click();
    await expect(page.getByRole("alertdialog")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(page.getByRole("alertdialog")).toHaveCount(0);
    await expect(categories).toBeVisible();
    await expect(destination).toBeFocused();
    await expect(input).toHaveValue("分类切换前的草稿");
    await destination.click();
    await page.getByRole("button", { name: "放弃更改", exact: true }).click();
    await expect(categories).toBeHidden();
    await expect(activeSurface.locator(".settings-content")).not.toHaveAttribute("inert");
  });
}

for (const kind of ["task", "folder"] as const) {
  test(`任务页 ${kind} 重命名 Escape 仅取消编辑，不保存或离开页面`, async ({ page }) => {
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    await page.evaluate(() => {
      const store = (window as unknown as { __zustandStore__: Store }).__zustandStore__;
      store.getState().addTasks(["原任务标题"]);
      store.getState().addFolder("原分组名");
    });
    await page.getByTestId("task-panel-toggle").click();
    const trigger = page.getByTestId(kind === "task" ? "task-edit" : "task-folder-rename");
    await trigger.focus();
    await trigger.press("Enter");
    const input = page.getByTestId(kind === "task" ? "task-edit-input" : "task-folder-rename-input");
    await input.fill("不应保存的重命名");
    await input.press("Escape");
    await expect(input).toHaveCount(0);
    await expect(page.getByTestId("tool-content")).toHaveAttribute("data-tool-page", "tasks");
    expect(await page.evaluate(() => {
      const state = (window as unknown as { __zustandStore__: Store }).__zustandStore__.getState();
      return { title: state.tasks[0].title, name: state.taskFolders[0].name };
    })).toEqual({ title: "原任务标题", name: "原分组名" });
    await trigger.focus();
    await trigger.press("Enter");
    await input.fill("输入法候选仍在编辑");
    await input.dispatchEvent("keydown", { key: "Escape", isComposing: true });
    await expect(input).toHaveValue("输入法候选仍在编辑");
    await input.press("Escape");
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("tool-content")).toHaveCount(0);
  });
}

test("任务页新建分组 Escape 走局部草稿确认，不返回工作区", async ({ page }) => {
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.getByTestId("task-panel-toggle").click();
  await page.getByTestId("task-panel-new-folder").click();
  const input = page.getByTestId("task-panel-folder-input");
  await input.fill("分组草稿");
  await input.press("Escape");
  await expect(page.getByRole("alertdialog")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(input).toHaveValue("分组草稿");
  await expect(input).toBeFocused();
  await input.press("Escape");
  await page.getByRole("button", { name: "放弃更改", exact: true }).click();
  await expect(input).toHaveCount(0);
  await expect(page.getByTestId("tool-content")).toHaveAttribute("data-tool-page", "tasks");
});

for (const outcome of ["clean", "discard", "save"] as const) {
  test(`Agent 命令名局部 Escape ${outcome} 后保留详情与焦点`, async ({ page }) => {
    await page.addInitScript((agent) => {
      window.__YH_E2E__.setInvokeResult("agents_list", { agents: [agent], warnings: [] });
    }, kimi);
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    await page.getByTestId("settings-btn").click();
    await page.getByTestId("settings-nav-agents").click();
    await page.getByTestId("agent-card-kimi-code").click();
    await page.getByTestId("agent-detail-advanced").locator("summary").first().press("Enter");
    const trigger = page.getByTestId("agent-commands-edit-kimi-code");
    const input = page.getByTestId("agent-commands-input-kimi-code");
    await trigger.click();
    await input.focus();
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

    if (outcome === "clean") {
      for (const ime of [{ isComposing: true }, { keyCode: 229 }]) {
        await input.dispatchEvent("keydown", { key: "Escape", ...ime });
        await expect(input).toBeVisible();
        await expect(page.getByRole("alertdialog")).toHaveCount(0);
      }
    } else {
      await input.fill("synthetic-kimi");
    }
    await input.press("Escape");
    if (outcome !== "clean") {
      await expect(page.getByRole("alertdialog")).toBeVisible();
      await page.keyboard.press("Escape");
      await expect(input).toHaveValue("synthetic-kimi");
      await expect(input).toBeFocused();
      await input.press("Escape");
      await page.getByRole("button", {
        name: outcome === "save" ? "保存后继续" : "放弃更改", exact: true,
      }).click();
    }
    await expect(input).toHaveCount(0);
    await expect(page.getByTestId("settings-nav-agents")).toHaveClass(/active/);
    await expect(trigger).toBeFocused();
    const calls = await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
      .filter(({ cmd }) => cmd === "agent_overrides_set"));
    if (outcome === "save") {
      expect(calls).toHaveLength(1);
      expect(calls[0].args).toEqual({ agentId: "kimi-code", commands: ["synthetic-kimi"] });
    } else {
      expect(calls).toEqual([]);
    }
    expect(await writes(page)).toEqual([]);
  });
}

test("供应商选择器局部 Escape 只关闭选择器并返回添加入口", async ({ page }) => {
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.getByTestId("settings-btn").click();
  const trigger = page.getByTestId("settings-profile-add");
  await trigger.click();
  const picker = page.getByTestId("settings-preset-picker");
  const search = page.getByTestId("settings-preset-search");
  await expect(search).toBeFocused();
  await search.fill("deepseek");
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  for (const ime of [{ isComposing: true }, { keyCode: 229 }]) {
    await search.dispatchEvent("keydown", { key: "Escape", ...ime });
    await expect(picker).toBeVisible();
  }
  await search.press("Escape");
  await expect(picker).toHaveCount(0);
  await expect(page.getByTestId("settings-nav-models")).toHaveClass(/active/);
  await expect(trigger).toBeFocused();
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter(({ cmd }) => cmd === "model_library_upsert"))).toEqual([]);
  expect(await writes(page)).toEqual([]);
});

test("Agent 浮层之上的工具菜单可点击，Escape 只关闭最上层菜单", async ({ page }) => {
  await page.setViewportSize({ width: 960, height: 700 });
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.getByTestId("agents-sidebar-rail").click();
  await expect(page.locator(".agents-sidebar--overlay")).toBeVisible();
  await page.getByTestId("app-menu-toggle").click();
  await expect(page.getByRole("menu")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect.soft(page.getByRole("menu")).toHaveCount(0);
  await expect.soft(page.locator(".agents-sidebar--overlay")).toBeVisible();
  await expect.soft(page.getByTestId("app-menu-toggle")).toBeFocused();
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "任务清单", exact: true }).click();
  await expect(page.getByTestId("task-panel-add-input")).toBeVisible();
});

test("Agent 浮层独立打开时 Tab 环绕且 Escape 返回入口", async ({ page }) => {
  await page.setViewportSize({ width: 960, height: 700 });
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  const rail = page.getByTestId("agents-sidebar-rail");
  await rail.click();
  const overlay = page.locator(".agents-sidebar--overlay");
  await expect(overlay).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(overlay.getByTestId("agents-sidebar-add-project")).toBeFocused();
  await page.keyboard.press("Shift+Tab");
  await expect(overlay.getByTestId("agents-sidebar-collapse")).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(overlay.getByTestId("agents-sidebar-add-project")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(overlay).toHaveCount(0);
  await expect(rail).toBeFocused();
});

for (const target of ["app-menu", "pending-decisions"] as const) {
  test(`模型菜单让位给 ${target}，Escape 只关闭当前浮层`, async ({ page }) => {
    await page.goto("/");
    await waitForForegroundTerminalReady(page);
    const composer = page.getByTestId("composer-input");
    await composer.fill("切换菜单保留草稿");
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
    await page.getByTestId("model-switcher-btn").click();
    await expect(page.getByTestId("model-switcher-menu")).toBeVisible();
    const toggle = page.getByTestId(`${target}-toggle`);
    const overlay = page.getByTestId(target === "app-menu" ? target : "pending-decisions-drawer");
    await toggle.click();
    await expect(page.getByTestId("model-switcher-menu")).toHaveCount(0);
    await expect(overlay).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(overlay).toHaveCount(0);
    await expect(toggle).toBeFocused();
    await expect(composer).toHaveValue("切换菜单保留草稿");
    expect(await writes(page)).toEqual([]);
  });
}

test("原生菜单进入设置后综合菜单关闭，Tab 不再被旧菜单截获", async ({ page }) => {
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("app-menu-toggle").click();
  await expect(page.getByTestId("app-menu")).toBeVisible();
  await page.evaluate(() => window.__YH_E2E__.emitMenuAction("settings"));
  const settings = page.locator('[data-app-surface="settings"]');
  await expect(settings).toBeVisible();
  await expect(page.getByTestId("app-menu")).toHaveCount(0);
  await settings.locator(".settings-return").focus();
  await page.keyboard.press("Tab");
  await expect(settings.getByRole("searchbox")).toBeFocused();
  expect(await writes(page)).toEqual([]);
});

test("综合菜单让位给顶栏任务、设置和待处理入口，不抢回焦点", async ({ page }) => {
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  for (const target of ["task-panel-toggle", "settings-btn", "pending-decisions-toggle"]) {
    await page.getByTestId("app-menu-toggle").click();
    await expect(page.getByTestId("app-menu")).toBeVisible();
    await page.getByTestId(target).click();
    await expect(page.getByTestId("app-menu")).toHaveCount(0);
    if (target === "task-panel-toggle") await expect(page.getByTestId("task-panel-add-input")).toBeVisible();
    if (target === "settings-btn") await expect(page.locator('[data-app-surface="settings"]')).toBeVisible();
    if (target === "pending-decisions-toggle") await expect(page.getByTestId("pending-decisions-drawer")).toBeVisible();
    await expect(page.getByTestId("app-menu-toggle")).not.toBeFocused();
  }
});

test("未安装入口精确落到 Agent，返回重探测但第二次显式点击前零启动", async ({ page }) => {
  await page.addInitScript((agent) => {
    window.__YH_E2E__.setInvokeResult("agents_list", { agents: [agent], warnings: [] });
  }, kimi);
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("tab-strip-new-menu").click();
  await page.getByTestId("tab-strip-launch-kimi-code").click();
  await expect(page.getByTestId("agent-install-kimi-code")).toBeVisible();
  await expect(page.getByTestId("settings-nav-agents")).toHaveClass(/active/);
  expect(await writes(page)).toEqual([]);

  const before = await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "agents_list").length);
  await page.evaluate((agent) => {
    window.__YH_E2E__.setInvokeResult("agents_list", { agents: [{
      ...agent, installed: true, version: "1.0", can_uninstall: true,
      runtime_visible: true, launch_readiness: "ready", bin_path: "/synthetic/kimi",
    }], warnings: [] });
  }, kimi);
  await page.getByTestId("settings-close").click();
  await expect(page.getByTestId("tab-strip-launch-kimi-code")).toBeVisible();
  await expect(page.getByTestId("tab-strip-new-menu")).toBeFocused();
  await expect.poll(() => page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "agents_list").length)).toBeGreaterThan(before);
  expect(await writes(page)).toEqual([]);
  await page.getByTestId("tab-strip-launch-kimi-code").click();
  await expect.poll(async () => (await writes(page)).filter((c) => c.cmd === "create_shell_session").length).toBe(1);
});

test("启动菜单打开时 Escape 只关菜单，不停止流式回合", async ({ page }) => {
  // 启动菜单是工作区上层的临时浮层：它的 Escape 只做「关菜单 + 焦点回入口」，
  // 不能再触发工作区全局 Esc 的停止 LLM 语义（一次按键双生效）。
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.evaluate(() => {
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.setLlmStreaming(true);
  });
  await page.getByTestId("tab-strip-new-menu").click();
  await expect(page.locator(".tab-strip-agent-menu")).toBeVisible();
  await expect(page.getByTestId("tab-strip-launch-claude-code")).toBeVisible();
  await page.getByTestId("tab-strip-new-menu").focus();
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.keyboard.press("Escape");
  await expect(page.locator(".tab-strip-agent-menu")).toHaveCount(0);
  await expect(page.getByTestId("tab-strip-new-menu")).toBeFocused();
  const state = await page.evaluate(() => {
    const store = (window as unknown as Record<string, unknown>).__zustandStore__ as {
      getState: () => { llmStreaming: boolean; currentConversationId: string };
    };
    const current = store.getState();
    return {
      aborts: window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "llm_abort").length,
      streaming: current.llmStreaming,
      conversationId: current.currentConversationId,
    };
  });
  expect(state.aborts).toBe(0);
  expect(state.streaming).toBe(true);
  expect(state.conversationId).toBe("c_e2e");
});

test("实例入口按 Agent binding 定位模型，保存失败留草稿并按两层返回", async ({ page }) => {
  await bootAgent(page);
  await page.getByTestId("agent-model-settings-kimi-code").click();
  await expect(page.getByTestId("settings-profile-name")).toHaveValue("Moonshot");
  await expect(page.locator('[data-model-id="kimi-k2-0905-preview"]')).toBeFocused();
  await page.getByTestId("settings-profile-name").fill("Agent model draft");
  await page.evaluate(() => window.__YH_E2E__.failCommand("model_library_upsert", "synthetic-save-failed"));
  await page.getByTestId("settings-close").click();
  await page.getByRole("button", { name: "保存后继续", exact: true }).click();
  await expect(page.getByRole("alertdialog")).toHaveCount(0);
  await expect(page.getByTestId("settings-profile-name")).toHaveValue("Agent model draft");
  await expect(page.locator(".toast-warning")).toContainText("未能写入统一模型库");
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter((call) => call.cmd === "model_library_upsert").length)).toBe(1);
  await page.evaluate(() => window.__YH_E2E__.clearFailCommand("model_library_upsert"));
  await page.getByTestId("settings-close").click();
  await page.getByRole("button", { name: "保存后继续", exact: true }).click();
  await expect(page.getByTestId("agent-model-settings-kimi-code")).toBeVisible();
  await page.getByTestId("settings-close").click();
  await expect(page.locator("#agent-source-pane-1")).toBeFocused();
  await expect(page.getByTestId("composer-input")).toHaveValue("保留这份工作区草稿");
  expect(await writes(page)).toEqual([]);
});

test("源会话换代后返回安全容器，提示可见且不绑定新实例", async ({ page }) => {
  await bootAgent(page);
  await page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__: Store }).__zustandStore__;
    store.setState((s) => ({
      terminal: { ...s.terminal, tabs: s.terminal.tabs.map((tab) => ({
        ...tab, panes: { ...tab.panes, "pane-1": { ...tab.panes["pane-1"], sessionId: "new-session" } },
      })) },
    }));
  });
  await page.getByTestId("settings-close").click();
  await expect(page.locator('[data-app-surface="workspace"]')).toBeFocused();
  await expect(page.locator(".navigation-notice")).toBeVisible();
  await expect(page.locator(".navigation-notice")).toBeInViewport();
  expect(await page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__: Store }).__zustandStore__;
    return store.getState().agentTarget;
  })).toBeNull();
  expect(await writes(page)).toEqual([]);
});

async function seedPendingMessage(page: Page) {
  await page.goto("/");
  await waitForForegroundTerminalReady(page);
  await page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__: Store }).__zustandStore__;
    store.setState({
      viewMode: "terminal-focused",
      messages: [{
        id: "original-grant", role: "assistant", content: "", createdAt: 1,
        grantRequest: { tab_id: "pane-1", tab_label: "Kimi #1", agent_id: "kimi-code", pid: 1, status: "pending" },
      }, ...Array.from({ length: 30 }, (_, i) => ({
        id: `later-${i}`, role: "assistant" as const, content: `后续消息 ${i}\n${"正文内容。".repeat(30)}`, createdAt: i + 2,
      }))],
    });
    window.__YH_E2E__.clearInvokeLog();
  });
}

test("待处理不遮断顶栏任务/设置入口，按钮可切换且不误批准", async ({ page }) => {
  await seedPendingMessage(page);
  const pending = page.getByTestId("pending-decisions-toggle");
  const drawer = page.getByTestId("pending-decisions-drawer");
  await pending.click();
  await expect(drawer).toBeVisible();
  await pending.click();
  await expect(drawer).toHaveCount(0);
  await pending.click();
  await page.getByTestId("task-panel-toggle").click();
  await expect(page.getByTestId("task-panel-add-input")).toBeVisible();
  await expect(drawer).toHaveCount(0);
  await pending.click();
  await page.getByTestId("settings-btn").click();
  await expect(page.locator('[data-app-surface="settings"]')).toBeVisible();
  await expect(drawer).toHaveCount(0);
  expect(await writes(page)).toEqual([]);
});

test("终端聚焦中查看原消息会显示 Chat 并滚动、聚焦精确消息", async ({ page }) => {
  await seedPendingMessage(page);
  await page.getByTestId("pending-decisions-toggle").click();
  await page.getByTestId("pending-message-original-grant").getByTestId("pending-view-message").click();
  await expect(page.getByTestId("pending-decisions-drawer")).toHaveCount(0);
  const message = page.locator('.chat-scroll [data-message-id="original-grant"]');
  await expect(message).toBeFocused();
  await expect(message).toBeInViewport();
  expect(await writes(page)).toEqual([]);
});

test("查看原消息遵守草稿闸，继续或保存失败保留抽屉和编辑，放弃后才定位", async ({ page }) => {
  await seedPendingMessage(page);
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  await page.getByTestId("settings-profile-name").fill("未保存的供应商");
  await page.getByTestId("pending-decisions-toggle").click();
  const drawer = page.getByTestId("pending-decisions-drawer");
  await drawer.getByTestId("pending-view-message").click();
  await expect(page.getByRole("alertdialog")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("alertdialog")).toHaveCount(0);
  await expect(drawer).toBeVisible();
  await expect(drawer.getByTestId("pending-view-message")).toBeFocused();
  await page.evaluate(() => window.__YH_E2E__.failCommand("model_library_upsert", "synthetic-save-failed"));
  await drawer.getByTestId("pending-view-message").click();
  await page.getByRole("button", { name: "保存后继续", exact: true }).click();
  await expect(page.getByRole("alertdialog")).toHaveCount(0);
  await expect(drawer).toBeVisible();
  await expect(page.getByTestId("settings-profile-name")).toHaveValue("未保存的供应商");
  await drawer.getByTestId("pending-view-message").click();
  await page.getByRole("button", { name: "放弃更改", exact: true }).click();
  await expect(drawer).toHaveCount(0);
  await expect(page.locator('.chat-scroll [data-message-id="original-grant"]')).toBeFocused();
  await expect(page.locator('.chat-scroll [data-message-id="original-grant"]')).toBeInViewport();
  expect(await writes(page)).toEqual([]);
});

test("离页确认期间原消息被删除时提示失效，不替换为其他消息", async ({ page }) => {
  await seedPendingMessage(page);
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-profile-item-p_c0de0001").click();
  await page.getByTestId("settings-profile-name").fill("待放弃草稿");
  await page.getByTestId("pending-decisions-toggle").click();
  await page.getByTestId("pending-view-message").click();
  await expect(page.getByRole("alertdialog")).toBeVisible();
  await page.evaluate(() => {
    const store = (window as unknown as { __zustandStore__: Store }).__zustandStore__;
    store.setState((s) => ({ messages: s.messages.filter((message) => message.id !== "original-grant") }));
  });
  await page.getByRole("button", { name: "放弃更改", exact: true }).click();
  await expect(page.getByTestId("pending-decisions-drawer")).toHaveCount(0);
  await expect(page.locator(".chat-scroll")).toBeFocused();
  await expect(page.locator(".toast")).toContainText("原消息已不可用");
  expect(await writes(page)).toEqual([]);
});
