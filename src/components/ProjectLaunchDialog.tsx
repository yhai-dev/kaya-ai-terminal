// 项目内启动编程任务弹窗（2026-11-30 项目维度侧栏归组）。
// 聚合该项目下的运行目录、只读 git worktree list 候选与历史 knownDirs，
// 对自定义路径做严格防污染校验，在 chat-focused 视图下启动前自动切为 split，
// 并复用既有 launchInNewTab 发起新终端 tab 与 Agent 启动。

import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { agentsList, type AgentInfo } from "../lib/agents";
import { launchInNewTab, type AgentLaunchTabOptions } from "../lib/agentLaunch";
import { collapseHome } from "../lib/cwdUtil";
import { useResolvedHome } from "../lib/useResolvedHome";
import {
  dirBasename,
  isSameOrSubdir,
  normalizeDirPath,
  type ProjectGroup,
} from "../lib/projectGroups";
import { useStore, type TerminalTab } from "../lib/store";
import {
  gitProjectResolve,
  gitProjectWorktrees,
  validateDir,
  type GitWorktreeEntry,
} from "../lib/tauri";
import { toast } from "../lib/toast";
import { useOptionalAppNavigation } from "./AppNavigation";

interface DirCandidate {
  path: string;
  branch?: string;
  isMain?: boolean;
}

const CUSTOM_DIR_KEY = "__custom__";

