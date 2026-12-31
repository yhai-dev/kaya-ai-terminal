import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const PANE_A = "e2e-tab-persist";
const PANE_B = "e2e-pane-resume-b";
const RESUME_WRITE = "kimi --continue\r";

const LLM_SEED = {
  provider: "openai-compatible",
  baseUrl: "https://api.deepseek.com/v1",
  apiKey: "sk-test",
  model: "deepseek-v4-flash",
  reasoningModel: "deepseek-reasoner",
  thinking: false,
  maxContextMessages: 50,
};

function terminalSeed(split = false, lastAgentId = "kimi-code") {
  const panes = {
    [PANE_A]: {
      id: PANE_A,
      title: "shell",
      createdAt: 1,
      cwd: "~/proj/app",
      status: "alive",
      lastAgentId,
    },
    ...(split ? {
      [PANE_B]: {
        id: PANE_B,
        title: "shell-b",
        createdAt: 2,
        cwd: "~/proj/app",
        status: "alive",
        lastAgentId,
      },
    } : {}),
  };
  return {
    llm: LLM_SEED,
    shell: { shell: "/bin/zsh", cwd: "~/proj/app" },
    terminal: {
      tabs: [{
        id: "e2e-recovery-tab",
        layout: split ? {
          kind: "split",
          id: "e2e-recovery-split",
          dir: "row",
          ratio: 0.5,
          first: { kind: "leaf", paneId: PANE_A },
          second: { kind: "leaf", paneId: PANE_B },
        } : { kind: "leaf", paneId: PANE_A },
        panes,
        activePaneId: PANE_A,
        createdAt: 1,
      }],
      activeTabId: "e2e-recovery-tab",
    },
    viewMode: "split",
    lastActivePane: "terminal",
    scrollbackPersistence: true,
  };
}

async function shellWrites(page: Page) {
  return page.evaluate(() => window.__YH_E2E__.getShellWrites());
}

async function makeKimiAvailable(page: Page, beforeBoot = false) {
  const install = () => {
    window.__YH_E2E__.setInvokeResult("agents_list", {
      agents: [{
        id: "kimi-code",
        display_name: "Kimi Code",
        homepage: "https://www.kimi.com/code/docs/kimi-code-cli/guides/getting-started.html",
        installed: true,
        version: "1.0.0",
        install_methods: [],
        can_uninstall: true,
        can_update: true,
        launch_command: "kimi",
        resume_command: "kimi --continue",
        detect_command: "kimi",
        extra_commands: [],
        aliases: ["kimi-code"],
        bin_path: "/usr/local/bin/kimi",
        runtime_visible: true,
        repair_available: false,
      }],
      warnings: [],
    });
  };
  if (beforeBoot) await page.addInitScript(install);
  else await page.evaluate(install);
}

async function bootSinglePane(page: Page, available = true) {
  if (available) await makeKimiAvailable(page, true);
  await page.goto("/");
  await waitForBoot(page);
  if (available) await expect(page.getByTestId("terminal-resume-agent")).toBeVisible();
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setPerTabShellSessionIds(true);
    window.__YH_E2E__.setReadScrollback("e2e-tab-persist", "STATIC-HISTORY\r\n");
    window.__YH_E2E__.setReadScrollback("e2e-pane-resume-b", "STATIC-HISTORY-B\r\n");
  });
  await seedStore(page, terminalSeed(), 65);
});

test("explicit Kimi resume writes once and waits for the matching watcher appearance", async ({ page }) => {
  await bootSinglePane(page);
  await makeKimiAvailable(page);
  await page.getByTestId("terminal-resume-agent").click();
  await page.getByTestId("confirm-dialog-ok").click();

  await expect.poll(async () => (await shellWrites(page)).length).toBe(1);
  expect(await shellWrites(page)).toEqual([{
    sessionId: `e2e-session-${PANE_A}`,
    tabId: PANE_A,
    data: RESUME_WRITE,
  }]);
  await expect(page.getByText("恢复命令已发送，等待 Kimi Code 启动…")).toBeVisible();
  await expect(page.getByTestId("terminal-resume-agent")).toHaveCount(0);

  await page.evaluate((paneId) => window.__YH_E2E__.emitInteractionEvent({
    kind: "agent_appeared",
    tab_id: paneId,
    agent_id: "kimi-code",
    excerpt: "",
    options: [],
  }), PANE_B);
  await expect(page.getByText("恢复命令已发送，等待 Kimi Code 启动…")).toBeVisible();

  await page.evaluate((paneId) => window.__YH_E2E__.emitInteractionEvent({
    kind: "agent_appeared",
    tab_id: paneId,
    agent_id: "kimi-code",
    excerpt: "",
    options: [],
  }), PANE_A);
  await expect(page.getByText("恢复命令已发送，等待 Kimi Code 启动…")).toHaveCount(0);
  expect((await shellWrites(page)).filter((write) => write.data === RESUME_WRITE)).toHaveLength(1);
});

test("cancelling the native resume confirmation writes nothing", async ({ page }) => {
  await bootSinglePane(page);
  await makeKimiAvailable(page);
  const resume = page.getByTestId("terminal-resume-agent");
  await resume.click();
  await page.getByTestId("confirm-dialog-cancel").click();
  await expect(resume).toBeEnabled();
  expect(await shellWrites(page)).toHaveLength(0);
});

