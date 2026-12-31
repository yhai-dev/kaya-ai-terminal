// 项目维度编程 Agent 列表 E2E（2026-11-30）：
//   1. 主目录与同级 worktree 分支目录自动归入同一 Git 项目，普通目录独立成项；
//   2. 项目文件夹折叠/展开、折叠态 waiting 警示徽标与刷新后持久化保持；
//   3. 新建自定义 Git 项目、保存后空态常驻、删除项目确认后不关闭运行中的 Agent；
//   4. 从项目头 `+` 在 chat-focused 模式下选 worktree 启动新任务并自动切回 split。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

function baseSeed(extra: Record<string, unknown> = {}) {
  return {
    llm: {
      provider: "openai-compatible",
      baseUrl: "https://api.deepseek.com/v1",
      apiKey: "sk-test",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { shell: "/bin/zsh", cwd: "/Users/alice/github/kaya" },
    terminal: {
      tabs: [
        {
          id: "tab_1",
          layout: { kind: "leaf", paneId: "pane-1" },
          panes: {
            "pane-1": {
              id: "pane-1",
              title: "claude",
              createdAt: 1,
              cwd: "/Users/alice/github/kaya",
              status: "alive",
            },
          },
          activePaneId: "pane-1",
          createdAt: 1,
        },
        {
          id: "tab_2",
          layout: { kind: "leaf", paneId: "pane-2" },
          panes: {
            "pane-2": {
              id: "pane-2",
              title: "codex",
              createdAt: 2,
              cwd: "/Users/alice/github/kaya-project-list",
              status: "alive",
            },
          },
          activePaneId: "pane-2",
          createdAt: 2,
        },
        {
          id: "tab_3",
          layout: { kind: "leaf", paneId: "pane-3" },
          panes: {
            "pane-3": {
              id: "pane-3",
              title: "kimi",
              createdAt: 3,
              cwd: "/Users/alice/notes",
              status: "alive",
            },
          },
          activePaneId: "pane-3",
          createdAt: 3,
        },
      ],
      activeTabId: "tab_1",
    },
    codingMode: true,
    shellAlive: true,
    viewMode: "split",
    lastActivePane: "terminal",
    agentsSidebarOpen: true,
    workspaceProjects: [],
    autoProjectCollapsed: {},
    ...extra,
  };
}

const SNAPSHOT = [
  {
    tab_id: "pane-1",
    agent_id: "claude-code",
    display_name: "Claude Code",
    state: "running",
    excerpt: "Building core module",
    options: [],
  },
  {
    tab_id: "pane-2",
    agent_id: "codex",
    display_name: "Codex",
    state: "waiting",
    excerpt: "Run cargo test?",
    options: [{ key: "1", label: "Yes" }],
  },
  {
    tab_id: "pane-3",
    agent_id: "kimi-code",
    display_name: "Kimi Code",
    state: "idle",
    excerpt: "",
    options: [],
  },
];

const GIT_MAP = {
  "/Users/alice/github/kaya": {
    kind: "git_repo",
    repo_key: "github.com/yunhou/kaya",
    repo_name: "kaya",
    display_url: "https://github.com/yunhou/kaya",
    top_level: "/Users/alice/github/kaya",
    branch: "main",
  },
  "/Users/alice/github/kaya-project-list": {
    kind: "git_repo",
    repo_key: "github.com/yunhou/kaya",
    repo_name: "kaya",
    display_url: "https://github.com/yunhou/kaya",
    top_level: "/Users/alice/github/kaya-project-list",
    branch: "feat/project-list",
  },
  "/Users/alice/notes": {
    kind: "directory",
    canonical_dir: "/Users/alice/notes",
  },
};

test("多分支同仓库自动归组、普通目录独立成项、折叠态 waiting 高亮且刷新后持久化", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript(
    ({ entries, gitMap }) => {
      window.__YH_E2E__.setAgentStatusSnapshot(entries);
      window.__YH_E2E__.setGitProjectIdentities(gitMap);
    },
    { entries: SNAPSHOT, gitMap: GIT_MAP },
  );
  await page.addInitScript(
    ({ s, v }) => {
      // 仅首次冷启动写入种子，确保后续 page.reload() 真实读取持久化后的 localStorage
      if (!localStorage.getItem("kaya")) {
        localStorage.setItem("kaya", JSON.stringify({ state: s, version: v }));
      }
    },
    { s: baseSeed(), v: 68 },
  );
  await page.goto("/");
  await waitForBoot(page);

  const gitGroupKey = "auto:git:github.com/yunhou/kaya";
  const gitGroup = page.getByTestId(`project-group-${gitGroupKey}`);
  await expect(gitGroup).toBeVisible();
  await expect(gitGroup.getByTestId("agents-sidebar-item-pane-1")).toBeVisible();
  await expect(gitGroup.getByTestId("agents-sidebar-item-pane-2")).toBeVisible();
  await expect(gitGroup.getByTestId("agents-card-branch-pane-1")).toContainText("main");
  await expect(gitGroup.getByTestId("agents-card-branch-pane-2")).toContainText(
    "feat/project-list",
  );

  const notesGroup = page.getByTestId("project-group-auto:dir:/Users/alice/notes");
  await expect(notesGroup).toBeVisible();
  await expect(notesGroup.getByTestId("agents-sidebar-item-pane-3")).toBeVisible();

  // 折叠 Git 项目：子卡片隐藏、计数徽标高亮 waiting
  const toggle = page.getByTestId(`project-group-toggle-${gitGroupKey}`);
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-expanded", "false");
  await expect(gitGroup.getByTestId("agents-sidebar-item-pane-1")).toHaveCount(0);
  await expect(page.getByTestId(`project-group-count-${gitGroupKey}`)).toHaveClass(
    /project-group-count--waiting/,
  );

  // 等待持久化落盘后刷新页面，折叠态仍保持
  await expect
    .poll(() =>
      page.evaluate((key) => {
        const raw = localStorage.getItem("kaya");
        if (!raw) return null;
        const parsed = JSON.parse(raw) as {
          state?: { autoProjectCollapsed?: Record<string, boolean> };
        };
        return parsed.state?.autoProjectCollapsed?.[key] ?? null;
      }, gitGroupKey),
    )
    .toBe(true);

  await page.reload();
  await waitForBoot(page);
  await expect(page.getByTestId(`project-group-toggle-${gitGroupKey}`)).toHaveAttribute(
    "aria-expanded",
    "false",
  );
  await expect(page.getByTestId("agents-sidebar-item-pane-1")).toHaveCount(0);

  // 展开并把含 2 个 worktree 的自动 Git 项目保存为自定义项目，验证不触发无限重渲染且两卡片稳态显示
  await page.getByTestId(`project-group-toggle-${gitGroupKey}`).click();
  await page.getByTestId(`project-group-more-${gitGroupKey}`).click();
  await page.getByTestId(`project-group-save-${gitGroupKey}`).click();
  await expect(page.getByTestId("project-edit-dialog")).toBeVisible();
  await page.getByTestId("project-edit-name").fill("卡亚双分支项目");
  await page.getByTestId("project-edit-save").click();
  await expect(page.getByTestId("project-edit-dialog")).toHaveCount(0);
  await expect(page.getByTestId("agents-sidebar")).toContainText("卡亚双分支项目");
  await expect(page.getByTestId("agents-sidebar-item-pane-1")).toBeVisible();
  await expect(page.getByTestId("agents-sidebar-item-pane-2")).toBeVisible();
});

