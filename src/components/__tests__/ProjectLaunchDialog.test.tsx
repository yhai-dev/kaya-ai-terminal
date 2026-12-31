import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return {
    ...actual,
    gitProjectWorktrees: vi.fn(),
    gitProjectResolve: vi.fn(),
    validateDir: vi.fn(),
    getHomeDir: vi.fn().mockResolvedValue("/Users/alice"),
  };
});

vi.mock("../../lib/cwdUtil", async () => {
  const actual = await vi.importActual<typeof import("../../lib/cwdUtil")>("../../lib/cwdUtil");
  return {
    ...actual,
    resolveHome: vi.fn().mockResolvedValue("/Users/alice"),
  };
});

vi.mock("../../lib/agents", async () => {
  const actual = await vi.importActual<typeof import("../../lib/agents")>("../../lib/agents");
  return {
    ...actual,
    agentsList: vi.fn(),
  };
});

vi.mock("../../lib/agentLaunch", () => ({
  launchInNewTab: vi.fn(),
}));

import { gitProjectResolve, gitProjectWorktrees, validateDir } from "../../lib/tauri";
import { agentsList } from "../../lib/agents";
import { launchInNewTab } from "../../lib/agentLaunch";
import { useStore } from "../../lib/store";
import type { ProjectGroup } from "../../lib/projectGroups";
import { ProjectLaunchDialog } from "../ProjectLaunchDialog";

const READY_AGENTS = {
  agents: [
    {
      id: "claude-code",
      display_name: "Claude Code",
      installed: true,
      launch_command: "claude",
      launch_readiness: "ready" as const,
      kind: "cli",
      methods: [],
    },
    {
      id: "codex",
      display_name: "Codex",
      installed: true,
      launch_command: "codex",
      launch_readiness: "ready" as const,
      kind: "cli",
      methods: [],
    },
  ],
};

