import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return {
    ...actual,
    getHomeDir: vi.fn().mockResolvedValue("/Users/alice"),
    gitProjectResolve: vi.fn().mockResolvedValue({}),
    gitProjectWorktrees: vi.fn().mockResolvedValue([]),
    gitProjectNormalizeUrl: vi.fn(),
    validateDir: vi.fn().mockResolvedValue({ exists: true, is_dir: true, writable: true }),
  };
});

vi.mock("../../lib/cwdUtil", async () => {
  const actual = await vi.importActual<typeof import("../../lib/cwdUtil")>("../../lib/cwdUtil");
  return {
    ...actual,
    resolveHome: vi.fn().mockResolvedValue("/Users/alice"),
  };
});

vi.mock("../../lib/agentActivation", () => ({
  activateAgentFromSidebar: vi.fn(),
}));

vi.mock("../../lib/confirmDialog", () => ({
  askConfirm: vi.fn().mockResolvedValue(true),
}));

import { useStore } from "../../lib/store";
import { gitProjectResolve } from "../../lib/tauri";
import { askConfirm } from "../../lib/confirmDialog";
import {
  __resetRunningAgentsForTests,
  applyAgentStatusSnapshot,
  applyInteractionEvent,
} from "../../lib/runningAgents";
import { __resetGitProjectCacheForTests } from "../../lib/gitProjectCache";
import { __resetAgentRuntimeConfigForTests } from "../../lib/agentRuntimeConfig";
import { AgentsSidebar } from "../AgentsSidebar";

const makeTab = (paneId: string, cwd: string) => ({
  id: `tab_${paneId}`,
  layout: { kind: "leaf" as const, paneId },
  panes: {
    [paneId]: {
      id: paneId,
      sessionId: `sess_${paneId}`,
      title: paneId,
      cwd,
      hasForeground: false,
      status: "alive" as const,
      createdAt: 1,
    },
  },
  activePaneId: paneId,
  createdAt: 1,
});