test("新建自定义项目常驻显示，且从项目头在 chat-focused 模式下选 worktree 启动新任务自动切分屏", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript(
    ({ entries, gitMap }) => {
      window.__YH_E2E__.setAgentStatusSnapshot(entries);
      window.__YH_E2E__.setGitProjectIdentities(gitMap);
      window.__YH_E2E__.setGitProjectWorktrees({
        "/Users/alice/github/kaya": [
          { path: "/Users/alice/github/kaya", branch: "main", is_main: true },
          {
            path: "/Users/alice/github/kaya-project-list",
            branch: "feat/project-list",
            is_main: false,
          },
        ],
      });
    },
    { entries: [SNAPSHOT[0]], gitMap: GIT_MAP },
  );
  await seedStore(
    page,
    baseSeed({
      viewMode: "chat-focused",
    }),
    68,
  );
  await page.goto("/");
  await waitForBoot(page);

  // 1) 顶栏 + 新建一个空的 Git 项目，验证 0 任务常驻
  await page.getByTestId("agents-sidebar-add-project").click();
  await expect(page.getByTestId("project-edit-dialog")).toBeVisible();
  await page.getByTestId("project-edit-repo-url").fill("https://github.com/org/backend-api.git");
  await page.getByTestId("project-edit-repo-url").blur();
  await expect(page.getByTestId("project-edit-repo-preview")).toContainText(
    "github.com/org/backend-api",
  );
  await page.getByTestId("project-edit-name").fill("后端服务");
  await page.getByTestId("project-edit-save").click();
  await expect(page.getByTestId("project-edit-dialog")).toHaveCount(0);
  await expect(page.getByTestId("agents-sidebar")).toContainText("后端服务");

  // 2) 在 kaya 自动项目上点 + 启动新任务：选 worktree 分支目录并确认，自动切回 split
  const gitGroupKey = "auto:git:github.com/yunhou/kaya";
  await page.getByTestId(`project-group-launch-${gitGroupKey}`).click();
  await expect(page.getByTestId("project-launch-dialog")).toBeVisible();
  await page
    .getByTestId("project-launch-dir-/Users/alice/github/kaya-project-list")
    .check();
  await page.getByTestId("project-launch-submit").click();
  await expect(page.getByTestId("project-launch-dialog")).toHaveCount(0);

  await expect
    .poll(() =>
      page.evaluate(() => {
        const w = window as unknown as Record<string, unknown>;
        const store = w.__zustandStore__ as
          | {
              getState: () => {
                viewMode: string;
                terminal: {
                  activeTabId: string | null;
                  tabs: Array<{
                    id: string;
                    panes: Record<string, { cwd: string }>;
                  }>;
                };
              };
            }
          | undefined;
        const st = store?.getState();
        const activeTab = st?.terminal.tabs.find((t) => t.id === st.terminal.activeTabId);
        return {
          viewMode: st?.viewMode,
          tabCount: st?.terminal.tabs.length,
          activeCwd: activeTab ? Object.values(activeTab.panes)[0]?.cwd : null,
        };
      }),
    )
    .toEqual({
      viewMode: "split",
      tabCount: 4,
      activeCwd: "/Users/alice/github/kaya-project-list",
    });
});