export function ProjectLaunchDialog({
  group,
  createTab,
  onClose,
  onLaunched,
}: {
  group: ProjectGroup;
  createTab: (options: AgentLaunchTabOptions) => Promise<TerminalTab>;
  onClose: () => void;
  onLaunched?: () => void;
}) {
  const { t } = useTranslation();
  const home = useResolvedHome();
  const navigation = useOptionalAppNavigation();
  const dialogRef = useRef<HTMLDialogElement | null>(null);

  const [worktrees, setWorktrees] = useState<GitWorktreeEntry[]>([]);
  const [loadingWorktrees, setLoadingWorktrees] = useState(
    group.kind === "git" && group.localDirs.length > 0,
  );
  const [agents, setAgents] = useState<AgentInfo[]>([]);
  const [loadingAgents, setLoadingAgents] = useState(true);
  const [selectedDir, setSelectedDir] = useState<string>(
    group.localDirs[0] ?? group.directoryPath ?? CUSTOM_DIR_KEY,
  );
  const [customDir, setCustomDir] = useState("");
  const [selectedAgentId, setSelectedAgentId] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const submittingRef = useRef(submitting);
  submittingRef.current = submitting;
  const [error, setError] = useState<string | null>(null);
  const localDirsKey = group.localDirs.join("\0");

  const close = () => {
    const el = dialogRef.current;
    if (el) {
      if (typeof el.close === "function") el.close();
      else el.removeAttribute("open");
    }
    onClose();
  };
  const closeRef = useRef(close);
  closeRef.current = close;

  useEffect(() => {
    const el = dialogRef.current;
    if (!el) return;
    if (typeof el.showModal === "function") {
      if (!el.open) el.showModal();
    } else {
      el.setAttribute("open", "");
    }
  }, []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key !== "Escape") return;
      event.preventDefault();
      if (!submittingRef.current) closeRef.current();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  // 并行加载可用 Agent 列表与（Git 项目）只读 worktree 候选；
  // 若首个历史目录已删除，自动回退探测后续已知目录，避免隐藏存活 worktree。
  useEffect(() => {
    let alive = true;
    setLoadingAgents(true);
    void agentsList()
      .then((res) => {
        if (!alive) return;
        const list = res?.agents ?? [];
        setAgents(list);
        const firstReady = list.find(
          (a) => a.installed && a.launch_readiness === "ready",
        );
        if (firstReady) {
          setSelectedAgentId((prev) => prev || firstReady.id);
        }
      })
      .catch(() => {
        if (alive) setAgents([]);
      })
      .finally(() => {
        if (alive) setLoadingAgents(false);
      });

    const dirs = localDirsKey ? localDirsKey.split("\0") : [];
    const initialDir = dirs[0] ?? "";
    if (group.kind === "git" && dirs.length > 0) {
      setLoadingWorktrees(true);
      void (async () => {
        let found: GitWorktreeEntry[] = [];
        let firstDirFailed = false;
        for (let i = 0; i < dirs.length; i += 1) {
          if (!alive) return;
          const seedDir = dirs[i]!;
          const list = await gitProjectWorktrees(seedDir).catch(() => []);
          if (!alive) return;
          if (list.length > 0) {
            found = list;
            break;
          }
          if (i === 0) firstDirFailed = true;
        }
        if (!alive) return;
        setWorktrees(found);
        if (found.length > 0) {
          const initialKey = normalizeDirPath(initialDir);
          const initialMissingFromFound =
            firstDirFailed &&
            Boolean(initialKey) &&
            !found.some((entry) => normalizeDirPath(entry.path) === initialKey);
          setSelectedDir((prev) => {
            if (prev === CUSTOM_DIR_KEY) return found[0]!.path;
            if (initialMissingFromFound && normalizeDirPath(prev) === initialKey) {
              return found[0]!.path;
            }
            return prev;
          });
        }
      })().finally(() => {
        if (alive) setLoadingWorktrees(false);
      });
    } else {
      setLoadingWorktrees(false);
    }

    return () => {
      alive = false;
    };
  }, [group.key, group.kind, localDirsKey]);

  const candidates = useMemo<DirCandidate[]>(() => {
    const seen = new Map<string, DirCandidate>();
    const upsert = (path: string, branch?: string, isMain?: boolean) => {
      const key = normalizeDirPath(path);
      if (!key) return;
      const existing = seen.get(key);
      if (!existing) {
        seen.set(key, { path, branch, isMain });
      } else {
        if (!existing.branch && branch) existing.branch = branch;
        if (isMain) existing.isMain = true;
      }
    };

    if (group.kind === "directory" && group.directoryPath) {
      upsert(group.directoryPath);
    }
    for (const item of group.agents) {
      if (item.agent.origin) continue;
      const p = item.topLevel || item.cwd;
      if (p) upsert(p, item.branch);
    }
    for (const wt of worktrees) {
      upsert(wt.path, wt.branch, wt.is_main);
    }
    for (const dir of group.localDirs) {
      upsert(dir);
    }
    return Array.from(seen.values());
  }, [group, worktrees]);

  useEffect(() => {
    if (candidates.length === 0 && selectedDir !== CUSTOM_DIR_KEY) {
      setSelectedDir(CUSTOM_DIR_KEY);
      return;
    }
    if (selectedDir !== CUSTOM_DIR_KEY && !candidates.some((c) => c.path === selectedDir)) {
      const normalized = normalizeDirPath(selectedDir);
      const matched = normalized
        ? candidates.find((c) => normalizeDirPath(c.path) === normalized)
        : undefined;
      if (matched) {
        setSelectedDir(matched.path);
      }
    }
  }, [candidates, selectedDir]);

  const readyAgents = useMemo(
    () => agents.filter((a) => a.installed && a.launch_readiness === "ready"),
    [agents],
  );
  const uninstalledAgents = useMemo(
    () => agents.filter((a) => !a.installed),
    [agents],
  );

  const handleLaunch = async (e: React.FormEvent) => {
    e.preventDefault();
    if (submittingRef.current) return;
    setError(null);

    if (!selectedAgentId) {
      setError(t("agentsSidebar.projects.launch.errorNoAgent"));
      return;
    }

    const isCustom = selectedDir === CUSTOM_DIR_KEY;
    const targetDir = (isCustom ? customDir : selectedDir).trim();
    if (!targetDir) {
      setError(t("agentsSidebar.projects.launch.errorMissingDir"));
      return;
    }

    submittingRef.current = true;
    setSubmitting(true);
    try {
      const checked = await validateDir(targetDir).catch(() => null);
      if (!checked?.exists || !checked.is_dir) {
        setError(t("agentsSidebar.projects.launch.errorDirNotFound"));
        return;
      }

      let effectiveLaunchDir = targetDir;

      // 无论选中已有候选（历史 knownDirs / worktree / 项目目录）还是手动输入路径，
      // 启动前都强制刷新并重新校验当前 Git 归属与后端规范路径，身份未知时保守拒绝。
      if (group.kind === "git") {
        const resolved = await gitProjectResolve([targetDir], { force: true }).catch(() => null);
        const id = resolved?.[targetDir];
        if (!id || id.kind === "unavailable") {
          setError(t("agentsSidebar.projects.launch.errorVerifyFailed"));
          return;
        }
        if (id.kind !== "git_repo") {
          setError(t("agentsSidebar.projects.launch.errorNotMatchingGit"));
          return;
        }
        if (!group.repoKey || id.repo_key !== group.repoKey) {
          setError(
            t("agentsSidebar.projects.launch.errorRepoMismatch", {
              actual: id.repo_key,
            }),
          );
          return;
        }
      } else if (group.kind === "directory") {
        if (!group.directoryPath) {
          setError(t("agentsSidebar.projects.launch.errorVerifyFailed"));
          return;
        }
        const pathsToVerify =
          targetDir === group.directoryPath ? [targetDir] : [targetDir, group.directoryPath];
        const resolved = await gitProjectResolve(pathsToVerify, { force: true }).catch(() => null);
        const targetId = resolved?.[targetDir];
        const rootId = resolved?.[group.directoryPath];
        if (
          !targetId ||
          targetId.kind === "unavailable" ||
          !rootId ||
          rootId.kind === "unavailable"
        ) {
          setError(t("agentsSidebar.projects.launch.errorVerifyFailed"));
          return;
        }
        if (targetId.kind === "git_repo") {
          setError(
            t("agentsSidebar.projects.launch.errorNestedGitRepo", {
              actual: targetId.repo_key,
            }),
          );
          return;
        }
        if (rootId.kind === "git_repo") {
          setError(
            t("agentsSidebar.projects.launch.errorNestedGitRepo", {
              actual: rootId.repo_key,
            }),
          );
          return;
        }
        const canonicalTarget = targetId.canonical_dir;
        const canonicalRoot = rootId.canonical_dir;
        if (!canonicalTarget || !canonicalRoot || !isSameOrSubdir(canonicalTarget, canonicalRoot)) {
          setError(
            !canonicalTarget || !canonicalRoot
              ? t("agentsSidebar.projects.launch.errorVerifyFailed")
              : t("agentsSidebar.projects.launch.errorDirOutside"),
          );
          return;
        }
        effectiveLaunchDir = canonicalTarget;
      }

      // 纯聊天视图下终端容器隐藏（Terminal.tsx D1 延迟建 PTY）；仅在
      // launchInNewTab 确认 ready 且即将建标签页时切回 split，避免失败时误改布局。
      const launchCreateTab: typeof createTab = (opts) => {
        const st = useStore.getState();
        if (st.viewMode === "chat-focused") {
          st.setViewMode("split");
        }
        return createTab(opts);
      };

      const result = await launchInNewTab(selectedAgentId, launchCreateTab, effectiveLaunchDir);
      if (result.state === "unavailable") {
        toast.warning(t(`launch.${result.reason}`));
        return;
      }
      if (result.state === "cancelled") {
        return;
      }
      if (group.saved && group.savedProjectId && group.kind === "git") {
        useStore.getState().recordProjectKnownDir(group.savedProjectId, effectiveLaunchDir);
      }
      onLaunched?.();
      close();
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  return (
    <dialog
      ref={dialogRef}
      className="agents-runtime-dialog project-launch-dialog"
      aria-labelledby="project-launch-dialog-title"
      data-testid="project-launch-dialog"
      onCancel={(e) => {
        e.preventDefault();
        if (!submittingRef.current) closeRef.current();
      }}
    >
      <div className="agents-runtime-head">
        <h2 id="project-launch-dialog-title" className="agents-runtime-title">
          {t("agentsSidebar.projects.launch.title")}
        </h2>
        <p className="agents-runtime-target">
          {t("agentsSidebar.projects.launch.targetProject", { name: group.name })}
        </p>
      </div>

      <form className="agents-runtime-form" onSubmit={(e) => void handleLaunch(e)}>
        <div className="agents-runtime-field">
          <label id="project-launch-dir-label">{t("agentsSidebar.projects.launch.dirLabel")}</label>
          {loadingWorktrees && (
            <p className="agents-runtime-hint">
              {t("agentsSidebar.projects.launch.loadingWorktrees")}
            </p>
          )}
          <div
            className="project-launch-dir-list"
            role="radiogroup"
            aria-labelledby="project-launch-dir-label"
          >
            {candidates.map((c) => {
              const displayPath = collapseHome(c.path, home);
              const selected = selectedDir === c.path;
              return (
                <label
                  key={c.path}
                  className={`project-launch-dir-option${selected ? " project-launch-dir-option--selected" : ""}`}
                >
                  <input
                    type="radio"
                    name="project-launch-dir"
                    value={c.path}
                    checked={selected}
                    disabled={submitting}
                    data-testid={`project-launch-dir-${c.path}`}
                    onChange={() => {
                      setSelectedDir(c.path);
                      setError(null);
                    }}
                  />
                  <span className="project-launch-dir-info">
                    <span className="project-launch-dir-top">
                      <span className="project-launch-dir-base">{dirBasename(c.path)}</span>
                      {c.branch && (
                        <span className="project-launch-dir-branch">{c.branch}</span>
                      )}
                      {c.isMain && (
                        <span className="project-launch-dir-branch">
                          {t("agentsSidebar.projects.launch.mainWorktreeTag")}
                        </span>
                      )}
                    </span>
                    <span className="project-launch-dir-path" title={displayPath}>
                      {displayPath}
                    </span>
                  </span>
                </label>
              );
            })}
            <label
              className={`project-launch-dir-option${selectedDir === CUSTOM_DIR_KEY ? " project-launch-dir-option--selected" : ""}`}
            >
              <input
                type="radio"
                name="project-launch-dir"
                value={CUSTOM_DIR_KEY}
                checked={selectedDir === CUSTOM_DIR_KEY}
                disabled={submitting}
                data-testid="project-launch-dir-custom"
                onChange={() => {
                  setSelectedDir(CUSTOM_DIR_KEY);
                  setError(null);
                }}
              />
              <span className="project-launch-dir-info">
                <span className="project-launch-dir-base">
                  {t("agentsSidebar.projects.launch.customDirOption")}
                </span>
              </span>
            </label>
          </div>
          {selectedDir === CUSTOM_DIR_KEY && (
            <input
              type="text"
              value={customDir}
              disabled={submitting}
              placeholder={t("agentsSidebar.projects.launch.customDirPlaceholder")}
              data-testid="project-launch-custom-dir"
              onChange={(e) => {
                setCustomDir(e.target.value);
                setError(null);
              }}
            />
          )}
        </div>

        <div className="agents-runtime-field">
          <label htmlFor="project-launch-agent-select">
            {t("agentsSidebar.projects.launch.agentLabel")}
          </label>
          {loadingAgents ? (
            <p className="agents-runtime-hint">
              {t("agentsSidebar.projects.launch.loadingAgents")}
            </p>
          ) : readyAgents.length === 0 ? (
            <p className="agents-runtime-hint">
              {t("agentsSidebar.projects.launch.noReadyAgents")}
            </p>
          ) : (
            <select
              id="project-launch-agent-select"
              value={selectedAgentId}
              disabled={submitting}
              data-testid="project-launch-agent"
              onChange={(e) => {
                setSelectedAgentId(e.target.value);
                setError(null);
              }}
            >
              {readyAgents.map((a) => (
                <option key={a.id} value={a.id}>
                  {a.display_name}
                </option>
              ))}
            </select>
          )}
          {!loadingAgents && navigation && uninstalledAgents.length > 0 && (
            <div className="agents-runtime-hint">
              {uninstalledAgents.slice(0, 4).map((a) => (
                <button
                  key={a.id}
                  type="button"
                  className="agents-card-runtime-retry"
                  style={{ marginRight: 4, marginTop: 4 }}
                  onClick={() => {
                    close();
                    void navigation.navigate(
                      { kind: "settings", page: "agents", agentId: a.id },
                      { location: { kind: "workspace" } },
                    );
                  }}
                >
                  {a.display_name} · {t("agentsSidebar.projects.launch.installHint")}
                </button>
              ))}
            </div>
          )}
        </div>

        {error && (
          <p className="agents-runtime-invalid" role="alert" data-testid="project-launch-error">
            {error}
          </p>
        )}

        <div className="agents-runtime-actions">
          <button
            type="button"
            className="agents-runtime-cancel"
            disabled={submitting}
            onClick={close}
          >
            {t("agentsSidebar.projects.launch.cancel")}
          </button>
          <button
            type="submit"
            className="agents-runtime-save"
            disabled={submitting || readyAgents.length === 0}
            data-testid="project-launch-submit"
          >
            {t(
              submitting
                ? "agentsSidebar.projects.launch.starting"
                : "agentsSidebar.projects.launch.start",
            )}
          </button>
        </div>
      </form>
    </dialog>
  );
}
