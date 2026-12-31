import { describe, expect, it } from "vitest";
import type { RunningAgentInfo } from "../runningAgents";
import type { GitDirIdentity } from "../tauri";
import type { WorkspaceProject } from "../store";
import {
  buildProjectGroups,
  isSameOrSubdir,
  normalizeDirPath,
  resolveAgentProjectName,
  resolveExplicitProjectName,
} from "../projectGroups";

function makeAgent(
  paneId: string,
  overrides: Partial<RunningAgentInfo> = {},
): RunningAgentInfo {
  return {
    paneId,
    agentId: "claude-code",
    displayName: "Claude Code",
    instanceId: `Claude Code #${overrides.instanceNumber ?? 1}`,
    instanceNumber: overrides.instanceNumber ?? 1,
    state: "running",
    excerpt: "",
    excerptSticky: false,
    options: [],
    seq: overrides.seq ?? 1,
    ...overrides,
  };
}

describe("normalizeDirPath & isSameOrSubdir", () => {
  it("归一化末尾斜杠、反斜杠与 Windows 盘符大小写", () => {
    expect(normalizeDirPath("/Users/alice/kaya///")).toBe("/Users/alice/kaya");
    expect(normalizeDirPath("/")).toBe("/");
    expect(normalizeDirPath("C:\\Work\\Kaya\\")).toBe("c:/work/kaya");
    expect(normalizeDirPath("c:/Work/Kaya")).toBe("c:/work/kaya");
    expect(isSameOrSubdir("/Users/alice/notes/sub", "/Users/alice/notes")).toBe(true);
    expect(isSameOrSubdir("/Users/alice/notes-other", "/Users/alice/notes")).toBe(false);
    expect(isSameOrSubdir("C:\\Notes\\Sub\\", "c:/notes")).toBe(true);
  });
});