describe("AgentsSidebar: 项目层级、折叠展开与生命周期", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    __resetGitProjectCacheForTests();
    __resetAgentRuntimeConfigForTests();
    vi.mocked(gitProjectResolve).mockReset().mockResolvedValue({});
    vi.mocked(askConfirm).mockReset().mockResolvedValue(true);
    useStore.setState({
      agentsSidebarOpen: true,
      codingMode: true,
      workspaceProjects: [],
      autoProjectCollapsed: {},
    });
  });

  it("同仓库主目录与同级 worktree 自动归入同一项目文件夹，并展示目录与分支", async () => {
    useStore.getState().setTerminalTabs([
      makeTab("p1", "/Users/alice/github/kaya"),
      makeTab("p2", "/Users/alice/github/kaya-project-list"),
      makeTab("p3", "/Users/alice/notes"),
    ]);
    vi.mocked(gitProjectResolve).mockResolvedValue({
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
    });

    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running",
        excerpt: "",
        options: [],
      },
      {
        tab_id: "p2",
        agent_id: "codex",
        display_name: "Codex",
        state: "waiting",
        excerpt: "Approve?",
        options: [{ key: "1", label: "Yes" }],
      },
      {
        tab_id: "p3",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);

    render(<AgentsSidebar />);

    const gitGroup = await screen.findByTestId("project-group-auto:git:github.com/yunhou/kaya");
    expect(gitGroup).toHaveTextContent("kaya");
    expect(gitGroup).toContainElement(screen.getByTestId("agents-sidebar-item-p1"));
    expect(gitGroup).toContainElement(screen.getByTestId("agents-sidebar-item-p2"));
    expect(screen.getByTestId("agents-card-branch-p1")).toHaveTextContent("main");
    expect(screen.getByTestId("agents-card-branch-p2")).toHaveTextContent("feat/project-list");

    const dirGroup = screen.getByTestId("project-group-auto:dir:/Users/alice/notes");
    expect(dirGroup).toHaveTextContent("notes");
    expect(dirGroup).toContainElement(screen.getByTestId("agents-sidebar-item-p3"));
    expect(screen.queryByTestId("agents-card-branch-p3")).toBeNull();
  });

  it("点击项目头可折叠/展开并持久化状态；折叠且含 waiting 时高亮计数徽标", async () => {
    useStore.getState().setTerminalTabs([makeTab("p1", "/Users/alice/github/kaya")]);
    vi.mocked(gitProjectResolve).mockResolvedValue({
      "/Users/alice/github/kaya": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya",
        branch: "main",
      },
    });
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "waiting",
        excerpt: "Continue?",
        options: [{ key: "1", label: "Yes" }],
      },
    ]);

    render(<AgentsSidebar />);
    const key = "auto:git:github.com/yunhou/kaya";
    const toggle = await screen.findByTestId(`project-group-toggle-${key}`);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("agents-sidebar-item-p1")).toBeVisible();

    await userEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("agents-sidebar-item-p1")).toBeNull();
    expect(useStore.getState().autoProjectCollapsed[key]).toBe(true);
    expect(screen.getByTestId(`project-group-count-${key}`)).toHaveClass(
      "project-group-count--waiting",
    );

    await userEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("agents-sidebar-item-p1")).toBeVisible();
  });

  it("已保存项目 0 任务常驻且删除不关闭运行中 Agent；自动分组在最后 Agent 退出后自动消失", async () => {
    useStore.getState().setTerminalTabs([makeTab("p1", "/Users/alice/github/kaya")]);
    vi.mocked(gitProjectResolve).mockResolvedValue({
      "/Users/alice/github/kaya": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya",
        branch: "main",
      },
    });
    const added = useStore.getState().addWorkspaceProject({
      name: "卡亚主项目",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
    });
    expect(added.ok).toBe(true);
    if (!added.ok) return;

    render(<AgentsSidebar />);
    const savedKey = `saved:${added.project.id}`;
    expect(screen.getByTestId(`project-group-${savedKey}`)).toHaveTextContent("卡亚主项目");
    expect(screen.getByTestId(`project-group-count-${savedKey}`)).toHaveTextContent("0");

    // Agent 上线后自动归入已保存项目
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running",
        excerpt: "",
        options: [],
      },
    ]);
    await waitFor(() => {
      expect(screen.getByTestId(`project-group-count-${savedKey}`)).toHaveTextContent("1");
    });

    // 删除已保存项目：需确认，不杀运行中的 Agent，Agent 退回自动分组
    const more = screen.getByTestId(`project-group-more-${savedKey}`);
    await userEvent.click(more);
    await userEvent.click(screen.getByTestId(`project-group-delete-${savedKey}`));
    expect(askConfirm).toHaveBeenCalledTimes(1);
    await waitFor(() => {
      expect(screen.queryByTestId(`project-group-${savedKey}`)).toBeNull();
    });
    const autoGroup = await screen.findByTestId("project-group-auto:git:github.com/yunhou/kaya");
    expect(autoGroup).toContainElement(screen.getByTestId("agents-sidebar-item-p1"));

    // Agent 退出后自动分组立即消失
    applyInteractionEvent({
      kind: "agent_exited",
      tab_id: "p1",
      agent_id: "claude-code",
      excerpt: "",
      options: [],
    });
    await waitFor(() => {
      expect(screen.queryByTestId("project-group-auto:git:github.com/yunhou/kaya")).toBeNull();
    });
  });

  it("codingMode=false 时隐藏空保存项目与创建/启动入口", () => {
    useStore.getState().addWorkspaceProject({
      name: "空项目",
      kind: "git",
      repoKey: "github.com/org/empty",
      repoUrl: "https://github.com/org/empty",
    });
    useStore.getState().setTerminalTabs([makeTab("p1", "/Users/alice/notes")]);
    useStore.setState({ codingMode: false, agentsSidebarOpen: true });
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
      },
    ]);

    render(<AgentsSidebar />);
    expect(screen.queryByTestId("agents-sidebar-add-project")).toBeNull();
    expect(screen.queryByText("空项目")).toBeNull();
    expect(screen.getByTestId("agents-sidebar-item-p1")).toBeVisible();
  });

  it("已保存 Git 项目下运行 2 个不同 worktree 的本机 Agent 不触发无限重渲染且记录全部目录", async () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "卡亚主项目",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
    });
    if (!added.ok) throw new Error("add failed");

    useStore.getState().setTerminalTabs([
      makeTab("p1", "/Users/alice/github/kaya"),
      makeTab("p2", "/Users/alice/github/kaya-feat"),
    ]);
    vi.mocked(gitProjectResolve).mockResolvedValue({
      "/Users/alice/github/kaya": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya",
        branch: "main",
      },
      "/Users/alice/github/kaya-feat": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya-feat",
        branch: "feat/two-wt",
      },
    });
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running",
        excerpt: "",
        options: [],
      },
      {
        tab_id: "p2",
        agent_id: "codex",
        display_name: "Codex",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);

    render(<AgentsSidebar />);
    const savedKey = `saved:${added.project.id}`;
    const group = await screen.findByTestId(`project-group-${savedKey}`);
    await waitFor(() => {
      expect(group).toContainElement(screen.getByTestId("agents-sidebar-item-p1"));
      expect(group).toContainElement(screen.getByTestId("agents-sidebar-item-p2"));
    });
    await waitFor(() => {
      const dirs = useStore.getState().workspaceProjects[0]?.knownDirs ?? [];
      expect(dirs).toContain("/Users/alice/github/kaya");
      expect(dirs).toContain("/Users/alice/github/kaya-feat");
    });
    // 关闭新建项目弹窗时焦点必须回到顶栏 + 触发按钮
    const addBtn = screen.getByTestId("agents-sidebar-add-project");
    await userEvent.click(addBtn);
    expect(screen.getByTestId("project-edit-dialog")).toBeInTheDocument();
    await userEvent.click(screen.getByTestId("project-edit-cancel"));
    expect(screen.queryByTestId("project-edit-dialog")).toBeNull();
    expect(document.activeElement).toBe(addBtn);
  });

  it("已保存 Git 项目下运行 17 个不同 worktree 的本机 Agent 不循环重渲染且 knownDirs 稳定收敛于 16 条", async () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "卡亚大仓",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
    });
    if (!added.ok) throw new Error("add failed");

    const count = 17;
    const tabs = Array.from({ length: count }, (_, i) =>
      makeTab(`p-${i}`, `/Users/alice/github/kaya-wt-${i}`),
    );
    const resolvedMap: Record<string, import("../../lib/tauri").GitDirIdentity> = {};
    const snapshot = Array.from({ length: count }, (_, i) => {
      const dir = `/Users/alice/github/kaya-wt-${i}`;
      resolvedMap[dir] = {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: dir,
        branch: `feat/wt-${i}`,
      };
      return {
        tab_id: `p-${i}`,
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running" as const,
        excerpt: "",
        options: [],
      };
    });

    useStore.getState().setTerminalTabs(tabs);
    vi.mocked(gitProjectResolve).mockResolvedValue(resolvedMap);
    applyAgentStatusSnapshot(snapshot);

    let storeUpdates = 0;
    const unsub = useStore.subscribe((next, prev) => {
      if (next.workspaceProjects !== prev.workspaceProjects) storeUpdates++;
    });

    try {
      render(<AgentsSidebar />);
      const savedKey = `saved:${added.project.id}`;
      const group = await screen.findByTestId(`project-group-${savedKey}`);
      await waitFor(() => {
        expect(screen.getByTestId(`project-group-count-${savedKey}`)).toHaveTextContent("17");
      });
      expect(group).toContainElement(screen.getByTestId("agents-sidebar-item-p-16"));
      await waitFor(() => {
        expect(useStore.getState().workspaceProjects[0]?.knownDirs).toHaveLength(16);
      });
      // 稳定不动点：仅写入一次 knownDirs，不发生 17→16 循环驱逐
      expect(storeUpdates).toBeLessThanOrEqual(2);
    } finally {
      unsub();
    }
  });

  it("统一 ObservationFeed 报告等待权限时，折叠项目头警示高亮、项目置顶排序与卡片态保持一致", async () => {
    const unknownFact = () => ({
      state: "unknown" as const,
      value: null,
      source: null,
      confidence: null,
      observed_at_ms: null,
      stale_after_ms: null,
      generation: null,
      health: "unknown" as const,
    });
    const prevImpl = invokeMock.getMockImplementation();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "agents_observation_feed_snapshot") {
        return {
          epoch: "obs-epoch-1",
          revision: "1",
          value: {
            device_id: "local",
            initialized: true,
            instances: [
              {
                pane_id: "p-obs-wait",
                session_id: "sess_p-obs-wait",
                agent_id: "codex",
                generation: "10:1",
                writer_registration: "w1",
                projection: {
                  identity: { agent_id: "codex", pane_id: "p-obs-wait", generation: "10:1" },
                  activity: {
                    effective_value: "waiting_permission",
                    native_activity: "waiting_permission",
                    screen_activity: "waiting",
                    source: "native_hook",
                    confidence: "observed",
                    observed_at_ms: 100,
                    health: "fresh",
                    conflict: false,
                  },
                  turn: "unknown",
                  pending: {
                    permission: { count: 1, state: "confirmed_pending", health: "fresh", observed_at_ms: 100 },
                    input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
                    conflict: false,
                  },
                  background: { known_count: 0, completeness: "unknown", health: "unknown", observed_at_ms: null },
                  runtime: { model: unknownFact(), thinking: unknownFact(), permission: unknownFact(), context: unknownFact() },
                  channel_health: { screen: "fresh", native_hook: "fresh" },
                },
                native: null,
              },
              {
                pane_id: "p-obs-run",
                session_id: "sess_p-obs-run",
                agent_id: "claude-code",
                generation: "20:1",
                writer_registration: "w2",
                projection: {
                  identity: { agent_id: "claude-code", pane_id: "p-obs-run", generation: "20:1" },
                  activity: {
                    effective_value: "running",
                    native_activity: "running",
                    screen_activity: "active",
                    source: "native_hook",
                    confidence: "observed",
                    observed_at_ms: 100,
                    health: "fresh",
                    conflict: false,
                  },
                  turn: "unknown",
                  pending: {
                    permission: { count: 0, state: "none", health: "fresh", observed_at_ms: 100 },
                    input: { count: 0, state: "none", health: "fresh", observed_at_ms: 100 },
                    conflict: false,
                  },
                  background: { known_count: 0, completeness: "unknown", health: "unknown", observed_at_ms: null },
                  runtime: { model: unknownFact(), thinking: unknownFact(), permission: unknownFact(), context: unknownFact() },
                  channel_health: { screen: "fresh", native_hook: "fresh" },
                },
                native: null,
              },
            ],
          },
        };
      }
      return prevImpl ? prevImpl(cmd, args) : undefined;
    });

    try {
      useStore.getState().setTerminalTabs([
        makeTab("p-obs-run", "/Users/alice/alpha"),
        makeTab("p-obs-wait", "/Users/alice/beta"),
      ]);
      // 刻意让 legacy state 与 ObservationFeed 相反：p-obs-run legacy=waiting，p-obs-wait legacy=running
      applyAgentStatusSnapshot([
        {
          tab_id: "p-obs-run",
          agent_id: "claude-code",
          display_name: "Claude Code",
          state: "waiting",
          excerpt: "",
          options: [],
        },
        {
          tab_id: "p-obs-wait",
          agent_id: "codex",
          display_name: "Codex",
          state: "running",
          excerpt: "",
          options: [],
        },
      ]);
      // 折叠 beta 组，验证折叠态项目头直接按 ObservationFeed 显示等待高亮
      useStore.getState().toggleAutoProjectCollapsed("auto:dir:/Users/alice/beta");

      render(<AgentsSidebar />);
      const betaGroup = await screen.findByTestId("project-group-auto:dir:/Users/alice/beta");
      const alphaGroup = await screen.findByTestId("project-group-auto:dir:/Users/alice/alpha");

      await waitFor(() => {
        expect(betaGroup.className).toContain("project-group--waiting");
        expect(screen.getByTestId("project-group-count-auto:dir:/Users/alice/beta").className).toContain(
          "project-group-count--waiting",
        );
        expect(alphaGroup.className).not.toContain("project-group--waiting");
      });
      // beta（ObservationFeed waiting）排在 alpha（ObservationFeed running）前面
      expect(betaGroup.compareDocumentPosition(alphaGroup) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
      // alpha 卡片按 ObservationFeed 为 running，不再保留旧 legacy waiting 边框类
      expect(screen.getByTestId("agents-sidebar-item-p-obs-run").className).toContain("agents-card--running");
    } finally {
      if (prevImpl) {
        invokeMock.mockImplementation(prevImpl);
      } else {
        invokeMock.mockReset();
      }
    }
  });

  it("空保存项目内「启动任务」按钮取消关闭后将键盘焦点归还原触发按钮", async () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "空项目",
      kind: "directory",
      directoryPath: "/Users/alice/empty-proj",
    });
    if (!added.ok) throw new Error("add failed");
    const savedKey = `saved:${added.project.id}`;

    render(<AgentsSidebar />);
    const emptyLaunchBtn = screen.getByTestId(`project-group-empty-launch-${savedKey}`);
    emptyLaunchBtn.focus();
    expect(document.activeElement).toBe(emptyLaunchBtn);

    await userEvent.click(emptyLaunchBtn);
    expect(await screen.findByTestId("project-launch-dialog")).toBeInTheDocument();

    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => {
      expect(screen.queryByTestId("project-launch-dialog")).toBeNull();
    });
    expect(document.activeElement).toBe(emptyLaunchBtn);
  });
});