describe("ProjectLaunchDialog", () => {
  beforeEach(() => {
    useStore.setState({
      workspaceProjects: [],
      viewMode: "split",
    });
    vi.mocked(gitProjectWorktrees).mockReset().mockResolvedValue([]);
    vi.mocked(gitProjectResolve).mockReset().mockResolvedValue({});
    vi.mocked(validateDir)
      .mockReset()
      .mockResolvedValue({ exists: true, is_dir: true, writable: true });
    vi.mocked(agentsList).mockReset().mockResolvedValue(READY_AGENTS as never);
    vi.mocked(launchInNewTab)
      .mockReset()
      .mockImplementation(async (_agentId, createTabFn, cwd) => {
        await createTabFn({ cwd });
        return { state: "queued", tabId: "tab-new", paneId: "pane-new" };
      });
  });

  it("聚合 worktree 候选并在 chat-focused 下启动前自动切为 split", async () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "卡亚",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      knownDirs: ["/Users/alice/github/kaya"],
    });
    if (!added.ok) throw new Error("setup failed");
    useStore.setState({ viewMode: "chat-focused" });

    vi.mocked(gitProjectWorktrees).mockResolvedValue([
      { path: "/Users/alice/github/kaya", branch: "main", is_main: true },
      { path: "/Users/alice/github/kaya-project-list", branch: "feat/project-list", is_main: false },
    ]);
    vi.mocked(gitProjectResolve).mockResolvedValue({
      "/Users/alice/github/kaya-project-list": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya-project-list",
        branch: "feat/project-list",
      },
    });

    const group: ProjectGroup = {
      key: `saved:${added.project.id}`,
      savedProjectId: added.project.id,
      saved: true,
      kind: "git",
      name: "卡亚",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: ["/Users/alice/github/kaya"],
    };

    const createTab = vi.fn();
    const onClose = vi.fn();
    render(<ProjectLaunchDialog group={group} createTab={createTab} onClose={onClose} />);

    const wtRadio = await screen.findByTestId(
      "project-launch-dir-/Users/alice/github/kaya-project-list",
    );
    await userEvent.click(wtRadio);
    await userEvent.selectOptions(screen.getByTestId("project-launch-agent"), "codex");
    await userEvent.click(screen.getByTestId("project-launch-submit"));

    await waitFor(() => expect(launchInNewTab).toHaveBeenCalledTimes(1));
    expect(useStore.getState().viewMode).toBe("split");
    expect(launchInNewTab).toHaveBeenCalledWith(
      "codex",
      expect.any(Function),
      "/Users/alice/github/kaya-project-list",
    );
    expect(createTab).toHaveBeenCalledWith({
      cwd: "/Users/alice/github/kaya-project-list",
    });
    expect(useStore.getState().workspaceProjects[0]!.knownDirs?.[0]).toBe(
      "/Users/alice/github/kaya-project-list",
    );
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("Git 项目手填属于其他仓库的目录时拦截启动，不污染 knownDirs", async () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "卡亚",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
    });
    if (!added.ok) throw new Error("setup failed");

    vi.mocked(gitProjectResolve).mockResolvedValue({
      "/Users/alice/github/other-repo": {
        kind: "git_repo",
        repo_key: "github.com/someone/other-repo",
        repo_name: "other-repo",
        display_url: "https://github.com/someone/other-repo",
        top_level: "/Users/alice/github/other-repo",
        branch: "main",
      },
    });

    const group: ProjectGroup = {
      key: `saved:${added.project.id}`,
      savedProjectId: added.project.id,
      saved: true,
      kind: "git",
      name: "卡亚",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: [],
    };

    const onClose = vi.fn();
    render(<ProjectLaunchDialog group={group} createTab={vi.fn()} onClose={onClose} />);

    const customInput = await screen.findByTestId("project-launch-custom-dir");
    await userEvent.type(customInput, "/Users/alice/github/other-repo");
    await userEvent.click(screen.getByTestId("project-launch-submit"));

    const err = await screen.findByTestId("project-launch-error");
    expect(err).toHaveTextContent("github.com/someone/other-repo");
    expect(launchInNewTab).not.toHaveBeenCalled();
    expect(useStore.getState().workspaceProjects[0]!.knownDirs).toBeUndefined();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("目录项目校验后端规范路径，拦截越界、.. 穿越、符号链接逃逸、嵌套 Git 与解析未知/失败", async () => {
    const group: ProjectGroup = {
      key: "auto:dir:/Users/alice/notes",
      saved: false,
      kind: "directory",
      name: "notes",
      directoryPath: "/Users/alice/notes",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: ["/Users/alice/notes"],
    };

    // 1) `..` 路径逃逸：后端 canonicalize 解析到 /Users/alice/secret，必须拦截
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/../secret": {
        kind: "directory",
        canonical_dir: "/Users/alice/secret",
      },
      "/Users/alice/notes": {
        kind: "directory",
        canonical_dir: "/Users/alice/notes",
      },
    });
    const r1 = render(<ProjectLaunchDialog group={group} createTab={vi.fn()} onClose={vi.fn()} />);
    await userEvent.click(await screen.findByTestId("project-launch-dir-custom"));
    fireEvent.change(screen.getByTestId("project-launch-custom-dir"), {
      target: { value: "/Users/alice/notes/../secret" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();

    // 2) 符号链接逃逸：表面在 notes 下，后端 canonicalize 解析到 /etc，必须拦截
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/escape-link": {
        kind: "directory",
        canonical_dir: "/etc",
      },
      "/Users/alice/notes": {
        kind: "directory",
        canonical_dir: "/Users/alice/notes",
      },
    });
    fireEvent.change(screen.getByTestId("project-launch-custom-dir"), {
      target: { value: "/Users/alice/notes/escape-link" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();

    // 3) 嵌套 Git 仓库：必须拦截并展示实际 repo_key
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/sub-repo": {
        kind: "git_repo",
        repo_key: "github.com/org/nested",
        repo_name: "nested",
        display_url: "https://github.com/org/nested",
        top_level: "/Users/alice/notes/sub-repo",
        branch: "main",
      },
      "/Users/alice/notes": {
        kind: "directory",
        canonical_dir: "/Users/alice/notes",
      },
    });
    fireEvent.change(screen.getByTestId("project-launch-custom-dir"), {
      target: { value: "/Users/alice/notes/sub-repo" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toHaveTextContent(
      "github.com/org/nested",
    );
    expect(launchInNewTab).not.toHaveBeenCalled();

    // 4) Git 解析 IPC 失败 / 缺项 / unavailable / local_git 缺少 canonical_dir：必须 fail-closed 拒绝启动
    vi.mocked(gitProjectResolve).mockRejectedValueOnce(new Error("ipc boom"));
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();

    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/sub-repo": { kind: "unavailable" },
      "/Users/alice/notes": { kind: "directory", canonical_dir: "/Users/alice/notes" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();

    // 根目录自身在 remote 探测失败/超时/超限时返回 unavailable，同样必须 fail-closed 拦截
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/sub-repo": {
        kind: "directory",
        canonical_dir: "/Users/alice/notes/sub-repo",
      },
      "/Users/alice/notes": { kind: "unavailable" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();

    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/sub-repo": { kind: "local_git", top_level: "/Users/alice/notes" },
      "/Users/alice/notes": { kind: "local_git", top_level: "/Users/alice/notes" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();

    // 5) 合法子目录：使用后端规范路径通过并启动
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/notes/sub/./nested": {
        kind: "directory",
        canonical_dir: "/Users/alice/notes/sub/nested",
      },
      "/Users/alice/notes": {
        kind: "directory",
        canonical_dir: "/Users/alice/notes",
      },
    });
    fireEvent.change(screen.getByTestId("project-launch-custom-dir"), {
      target: { value: "/Users/alice/notes/sub/./nested" },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    await waitFor(() => expect(launchInNewTab).toHaveBeenCalledTimes(1));
    expect(launchInNewTab).toHaveBeenCalledWith(
      "claude-code",
      expect.any(Function),
      "/Users/alice/notes/sub/nested",
    );
    r1.unmount();
  });

  it("已有候选目录（非手填）在启动前也会 force 重验 Git 归属：换仓库或被替换时拦截启动", async () => {
    const group: ProjectGroup = {
      key: "saved:prj-cand",
      savedProjectId: "prj-cand",
      saved: true,
      kind: "git",
      name: "卡亚",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: ["/Users/alice/github/kaya-old-wt"],
    };

    // 历史 knownDirs 的 remote 已被改到其他仓库
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/github/kaya-old-wt": {
        kind: "git_repo",
        repo_key: "github.com/other/hijacked",
        repo_name: "hijacked",
        display_url: "https://github.com/other/hijacked",
        top_level: "/Users/alice/github/kaya-old-wt",
        branch: "main",
      },
    });

    const onClose = vi.fn();
    render(<ProjectLaunchDialog group={group} createTab={vi.fn()} onClose={onClose} />);
    await screen.findByTestId("project-launch-dir-/Users/alice/github/kaya-old-wt");
    await userEvent.click(screen.getByTestId("project-launch-submit"));

    expect(await screen.findByTestId("project-launch-error")).toHaveTextContent(
      "github.com/other/hijacked",
    );
    expect(gitProjectResolve).toHaveBeenCalledWith(["/Users/alice/github/kaya-old-wt"], {
      force: true,
    });
    expect(launchInNewTab).not.toHaveBeenCalled();

    // 历史路径被替换成普通非 Git 目录时同样拦截
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/github/kaya-old-wt": {
        kind: "directory",
        canonical_dir: "/Users/alice/github/kaya-old-wt",
      },
    });
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    expect(await screen.findByTestId("project-launch-error")).toBeVisible();
    expect(launchInNewTab).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("首个已知目录失效时回退探测后续目录 worktree，且启动 unavailable 时不切出 chat-focused", async () => {
    useStore.setState({ viewMode: "chat-focused" });
    vi.mocked(gitProjectWorktrees)
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([
        { path: "/Users/alice/github/kaya", branch: "main", is_main: true },
        { path: "/Users/alice/github/kaya-wt", branch: "feat/x", is_main: false },
      ]);
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/github/kaya-wt": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya-wt",
        branch: "feat/x",
      },
    });
    vi.mocked(launchInNewTab).mockResolvedValueOnce({
      state: "unavailable",
      reason: "not_installed",
    });

    const group: ProjectGroup = {
      key: "saved:prj-1",
      savedProjectId: "prj-1",
      saved: true,
      kind: "git",
      name: "卡亚",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: ["/Users/alice/github/deleted-wt", "/Users/alice/github/kaya"],
    };

    const onClose = vi.fn();
    render(<ProjectLaunchDialog group={group} createTab={vi.fn()} onClose={onClose} />);

    expect(await screen.findByTestId("project-launch-dir-/Users/alice/github/kaya-wt")).toBeInTheDocument();
    await userEvent.click(screen.getByTestId("project-launch-dir-/Users/alice/github/kaya-wt"));
    await userEvent.click(screen.getByTestId("project-launch-submit"));

    await waitFor(() => expect(launchInNewTab).toHaveBeenCalledTimes(1));
    // launchInNewTab 返回 unavailable 未调 createTab，因此 viewMode 必须保持 chat-focused
    expect(useStore.getState().viewMode).toBe("chat-focused");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("首目录失效且回退命中存活 worktree 时自动切到首个存活 worktree，并兼容 Windows 分隔符初始选中", async () => {
    // 1) localDirs[0] 失效，回退扫描命中 localDirs[1] worktree，默认选中应自动切到 found[0]
    vi.mocked(gitProjectWorktrees)
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([
        { path: "/Users/alice/github/kaya", branch: "main", is_main: true },
        { path: "/Users/alice/github/kaya-wt", branch: "feat/x", is_main: false },
      ]);
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/Users/alice/github/kaya": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya",
        branch: "main",
      },
    });
    const deadFirstGroup: ProjectGroup = {
      key: "saved:prj-dead-first",
      savedProjectId: "prj-dead-first",
      saved: true,
      kind: "git",
      name: "卡亚",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: ["/Users/alice/github/deleted-wt", "/Users/alice/github/kaya"],
    };
    const r1 = render(<ProjectLaunchDialog group={deadFirstGroup} createTab={vi.fn()} onClose={vi.fn()} />);
    const recoveredRadio = await screen.findByTestId("project-launch-dir-/Users/alice/github/kaya");
    await waitFor(() => expect(recoveredRadio).toBeChecked());
    await userEvent.click(screen.getByTestId("project-launch-submit"));
    await waitFor(() => expect(launchInNewTab).toHaveBeenCalledTimes(1));
    expect(launchInNewTab).toHaveBeenLastCalledWith(
      "claude-code",
      expect.any(Function),
      "/Users/alice/github/kaya",
    );
    r1.unmount();

    // 2) Windows 路径分隔符/大小写不一致时仍命中对应候选单选框
    vi.mocked(gitProjectWorktrees).mockResolvedValueOnce([
      { path: "C:/Work/Repo", branch: "main", is_main: true },
    ]);
    const winGroup: ProjectGroup = {
      key: "saved:prj-win",
      savedProjectId: "prj-win",
      saved: true,
      kind: "git",
      name: "WinRepo",
      repoKey: "github.com/org/winrepo",
      repoUrl: "https://github.com/org/winrepo",
      collapsed: false,
      anyWaiting: false,
      agents: [],
      localDirs: ["c:\\work\\repo"],
    };
    render(<ProjectLaunchDialog group={winGroup} createTab={vi.fn()} onClose={vi.fn()} />);
    const winRadio = await screen.findByTestId("project-launch-dir-C:/Work/Repo");
    await waitFor(() => expect(winRadio).toBeChecked());
  });
});
