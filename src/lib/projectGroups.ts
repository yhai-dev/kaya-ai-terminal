// 项目维度 Agent 归组与排序纯函数引擎（2026-11-30）。
// 输入：运行中 Agent 列表、本机 pane cwd 映射、Git 身份缓存、用户已保存项目与折叠态。
// 输出：按项目层级聚合后的确定性分组列表，供 AgentsSidebar / Composer / PendingDecisionsDrawer 共用。

import type { RunningAgentInfo } from "./runningAgents";
import type { WorkspaceProject } from "./store";
import type { GitDirIdentity } from "./tauri";
import { normalizeDirPath } from "./dirPath";

export { normalizeDirPath };

export type ProjectGroupKind = "git" | "directory" | "remote_directory" | "ungrouped";

export interface ProjectAgentItem {
  agent: RunningAgentInfo;
  cwd?: string;
  branch?: string;
  topLevel?: string;
  projectName: string;
}

export interface ProjectGroup {
  key: string;
  savedProjectId?: string;
  saved: boolean;
  kind: ProjectGroupKind;
  name: string;
  repoKey?: string;
  repoUrl?: string;
  directoryPath?: string;
  deviceName?: string;
  collapsed: boolean;
  anyWaiting: boolean;
  agents: ProjectAgentItem[];
  /** 仅本机有效工作目录（去重，供项目快捷启动弹窗与 worktree 探测播种）。 */
  localDirs: string[];
}

export interface BuildProjectGroupsInput {
  agents: readonly RunningAgentInfo[];
  paneCwdById: ReadonlyMap<string, string>;
  gitByCwd: ReadonlyMap<string, GitDirIdentity>;
  savedProjects: readonly WorkspaceProject[];
  autoProjectCollapsed: Readonly<Record<string, boolean>>;
  codingMode: boolean;
  ungroupedLabel?: string;
  /** 启用统一 ObservationFeed 时，由主状态投影派生的本机 pane 等待态覆盖表（不覆盖远端或 AGY）。 */
  observedWaitingByPane?: ReadonlyMap<string, boolean>;
}


/** 组件级前缀判定：candidate 等于 root 或位于 root 的子目录下。
 *  `/Users/a/notes-other` 绝不命中 `/Users/a/notes`。 */
export function isSameOrSubdir(candidate: string, root: string): boolean {
  const c = normalizeDirPath(candidate);
  const r = normalizeDirPath(root);
  if (!c || !r) return false;
  if (c === r) return true;
  const prefix = r.endsWith("/") ? r : `${r}/`;
  return c.startsWith(prefix);
}

function pathSegmentDepth(normalized: string): number {
  return normalized.split("/").filter(Boolean).length;
}

export function dirBasename(raw: string): string {
  const cleaned = raw.trim().replace(/\\/g, "/").replace(/\/+$/, "");
  if (!cleaned) return raw.trim();
  const idx = cleaned.lastIndexOf("/");
  return idx >= 0 && idx < cleaned.length - 1 ? cleaned.slice(idx + 1) : cleaned;
}

function repoNameFromKey(repoKey: string): string {
  const clean = repoKey.trim().replace(/\/+$/, "");
  const idx = clean.lastIndexOf("/");
  const last = idx >= 0 && idx < clean.length - 1 ? clean.slice(idx + 1) : clean;
  try {
    return decodeURIComponent(last);
  } catch {
    return last;
  }
}

function isAgentWaiting(
  agent: RunningAgentInfo,
  observedWaitingByPane?: ReadonlyMap<string, boolean>,
): boolean {
  if (!agent.origin && observedWaitingByPane?.has(agent.paneId)) {
    return Boolean(observedWaitingByPane.get(agent.paneId));
  }
  return agent.state === "waiting" || agent.agyState === "waiting";
}

interface ResolvedAgentPlacement {
  groupKey: string;
  savedProject?: WorkspaceProject;
  kind: ProjectGroupKind;
  name: string;
  repoKey?: string;
  repoUrl?: string;
  directoryPath?: string;
  deviceName?: string;
  cwd?: string;
  branch?: string;
  topLevel?: string;
  localDir?: string;
}

function matchSavedDirectoryProject(
  effectiveDir: string,
  savedDirProjects: readonly WorkspaceProject[],
): WorkspaceProject | undefined {
  let best: WorkspaceProject | undefined;
  let bestDepth = -1;
  for (const project of savedDirProjects) {
    if (!project.directoryPath) continue;
    if (isSameOrSubdir(effectiveDir, project.directoryPath)) {
      const depth = pathSegmentDepth(normalizeDirPath(project.directoryPath));
      if (depth > bestDepth) {
        best = project;
        bestDepth = depth;
      }
    }
  }
  return best;
}

