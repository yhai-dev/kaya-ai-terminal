import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { seedStore } from "./helpers/hotkey";
import { waitForBoot } from "./helpers/boot";

const originalDir = "/Users/alice/notes";
const worktree = "/Users/alice/github/kaya-layout";

async function boot(page: Page, codingMode: boolean) {
  await installTauriShim(page);
  await page.addInitScript(path => {
    window.__YH_E2E__.setPerTabShellSessionIds(true);
    window.__YH_E2E__.setGitProjectIdentities({
      [path]: {
        kind: "git_repo", repo_key: "github.com/org/kaya", repo_name: "kaya",
        display_url: "https://github.com/org/kaya", top_level: path, branch: "feat/layout",
      },
    });
  }, worktree);
  await seedStore(page, {
    codingMode, viewMode: "terminal-focused", workspaceProjects: [],
    shell: { shell: "/bin/zsh", cwd: originalDir },
    terminal: {
      activeTabId: "original",
      tabs: [{
        id: "original", createdAt: 1, activePaneId: "start",
        layout: { kind: "leaf", paneId: "start" },
        panes: { start: { id: "start", title: "notes", createdAt: 1, cwd: originalDir, status: "alive" } },
      }],
    },
  }, 68);
  await page.goto("/");
  await waitForBoot(page);
  await page.getByTestId("tab-strip-overview").click();
  await expect(page.locator('[data-overview-id="original"] footer')).toContainText("1/1");
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
}

async function checkNewTab(page: Page, title: string, cwd: string) {
  await expect(page.locator(".overview-tab-dialog")).toHaveCount(0);
  await expect(page.locator(".overview-card")).toHaveCount(2);
  const current = page.locator('.overview-card[aria-current="true"]');
  await expect(current).toBeInViewport();
  await expect(current.locator(".overview-heading")).toContainText(title);
  await expect(current.locator(".overview-heading")).toBeFocused();
  await expect(current.locator("footer code")).toHaveText(cwd);
  await expect(current.locator("footer")).toContainText("1/1");
  const effects = await page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter(c => ["create_shell_session", "write_to_shell", "agent_command"].includes(c.cmd)));
  expect(effects).toHaveLength(1);
  expect(effects[0]).toMatchObject({ cmd: "create_shell_session", args: { args: { cwd } } });
  expect(effects[0].args).not.toHaveProperty("args.launch");
  return current;
}

test("项目终端取消无副作用，创建后清除遮挡筛选并定位新工作树，默认不启动 Agent", async ({ page }) => {
  await boot(page, true);
  const dialog = page.locator(".overview-tab-dialog");
  const fillProject = async () => {
    await page.locator(".overview-new").click();
    await dialog.getByRole("button", { name: "项目终端" }).click();
    await dialog.getByLabel("项目名称").fill("桌面终端");
    await dialog.getByLabel(/工作目录/).fill(worktree);
    await dialog.getByLabel(/任务名称/).fill("布局验收");
    await expect(dialog.getByLabel(/Agent/)).toHaveValue("");
  };
  await fillProject();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(page.locator(".overview-card")).toHaveCount(1);
  expect(await page.evaluate(() => JSON.parse(localStorage.getItem("kaya")!).state.workspaceProjects)).toEqual([]);
  await page.locator(".overview-filters input").fill("notes");
  await fillProject();
  await dialog.getByRole("button", { name: "创建 Tab" }).click();
  const current = await checkNewTab(page, "布局验收", worktree);
  await expect(page.locator(".overview-filters input")).toHaveValue("");
  await expect(current.locator(".overview-project")).toContainText("桌面终端");
  await expect(current.locator(".overview-project")).toContainText("feat/layout");
  await page.locator('[data-overview-id="original"] .overview-heading').click();
  await expect(page.locator(".tab-overview")).toHaveCount(0);
  await expect(page.locator('.terminal-overlay[data-pane-id="start"]')).toBeFocused();
  await page.getByTestId("tab-strip-overview").click();
  await expect(page.locator('[data-overview-id="original"]')).toHaveAttribute("aria-current", "true");
  await expect(page.locator(".overview-card").nth(1)).toContainText("布局验收");
});

test("关闭 Coding 时从末尾新建独立终端，沿用目录，Enter 进入新 Tab", async ({ page }) => {
  await boot(page, false);
  await page.locator(".overview-add").click();
  const dialog = page.locator(".overview-tab-dialog");
  await expect(dialog.getByRole("button", { name: "项目终端" })).toHaveCount(0);
  await expect(dialog.getByLabel(/Agent/)).toHaveCount(0);
  await dialog.getByLabel(/Tab 名称/).fill("临时终端");
  await dialog.getByRole("button", { name: "创建 Tab" }).click();
  const current = await checkNewTab(page, "临时终端", originalDir);
  const id = await current.getAttribute("data-overview-id");
  expect(id).toBeTruthy();
  await page.keyboard.press("Enter");
  await expect(page.locator(".tab-overview")).toHaveCount(0);
  await expect(page.locator(`.terminal-panel[data-tab-id="${id}"] .terminal-overlay`)).toBeFocused();
  expect(await page.evaluate(() => JSON.parse(localStorage.getItem("kaya")!).state.workspaceProjects)).toEqual([]);
});

test("初始任务跟随新建的终端，不会进入启动命令或持久化数据", async ({ page }) => {
  await boot(page, true);
  await page.locator(".overview-new").click();
  const dialog = page.locator(".overview-tab-dialog");
  await dialog.getByRole("button", { name: "项目终端" }).click();
  await dialog.getByLabel("项目名称").fill("桌面终端");
  await dialog.getByLabel(/工作目录/).fill(worktree);
  await dialog.getByLabel(/任务名称/).fill("任务确认");
  await dialog.locator("select").last().selectOption("codex");
  const prompt = "    确认分屏比例并为布局添加测试\n\t保留缩进\n";
  await dialog.locator('textarea[name="task"]').fill(prompt);
  await dialog.getByRole("button", { name: "创建并启动" }).click();
  const current = page.locator('.overview-card[aria-current="true"]');
  await expect(current.locator(".overview-heading")).toContainText("任务确认");
  await expect(current.locator("footer")).toContainText("1/1");
  await current.locator(".overview-pane").click();
  const task = page.locator(".terminal-panel:not([hidden]) .overview-task-draft");
  await expect(task.locator("textarea")).toHaveValue(prompt);
  await expect(task).toContainText("未发送");
  const observed = await page.evaluate(() => ({
    calls: window.__YH_E2E__.getInvokeLog(),
    persistent: localStorage.getItem("kaya"),
  }));
  expect(JSON.stringify(observed)).not.toContain("确认分屏比例并为布局添加测试");
  await task.getByTestId("clear-initial-task").click();
  await expect(task).toHaveCount(0);
});