describe("buildProjectGroups", () => {
  it("同仓库主目录、同级 worktree 与 .worktrees 子目录自动聚合为同一 Git 项目", () => {
    const a1 = makeAgent("p1", { seq: 1, instanceNumber: 1, state: "running" });
    const a2 = makeAgent("p2", {
      seq: 2,
      instanceNumber: 2,
      agentId: "codex",
      displayName: "Codex",
      instanceId: "Codex #2",
      state: "waiting",
    });
    const a3 = makeAgent("p3", { seq: 3, instanceNumber: 3, state: "idle" });

    const paneCwdById = new Map<string, string>([
      ["p1", "/Users/alice/github/kaya"],
      ["p2", "/Users/alice/github/kaya-project-list"],
      ["p3", "/Users/alice/github/kaya/.worktrees/fix-1"],
    ]);
    const gitByCwd = new Map<string, GitDirIdentity>([
      [
        "/Users/alice/github/kaya",
        {
          kind: "git_repo",
          repo_key: "github.com/yunhou/kaya",
          repo_name: "kaya",
          display_url: "https://github.com/yunhou/kaya",
          top_level: "/Users/alice/github/kaya",
          branch: "main",
        },
      ],
      [
        "/Users/alice/github/kaya-project-list",
        {
          kind: "git_repo",
          repo_key: "github.com/yunhou/kaya",
          repo_name: "kaya",
          display_url: "https://github.com/yunhou/kaya",
          top_level: "/Users/alice/github/kaya-project-list",
          branch: "feat/project-list",
        },
      ],
      [
        "/Users/alice/github/kaya/.worktrees/fix-1",
        {
          kind: "git_repo",
          repo_key: "github.com/yunhou/kaya",
          repo_name: "kaya",
          display_url: "https://github.com/yunhou/kaya",
          top_level: "/Users/alice/github/kaya/.worktrees/fix-1",
          branch: "fix/1",
        },
      ],
    ]);

    const groups = buildProjectGroups({
      agents: [a1, a2, a3],
      paneCwdById,
      gitByCwd,
      savedProjects: [],
      autoProjectCollapsed: {},
      codingMode: true,
    });

    expect(groups).toHaveLength(1);
    expect(groups[0]!.key).toBe("auto:git:github.com/yunhou/kaya");
    expect(groups[0]!.kind).toBe("git");
    expect(groups[0]!.saved).toBe(false);
    expect(groups[0]!.name).toBe("kaya");
    expect(groups[0]!.anyWaiting).toBe(true);
    // waiting 优先，其余按 seq
    expect(groups[0]!.agents.map((x) => x.agent.paneId)).toEqual(["p2", "p1", "p3"]);
    expect(groups[0]!.agents[0]!.branch).toBe("feat/project-list");
    expect(groups[0]!.agents[1]!.branch).toBe("main");
    expect(groups[0]!.localDirs).toEqual([
      "/Users/alice/github/kaya-project-list",
      "/Users/alice/github/kaya",
      "/Users/alice/github/kaya/.worktrees/fix-1",
    ]);
  });

  it("Git 仓库严格优先于已保存的父目录型项目（不被 ~/workspace 吞并）", () => {
    const savedParentDir: WorkspaceProject = {
      id: "prj-ws",
      name: "Workspace",
      kind: "directory",
      directoryPath: "/Users/alice/workspace",
      collapsed: false,
      createdAt: 1,
    };
    const gitAgent = makeAgent("p-git", { seq: 1 });
    const plainAgent = makeAgent("p-plain", { seq: 2, instanceNumber: 2 });

    const paneCwdById = new Map<string, string>([
      ["p-git", "/Users/alice/workspace/kaya"],
      ["p-plain", "/Users/alice/workspace/notes/sub"],
    ]);
    const gitByCwd = new Map<string, GitDirIdentity>([
      [
        "/Users/alice/workspace/kaya",
        {
          kind: "git_repo",
          repo_key: "github.com/yunhou/kaya",
          repo_name: "kaya",
          display_url: "https://github.com/yunhou/kaya",
          top_level: "/Users/alice/workspace/kaya",
          branch: "main",
        },
      ],
      [
        "/Users/alice/workspace/notes/sub",
        { kind: "directory", canonical_dir: "/Users/alice/workspace/notes/sub" },
      ],
    ]);

    const groups = buildProjectGroups({
      agents: [gitAgent, plainAgent],
      paneCwdById,
      gitByCwd,
      savedProjects: [savedParentDir],
      autoProjectCollapsed: {},
      codingMode: true,
    });

    expect(groups).toHaveLength(2);
    const wsGroup = groups.find((g) => g.savedProjectId === "prj-ws")!;
    const gitGroup = groups.find((g) => g.key === "auto:git:github.com/yunhou/kaya")!;
    expect(wsGroup.agents.map((x) => x.agent.paneId)).toEqual(["p-plain"]);
    expect(gitGroup.agents.map((x) => x.agent.paneId)).toEqual(["p-git"]);
  });

  it("无 remote 的 local_git 按 top_level 归为目录型项目并保留分支，非 git 目录各自独立", () => {
    const a1 = makeAgent("p1", { seq: 1 });
    const a2 = makeAgent("p2", { seq: 2, instanceNumber: 2 });
    const a3 = makeAgent("p3", { seq: 3, instanceNumber: 3 });

    const paneCwdById = new Map([
      ["p1", "/Users/alice/local-repo"],
      ["p2", "/Users/alice/local-repo/src"],
      ["p3", "/Users/alice/scratch"],
    ]);
    const gitByCwd = new Map<string, GitDirIdentity>([
      ["/Users/alice/local-repo", { kind: "local_git", top_level: "/Users/alice/local-repo", branch: "dev" }],
      ["/Users/alice/local-repo/src", { kind: "local_git", top_level: "/Users/alice/local-repo", branch: "dev" }],
      ["/Users/alice/scratch", { kind: "directory", canonical_dir: "/Users/alice/scratch" }],
    ]);

    const groups = buildProjectGroups({
      agents: [a1, a2, a3],
      paneCwdById,
      gitByCwd,
      savedProjects: [],
      autoProjectCollapsed: {},
      codingMode: true,
    });

    expect(groups).toHaveLength(2);
    expect(groups[0]!.kind).toBe("directory");
    expect(groups[0]!.name).toBe("local-repo");
    expect(groups[0]!.agents.map((x) => x.agent.paneId)).toEqual(["p1", "p2"]);
    expect(groups[0]!.agents[0]!.branch).toBe("dev");
    expect(groups[1]!.name).toBe("scratch");
    expect(groups[1]!.agents.map((x) => x.agent.paneId)).toEqual(["p3"]);
  });

  it("跨机远端实例：带 repoKey 与本机同仓库合并；无 repoKey 按 deviceId + cwd 隔离", () => {
    const localSameRepo = makeAgent("p-local-git", { seq: 1 });
    const remoteSameRepo = makeAgent("remote:devA:p1", {
      seq: 2,
      instanceNumber: 2,
      origin: { deviceId: "devA", deviceName: "Mac Studio" },
      cwd: "/Users/bob/kaya",
      repoKey: "github.com/yunhou/kaya",
      gitBranch: "feat/remote",
    });
    const localSamePath = makeAgent("p-local-dir", { seq: 3, instanceNumber: 3 });
    const remoteSamePath = makeAgent("remote:devA:p2", {
      seq: 4,
      instanceNumber: 4,
      origin: { deviceId: "devA", deviceName: "Mac Studio" },
      cwd: "/Users/alice/app",
    });

    const paneCwdById = new Map([
      ["p-local-git", "/Users/alice/kaya"],
      ["p-local-dir", "/Users/alice/app"],
    ]);
    const gitByCwd = new Map<string, GitDirIdentity>([
      [
        "/Users/alice/kaya",
        {
          kind: "git_repo",
          repo_key: "github.com/yunhou/kaya",
          repo_name: "kaya",
          display_url: "https://github.com/yunhou/kaya",
          top_level: "/Users/alice/kaya",
          branch: "main",
        },
      ],
      ["/Users/alice/app", { kind: "directory", canonical_dir: "/Users/alice/app" }],
    ]);

    const groups = buildProjectGroups({
      agents: [localSameRepo, remoteSameRepo, localSamePath, remoteSamePath],
      paneCwdById,
      gitByCwd,
      savedProjects: [],
      autoProjectCollapsed: {},
      codingMode: true,
    });

    expect(groups).toHaveLength(3);
    const gitGroup = groups.find((g) => g.repoKey === "github.com/yunhou/kaya")!;
    expect(gitGroup.agents.map((x) => x.agent.paneId)).toEqual(["p-local-git", "remote:devA:p1"]);
    expect(gitGroup.agents[1]!.branch).toBe("feat/remote");

    const localDirGroup = groups.find((g) => g.kind === "directory" && g.name === "app")!;
    const remoteDirGroup = groups.find((g) => g.kind === "remote_directory" && g.name === "app")!;
    expect(localDirGroup.agents.map((x) => x.agent.paneId)).toEqual(["p-local-dir"]);
    expect(remoteDirGroup.agents.map((x) => x.agent.paneId)).toEqual(["remote:devA:p2"]);
    expect(remoteDirGroup.deviceName).toBe("Mac Studio");
  });

  it("排序规则：含 waiting 置顶 → 活跃已保存项目 → 活跃自动项目 → 0 任务已保存项目；codingMode=false 隐藏空保存项目", () => {
    const savedEmpty: WorkspaceProject = {
      id: "prj-empty",
      name: "Empty Saved",
      kind: "git",
      repoKey: "github.com/org/empty",
      repoUrl: "https://github.com/org/empty",
      collapsed: false,
      createdAt: 1,
    };
    const savedActive: WorkspaceProject = {
      id: "prj-active",
      name: "Saved Active",
      kind: "git",
      repoKey: "github.com/org/active",
      repoUrl: "https://github.com/org/active",
      collapsed: false,
      createdAt: 2,
    };
    const aAutoRunning = makeAgent("p-auto-run", { seq: 1 });
    const aSavedRunning = makeAgent("p-saved-run", { seq: 2, instanceNumber: 2 });
    const aAutoWaiting = makeAgent("p-auto-wait", { seq: 3, instanceNumber: 3, state: "waiting" });

    const paneCwdById = new Map([
      ["p-auto-run", "/work/auto-run"],
      ["p-saved-run", "/work/active"],
      ["p-auto-wait", "/work/auto-wait"],
    ]);
    const gitByCwd = new Map<string, GitDirIdentity>([
      [
        "/work/active",
        {
          kind: "git_repo",
          repo_key: "github.com/org/active",
          repo_name: "active",
          display_url: "https://github.com/org/active",
          top_level: "/work/active",
          branch: "main",
        },
      ],
    ]);

    const groups = buildProjectGroups({
      agents: [aAutoRunning, aSavedRunning, aAutoWaiting],
      paneCwdById,
      gitByCwd,
      savedProjects: [savedEmpty, savedActive],
      autoProjectCollapsed: {},
      codingMode: true,
    });

    expect(groups.map((g) => g.name)).toEqual([
      "auto-wait",
      "Saved Active",
      "auto-run",
      "Empty Saved",
    ]);

    const nonCodingGroups = buildProjectGroups({
      agents: [aSavedRunning],
      paneCwdById,
      gitByCwd,
      savedProjects: [savedEmpty, savedActive],
      autoProjectCollapsed: {},
      codingMode: false,
    });
    expect(nonCodingGroups.map((g) => g.name)).toEqual(["Saved Active"]);
  });

  it("resolveAgentProjectName 返回自定义项目名或自动归属项目名", () => {
    const saved: WorkspaceProject = {
      id: "p1",
      name: "卡亚",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      collapsed: false,
      createdAt: 1,
    };
    const gitByCwd = new Map<string, GitDirIdentity>([
      [
        "/work/kaya-branch",
        {
          kind: "git_repo",
          repo_key: "github.com/yunhou/kaya",
          repo_name: "kaya",
          display_url: "https://github.com/yunhou/kaya",
          top_level: "/work/kaya-branch",
          branch: "feat",
        },
      ],
    ]);
    expect(
      resolveAgentProjectName(makeAgent("pane-1"), "/work/kaya-branch", [saved], gitByCwd),
    ).toBe("卡亚");
    expect(
      resolveAgentProjectName(makeAgent("pane-1"), "/work/kaya-branch", [], gitByCwd),
    ).toBe("kaya");
    expect(
      resolveAgentProjectName(makeAgent("pane-2"), "/work/plain-dir", [saved], gitByCwd),
    ).toBe("plain-dir");

    // 两级过滤：resolveExplicitProjectName 仅对已保存项目或 Git 仓库返回项目名，普通未保存目录返回空串
    expect(
      resolveExplicitProjectName(makeAgent("pane-1"), "/work/kaya-branch", [saved], gitByCwd),
    ).toBe("卡亚");
    expect(
      resolveExplicitProjectName(makeAgent("pane-1"), "/work/kaya-branch", [], gitByCwd),
    ).toBe("kaya");
    expect(
      resolveExplicitProjectName(makeAgent("pane-2"), "/work/plain-dir", [saved], gitByCwd),
    ).toBe("");
  });

  it("Windows verbatim 前缀（\\\\?\\C:\\ 与 \\\\?\\UNC\\）正确归一化，跨设备无 remote 同名目录两两隔离", () => {
    expect(normalizeDirPath("\\\\?\\C:\\Users\\Alice\\Repo\\")).toBe("c:/users/alice/repo");
    expect(normalizeDirPath("\\\\?\\UNC\\server\\share\\repo\\")).toBe("//server/share/repo");
    expect(normalizeDirPath("\\\\FileServer\\Shared\\SubDir\\")).toBe("//fileserver/shared/SubDir");
    expect(normalizeDirPath("\\\\?\\UNC\\FileServer\\Shared\\SubDir\\")).toBe(
      normalizeDirPath("//fileserver/shared/SubDir"),
    );
    expect(isSameOrSubdir("C:\\Users\\Alice\\Repo\\sub", "\\\\?\\C:\\Users\\Alice\\Repo")).toBe(
      true,
    );

    const rA = makeAgent("remote:devA:p1", {
      origin: { deviceId: "devA", deviceName: "Mac A" },
      cwd: "/Users/alice/app",
    });
    const rB = makeAgent("remote:devB:p1", {
      origin: { deviceId: "devB", deviceName: "Mac B" },
      cwd: "/Users/alice/app",
    });
    const groups = buildProjectGroups({
      agents: [rA, rB],
      paneCwdById: new Map(),
      gitByCwd: new Map(),
      savedProjects: [],
      autoProjectCollapsed: {},
      codingMode: true,
    });
    expect(groups).toHaveLength(2);
    expect(groups.map((g) => g.key).sort()).toEqual([
      "auto:remote-dir:devA:/Users/alice/app",
      "auto:remote-dir:devB:/Users/alice/app",
    ]);
  });

  it("非 ASCII 仓库规范编码 repo_key 跨本机与远端归组，并还原可读项目展示名", () => {
    const repoKey = "git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C";
    const remoteAgent = makeAgent("remote:devA:p-zh", {
      origin: { deviceId: "devA", deviceName: "Mac Studio" },
      repoKey,
      gitBranch: "main",
      cwd: "/work/zh-repo",
    });
    const groups = buildProjectGroups({
      agents: [remoteAgent],
      paneCwdById: new Map(),
      gitByCwd: new Map(),
      savedProjects: [],
      autoProjectCollapsed: {},
      codingMode: true,
    });
    expect(groups).toHaveLength(1);
    expect(groups[0]!.repoKey).toBe(repoKey);
    expect(groups[0]!.name).toBe("界界");
  });

  it("启用 ObservationFeed 时按 observedWaitingByPane 驱动本机分组 waiting 警示与置顶排序，不覆盖远端实例", () => {
    const localLegacyRunning = makeAgent("p-obs-wait", { seq: 2, state: "running" });
    const localLegacyWaiting = makeAgent("p-obs-run", { seq: 1, state: "waiting" });
    const remoteWaiting = makeAgent("remote:devA:p1", {
      seq: 3,
      state: "waiting",
      origin: { deviceId: "devA", deviceName: "Mac Studio" },
      cwd: "/work/remote-app",
    });

    const groups = buildProjectGroups({
      agents: [localLegacyWaiting, localLegacyRunning, remoteWaiting],
      paneCwdById: new Map([
        ["p-obs-wait", "/work/obs-wait"],
        ["p-obs-run", "/work/obs-run"],
      ]),
      gitByCwd: new Map(),
      savedProjects: [],
      autoProjectCollapsed: {},
      codingMode: true,
      observedWaitingByPane: new Map([
        ["p-obs-wait", true],
        ["p-obs-run", false],
        ["remote:devA:p1", false],
      ]),
    });

    // p-obs-wait（seq 2）经 ObservationFeed 判为 waiting 置顶于第一，remoteWaiting（seq 3）保持 waiting 排第二，
    // p-obs-run（虽 legacy=waiting，但 ObservationFeed=false）不再标 waiting 且排在最后。
    expect(groups.map((g) => g.name)).toEqual(["obs-wait", "remote-app", "obs-run"]);
    expect(groups.map((g) => g.anyWaiting)).toEqual([true, true, false]);
  });
});