function resolvePlacement(
  agent: RunningAgentInfo | undefined,
  paneCwd: string | undefined,
  gitByCwd: ReadonlyMap<string, GitDirIdentity>,
  savedGitByKey: ReadonlyMap<string, WorkspaceProject>,
  savedDirProjects: readonly WorkspaceProject[],
  ungroupedLabel: string,
): ResolvedAgentPlacement {
  // 1. 远端实例
  if (agent?.origin) {
    const repoKey = agent.repoKey?.trim() || "";
    const branch = agent.gitBranch?.trim() || undefined;
    const cwd = agent.cwd?.trim() || undefined;
    if (repoKey) {
      const saved = savedGitByKey.get(repoKey);
      if (saved) {
        return {
          groupKey: `saved:${saved.id}`,
          savedProject: saved,
          kind: "git",
          name: saved.name,
          repoKey: saved.repoKey ?? repoKey,
          repoUrl: saved.repoUrl ?? `https://${repoKey}`,
          cwd,
          branch,
        };
      }
      return {
        groupKey: `auto:git:${repoKey}`,
        kind: "git",
        name: repoNameFromKey(repoKey),
        repoKey,
        repoUrl: `https://${repoKey}`,
        cwd,
        branch,
      };
    }
    if (cwd) {
      const dirKey = normalizeDirPath(cwd);
      return {
        groupKey: `auto:remote-dir:${agent.origin.deviceId}:${dirKey}`,
        kind: "remote_directory",
        name: dirBasename(cwd),
        directoryPath: cwd,
        deviceName: agent.origin.deviceName,
        cwd,
        branch,
      };
    }
    return {
      groupKey: "auto:ungrouped",
      kind: "ungrouped",
      name: ungroupedLabel,
      branch,
    };
  }

  // 2. 本机实例
  const cwd = paneCwd?.trim() || undefined;
  const git = cwd ? gitByCwd.get(cwd) : undefined;

  if (git && git.kind === "git_repo") {
    // Git 仓库严格优先于已保存目录项目，绝不被父目录项目吞并。
    const saved = savedGitByKey.get(git.repo_key);
    if (saved) {
      return {
        groupKey: `saved:${saved.id}`,
        savedProject: saved,
        kind: "git",
        name: saved.name,
        repoKey: saved.repoKey ?? git.repo_key,
        repoUrl: saved.repoUrl ?? git.display_url,
        cwd,
        branch: git.branch,
        topLevel: git.top_level,
        localDir: git.top_level || cwd,
      };
    }
    return {
      groupKey: `auto:git:${git.repo_key}`,
      kind: "git",
      name: git.repo_name || repoNameFromKey(git.repo_key),
      repoKey: git.repo_key,
      repoUrl: git.display_url,
      cwd,
      branch: git.branch,
      topLevel: git.top_level,
      localDir: git.top_level || cwd,
    };
  }

  const effectiveDir =
    git?.kind === "local_git"
      ? git.top_level
      : git?.kind === "directory"
        ? git.canonical_dir
        : cwd;
  const branch = git?.kind === "local_git" ? git.branch : undefined;
  const topLevel = git?.kind === "local_git" ? git.top_level : undefined;

  if (effectiveDir) {
    const savedDir = matchSavedDirectoryProject(effectiveDir, savedDirProjects);
    if (savedDir) {
      return {
        groupKey: `saved:${savedDir.id}`,
        savedProject: savedDir,
        kind: "directory",
        name: savedDir.name,
        directoryPath: savedDir.directoryPath ?? effectiveDir,
        cwd,
        branch,
        topLevel,
        localDir: effectiveDir,
      };
    }
    const dirKey = normalizeDirPath(effectiveDir);
    return {
      groupKey: `auto:dir:${dirKey}`,
      kind: "directory",
      name: dirBasename(effectiveDir),
      directoryPath: effectiveDir,
      cwd,
      branch,
      topLevel,
      localDir: effectiveDir,
    };
  }

  return {
    groupKey: "auto:ungrouped",
    kind: "ungrouped",
    name: ungroupedLabel,
    cwd,
    branch,
  };
}