test("AGY resumes the directory's latest conversation only in the confirmed pane", async ({ page }) => {
  await seedStore(page, terminalSeed(true, "antigravity-cli"), 65);
  await page.addInitScript(() => window.__YH_E2E__.setInvokeResult("agents_list", {
    agents: [{ id: "antigravity-cli", display_name: "Antigravity CLI", installed: true,
      runtime_visible: true, launch_readiness: "ready", launch_command: "agy", resume_command: "agy -c" }],
    warnings: [],
  }));
  await page.goto("/");
  await waitForBoot(page);
  const buttons = page.getByRole("button", { name: "继续此目录最近会话" });
  await expect(buttons).toHaveCount(2);
  await buttons.first().click();
  await expect(page.getByText(/同一目录下的标签页共用最近会话/)).toBeVisible();
  await page.getByTestId("confirm-dialog-cancel").click();
  expect(await shellWrites(page)).toEqual([]);
  await buttons.nth(1).click();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect.poll(() => shellWrites(page)).toEqual([
    { sessionId: `e2e-session-${PANE_B}`, tabId: PANE_B, data: "agy -c\r" },
  ]);
});

test("an uninstalled previous agent has no resume entry and cannot write", async ({ page }) => {
  await bootSinglePane(page, false);
  await expect(page.getByTestId("terminal-resume-agent")).toHaveCount(0);
  await expect.poll(async () =>
    (await page.evaluate(() => window.__YH_E2E__.getInvokeLog())).some(
      (call) => call.cmd === "agents_list",
    ),
  ).toBe(true);
  await expect(page.getByTestId("confirm-dialog-ok")).toHaveCount(0);
  expect(await shellWrites(page)).toHaveLength(0);
});

test("changing pane cwd while confirmation is open invalidates the resume", async ({ page }) => {
  await bootSinglePane(page);
  await makeKimiAvailable(page);
  const resume = page.getByTestId("terminal-resume-agent");
  await resume.click();
  await expect(page.getByTestId("confirm-dialog-ok")).toBeVisible();
  await page.evaluate((paneId) => {
    const store = (window as unknown as {
      __zustandStore__: {
        getState: () => { setPaneCwdById: (id: string, cwd: string) => void };
      };
    }).__zustandStore__;
    store.getState().setPaneCwdById(paneId, "~/proj/other");
  }, PANE_A);
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(resume).toBeEnabled();
  expect(await shellWrites(page)).toHaveLength(0);
});

test("same-agent same-cwd panes resume only their own sessions", async ({ page }) => {
  await seedStore(page, terminalSeed(true), 65);
  await makeKimiAvailable(page, true);
  await page.goto("/");
  await waitForBoot(page);
  const resumeA = page.locator(`.pane-leaf[data-pane-id="${PANE_A}"]`)
    .getByTestId("terminal-resume-agent");
  const resumeB = page.locator(`.pane-leaf[data-pane-id="${PANE_B}"]`)
    .getByTestId("terminal-resume-agent");
  await expect(resumeA).toBeVisible();
  await expect(resumeB).toBeVisible();

  await resumeA.click();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect.poll(async () => (await shellWrites(page)).length).toBe(1);
  expect(await shellWrites(page)).toEqual([{
    sessionId: `e2e-session-${PANE_A}`,
    tabId: PANE_A,
    data: RESUME_WRITE,
  }]);

  await resumeB.click();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect.poll(async () => (await shellWrites(page)).length).toBe(2);
  expect(await shellWrites(page)).toEqual([
    { sessionId: `e2e-session-${PANE_A}`, tabId: PANE_A, data: RESUME_WRITE },
    { sessionId: `e2e-session-${PANE_B}`, tabId: PANE_B, data: RESUME_WRITE },
  ]);
});


test("a foreground TUI suppresses resume without shell writes", async ({ page }) => {
  await bootSinglePane(page);
  await page.evaluate((paneId) => {
    window.__YH_E2E__.setInvokeResult("shell_input_idle", false);
    const store = (window as unknown as {
      __zustandStore__: {
        getState: () => { setPaneHasForeground: (id: string, value: boolean) => void };
      };
    }).__zustandStore__;
    store.getState().setPaneHasForeground(paneId, true);
  }, PANE_A);

  await expect(page.getByTestId("terminal-resume-agent")).toHaveCount(0);
  await expect(page.getByTestId("confirm-dialog-ok")).toHaveCount(0);
  expect(await shellWrites(page)).toHaveLength(0);
});

test("an idle pwsh can resume despite the legacy foreground title heuristic", async ({ page }) => {
  await bootSinglePane(page);
  await page.evaluate((sessionId) => {
    window.__YH_E2E__.setInvokeResult("shell_input_idle", true);
    window.__YH_E2E__.sendShellOutput(sessionId, "\x1b]0;pwsh\x07");
  }, `e2e-session-${PANE_A}`);

  await expect(page.getByTestId("terminal-resume-agent")).toBeVisible();
  await page.getByTestId("terminal-resume-agent").click();
  await page.getByTestId("confirm-dialog-ok").click();
  await expect.poll(async () => (await shellWrites(page)).length).toBe(1);
  expect(await shellWrites(page)).toEqual([{
    sessionId: `e2e-session-${PANE_A}`,
    tabId: PANE_A,
    data: RESUME_WRITE,
  }]);
});

// 2026-11-11:静态历史提示是**瞬态**的 —— 交接完成后显示一次,约 6 秒后
// 自动消失,不留空白恢复栏。断言用条件等待(轮询到消失),不写死 sleep。
test("the static-history hint is transient and leaves no empty recovery bar", async ({ page }) => {
  // 无上一个 agent 的普通 shell:恢复栏只承载「上次会话的只读历史」提示。
  await seedStore(page, terminalSeed(false, ""), 65);
  await page.goto("/");
  await waitForBoot(page);

  const hint = page.getByText("以下为上次会话的只读历史，当前是新的 shell");
  await expect(hint).toBeVisible();
  await expect(hint).toHaveCount(0, { timeout: 15_000 });
  await expect(page.locator(".terminal-recovery-bar")).toHaveCount(0);
});