/** 构造用于侧栏展示的确定性两级项目树。 */
export function buildProjectGroups(input: BuildProjectGroupsInput): ProjectGroup[] {
  const {
    agents,
    paneCwdById,
    gitByCwd,
    savedProjects,
    autoProjectCollapsed,
    codingMode,
    ungroupedLabel = "未归类",
  } = input;

  const savedGitByKey = new Map<string, WorkspaceProject>();
  const savedDirProjects: WorkspaceProject[] = [];
  const savedOrder = new Map<string, number>();

  savedProjects.forEach((p, idx) => {
    savedOrder.set(p.id, idx);
    if (p.kind === "git" && p.repoKey) {
      savedGitByKey.set(p.repoKey, p);
    } else if (p.kind === "directory" && p.directoryPath) {
      savedDirProjects.push(p);
    }
  });

  interface MutableGroup {
    group: ProjectGroup;
    earliestWaitingSeq: number;
    earliestSeq: number;
    savedIndex: number;
    seenLocalDirKeys: Set<string>;
  }

  const buckets = new Map<string, MutableGroup>();

  // codingMode 开启时先播种所有已保存项目（0 任务也常驻）；codingMode 关闭时仅显示含可见实例的项目。
  if (codingMode) {
    for (const p of savedProjects) {
      const key = `saved:${p.id}`;
      const seenLocalDirKeys = new Set<string>();
      const localDirs: string[] = [];
      if (p.kind === "directory" && p.directoryPath) {
        const nk = normalizeDirPath(p.directoryPath);
        if (nk) {
          seenLocalDirKeys.add(nk);
          localDirs.push(p.directoryPath);
        }
      }
      if (p.kind === "git" && p.knownDirs) {
        for (const d of p.knownDirs) {
          const nk = normalizeDirPath(d);
          if (nk && !seenLocalDirKeys.has(nk)) {
            seenLocalDirKeys.add(nk);
            localDirs.push(d);
          }
        }
      }
      buckets.set(key, {
        group: {
          key,
          savedProjectId: p.id,
          saved: true,
          kind: p.kind,
          name: p.name,
          repoKey: p.repoKey,
          repoUrl: p.repoUrl,
          directoryPath: p.directoryPath,
          collapsed: p.collapsed,
          anyWaiting: false,
          agents: [],
          localDirs,
        },
        earliestWaitingSeq: Number.POSITIVE_INFINITY,
        earliestSeq: Number.POSITIVE_INFINITY,
        savedIndex: savedOrder.get(p.id) ?? Number.MAX_SAFE_INTEGER,
        seenLocalDirKeys,
      });
    }
  }

  // 先按既有口径排序（waiting 优先，其余按 seq），保证组内卡片与 localDirs 顺序稳定。
  const sortedAgents = [...agents].sort((a, b) => {
    const aw = isAgentWaiting(a, input.observedWaitingByPane) ? 0 : 1;
    const bw = isAgentWaiting(b, input.observedWaitingByPane) ? 0 : 1;
    return aw - bw || a.seq - b.seq;
  });

  for (const agent of sortedAgents) {
    const paneCwd = agent.origin ? agent.cwd : paneCwdById.get(agent.paneId);
    const placement = resolvePlacement(
      agent,
      paneCwd,
      gitByCwd,
      savedGitByKey,
      savedDirProjects,
      ungroupedLabel,
    );

    let bucket = buckets.get(placement.groupKey);
    if (!bucket) {
      const savedProject = placement.savedProject;
      const seenLocalDirKeys = new Set<string>();
      const localDirs: string[] = [];
      if (savedProject?.kind === "directory" && savedProject.directoryPath) {
        const nk = normalizeDirPath(savedProject.directoryPath);
        if (nk) {
          seenLocalDirKeys.add(nk);
          localDirs.push(savedProject.directoryPath);
        }
      }
      if (savedProject?.kind === "git" && savedProject.knownDirs) {
        for (const d of savedProject.knownDirs) {
          const nk = normalizeDirPath(d);
          if (nk && !seenLocalDirKeys.has(nk)) {
            seenLocalDirKeys.add(nk);
            localDirs.push(d);
          }
        }
      }
      bucket = {
        group: {
          key: placement.groupKey,
          savedProjectId: savedProject?.id,
          saved: Boolean(savedProject),
          kind: placement.kind,
          name: placement.name,
          repoKey: placement.repoKey,
          repoUrl: placement.repoUrl,
          directoryPath: placement.directoryPath,
          deviceName: placement.deviceName,
          collapsed: savedProject
            ? savedProject.collapsed
            : Boolean(autoProjectCollapsed[placement.groupKey]),
          anyWaiting: false,
          agents: [],
          localDirs,
        },
        earliestWaitingSeq: Number.POSITIVE_INFINITY,
        earliestSeq: Number.POSITIVE_INFINITY,
        savedIndex: savedProject
          ? (savedOrder.get(savedProject.id) ?? Number.MAX_SAFE_INTEGER)
          : Number.MAX_SAFE_INTEGER,
        seenLocalDirKeys,
      };
      buckets.set(placement.groupKey, bucket);
    }

    const waiting = isAgentWaiting(agent, input.observedWaitingByPane);
    if (waiting) {
      bucket.group.anyWaiting = true;
      if (agent.seq < bucket.earliestWaitingSeq) {
        bucket.earliestWaitingSeq = agent.seq;
      }
    }
    if (agent.seq < bucket.earliestSeq) {
      bucket.earliestSeq = agent.seq;
    }

    if (placement.localDir) {
      const nk = normalizeDirPath(placement.localDir);
      if (nk && !bucket.seenLocalDirKeys.has(nk)) {
        bucket.seenLocalDirKeys.add(nk);
        bucket.group.localDirs.push(placement.localDir);
      }
    }

    bucket.group.agents.push({
      agent,
      cwd: placement.cwd,
      branch: placement.branch,
      topLevel: placement.topLevel,
      projectName: bucket.group.name,
    });
  }

  // 排序：1. 含 waiting 的项目组置顶（按最早 waiting.seq）；
  //       2. 其余活跃项目组（已保存按创建序在前，自动分组按最早 seq 在后）；
  //       3. 0 任务的已保存项目（按创建序）。
  const rank = (b: MutableGroup): number => {
    if (b.group.anyWaiting) return 0;
    if (b.group.agents.length > 0 && b.group.saved) return 1;
    if (b.group.agents.length > 0 && !b.group.saved) return 2;
    return 3;
  };

  return Array.from(buckets.values())
    .sort((a, b) => {
      const ra = rank(a);
      const rb = rank(b);
      if (ra !== rb) return ra - rb;
      if (ra === 0) return a.earliestWaitingSeq - b.earliestWaitingSeq;
      if (ra === 1 || ra === 3) return a.savedIndex - b.savedIndex;
      return a.earliestSeq - b.earliestSeq;
    })
    .map((b) => b.group);
}

/** 供 Composer `@` 补全与 PendingDecisionsDrawer 获取某实例所属项目展示名。 */
export function resolveAgentProjectName(
  agent: RunningAgentInfo,
  paneCwd: string | undefined,
  savedProjects: readonly WorkspaceProject[],
  gitByCwd: ReadonlyMap<string, GitDirIdentity>,
): string {
  const savedGitByKey = new Map<string, WorkspaceProject>();
  const savedDirProjects: WorkspaceProject[] = [];
  for (const p of savedProjects) {
    if (p.kind === "git" && p.repoKey) savedGitByKey.set(p.repoKey, p);
    else if (p.kind === "directory" && p.directoryPath) savedDirProjects.push(p);
  }
  const placement = resolvePlacement(
    agent,
    paneCwd,
    gitByCwd,
    savedGitByKey,
    savedDirProjects,
    "",
  );
  return placement.kind === "ungrouped" ? "" : placement.name;
}

/** 仅在命中已保存项目或已识别 Git 仓库时返回项目名；普通未保存目录返回空串，
 *  避免目录基名字母污染 `@` 提及的两级身份过滤。 */
export function resolveExplicitProjectName(
  agent: RunningAgentInfo,
  paneCwd: string | undefined,
  savedProjects: readonly WorkspaceProject[],
  gitByCwd: ReadonlyMap<string, GitDirIdentity>,
): string {
  return resolveProjectContext(agent, paneCwd, savedProjects, gitByCwd).name;
}

/** 本机终端没有 Agent 时同样按 cwd 匹配。普通目录保留分支，但不冒充已关联项目。 */
export function resolveProjectContext(
  agent: RunningAgentInfo | undefined, paneCwd: string | undefined,
  savedProjects: readonly WorkspaceProject[], gitByCwd: ReadonlyMap<string, GitDirIdentity>,
) {
  const savedGitByKey = new Map<string, WorkspaceProject>();
  const savedDirProjects: WorkspaceProject[] = [];
  for (const p of savedProjects) {
    if (p.kind === "git" && p.repoKey) savedGitByKey.set(p.repoKey, p);
    else if (p.kind === "directory" && p.directoryPath) savedDirProjects.push(p);
  }
  const placement = resolvePlacement(
    agent,
    paneCwd,
    gitByCwd,
    savedGitByKey,
    savedDirProjects,
    "",
  );
  const { groupKey, name, branch, repoKey, directoryPath } = placement;
  return placement.savedProject || placement.kind === "git"
    ? { key: groupKey, name, branch, detail: repoKey ?? directoryPath }
    : { key: "-", name: "", branch };
}
