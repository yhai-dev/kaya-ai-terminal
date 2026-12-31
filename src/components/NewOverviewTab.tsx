import { useEffect, useLayoutEffect, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { agentsList, type AgentInfo } from "../lib/agents";
import { launchInNewTab, type AgentLaunchTabOptions } from "../lib/agentLaunch";
import { getGitProjectCacheSnapshot } from "../lib/gitProjectCache";
import { isSameOrSubdir, resolveProjectContext } from "../lib/projectGroups";
import { getActivePane, tabEffectiveTitle, useStore, type AddWorkspaceProjectInput, type TerminalTab, type WorkspaceProject } from "../lib/store";
import { gitProjectResolve, gitProjectWorktrees, validateDir, type GitWorktreeEntry } from "../lib/tauri";
import type { useTerminalTabs } from "../lib/terminalTabs";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import { keepTaskDraft } from "../lib/overviewTaskDraft";
import "./NewOverviewTab.css";

const projectsKey = "agentsSidebar.projects.";
const launchKey = projectsKey + "launch.";
const dialogKey = projectsKey + "dialog.";
const firstDir = (p?: WorkspaceProject) => p?.directoryPath ?? p?.knownDirs?.[0] ?? "";

export function NewOverviewTab({ terminal: { activePane, createTab }, onCreated, onClose }: {
  terminal: Pick<ReturnType<typeof useTerminalTabs>, "activePane" | "createTab">;
  onCreated: (tab: TerminalTab) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const projects = useStore(s => s.workspaceProjects);
  const coding = useStore(s => s.codingMode);
  const [context] = useState(() => coding && activePane
    ? resolveProjectContext(undefined, activePane.cwd, projects, getGitProjectCacheSnapshot()) : null);
  const [projectMode, setProjectMode] = useState(!!context?.name);
  const [id, setId] = useState(context?.name ? projects.find(p => "saved:" + p.id === context.key)?.id ?? "" : projects[0]?.id ?? "");
  const project = projects.find(p => p.id === id);
  const [path, setPath] = useState(context?.name ? activePane?.cwd ?? "" : firstDir(project));
  const [trees, setTrees] = useState<GitWorktreeEntry[]>([]);
  const [agents, setAgents] = useState<AgentInfo[]>([]);
  const [agent, setAgent] = useState("");
  const [task, setTask] = useState("");
  const [projectName, setProjectName] = useState(context?.key.startsWith("auto:") ? context.name : "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const dialog = useRef<HTMLDialogElement>(null);
  const request = useRef<{ committed: boolean; controller: AbortController } | "closed" | null>(null);
  function invalidate(next: "closed" | null) {
    const token = request.current;
    request.current = next;
    if (token && token !== "closed" && !token.committed) token.controller.abort();
  }
  useLayoutEffect(() => {
    request.current = null;
    const el = dialog.current!;
    if (el.showModal) el.showModal(); else el.open = true;
    const stop = useStore.subscribe((s, prev) => {
      if (prev.codingMode && !s.codingMode) {
        if (request.current === "closed" || request.current?.committed) return;
        invalidate(null);
        setProjectMode(false); setAgent(""); setBusy(false); setError("");
      }
    });
    return () => { stop(); invalidate("closed"); el.close?.(); };
  }, []);
  useEffect(() => {
    if (!coding) return;
    let live = true;
    void agentsList().then(({ agents }) => {
      if (live) setAgents(agents.filter(a => a.installed && a.launch_readiness === "ready"));
    }).catch(() => {});
    return () => { live = false; };
  }, [coding]);
  useEffect(() => {
    let live = true;
    setTrees([]);
    if (id && !project) { setId(""); setPath(""); }
    if (projectMode && project?.kind === "git") void (async () => {
      for (const dir of project.knownDirs ?? []) {
        const list = await gitProjectWorktrees(dir).catch(() => []);
        if (!live) return;
        if (list.length) { setTrees(list); return; }
      }
    })();
    return () => { live = false; };
  }, [projectMode, project, id]);

  function close() {
    if (request.current === "closed" || request.current?.committed) return;
    invalidate("closed");
    dialog.current?.close?.();
    onClose();
  }

  async function submit(e: FormEvent<HTMLFormElement>) {
    e.preventDefault();
    if (request.current || !dialog.current?.open) return;
    const input = new FormData(e.currentTarget);
    const title = String(input.get("title") ?? "").trim();
    const name = String(input.get("name") ?? "").trim();
    const token = { committed: false, controller: new AbortController() };
    request.current = token;
    const current = () => request.current === token && dialog.current?.open;
    const invalid = t(launchKey + "errorVerifyFailed");
    let failure = "";
    let save: AddWorkspaceProjectInput | undefined;
    let cwd = path.trim();
    setBusy(true); setError("");
    try {
      if (projectMode) {
        if (id && !project) return setError(invalid);
        if (!id && !name) return setError(t(dialogKey + "errorEmptyName"));
        if (!/^(?:\/|[A-Za-z]:[\\/]|\\\\)/.test(cwd)) return setError(t(launchKey + "errorMissingDir"));
        const checked = await validateDir(cwd).catch(() => null);
        if (!current()) return;
        if (!checked?.exists || !checked.is_dir) return setError(t(launchKey + "errorDirNotFound"));
        const root = project?.directoryPath;
        const ids = await gitProjectResolve(root && cwd !== root ? [cwd, root] : [cwd], { force: true }).catch(() => null);
        if (!current()) return;
        const target = ids?.[cwd];
        if (!target || target.kind === "unavailable") return setError(invalid);
        if (target.kind === "git_repo") {
          if (project && (project.kind !== "git" || target.repo_key !== project.repoKey))
            return setError(t(launchKey + (root ? "errorNestedGitRepo" : "errorRepoMismatch"), { actual: target.repo_key }));
          if (!project) save = { name, kind: "git", repoKey: target.repo_key, repoUrl: target.display_url, knownDirs: [cwd] };
        } else {
          if (project?.kind === "git") return setError(t(launchKey + "errorNotMatchingGit"));
          if (!target.canonical_dir) return setError(invalid);
          if (project) {
            const base = root && ids?.[root];
            if (!base || base.kind === "git_repo" || base.kind === "unavailable" || !base.canonical_dir) return setError(invalid);
            if (!isSameOrSubdir(target.canonical_dir, base.canonical_dir)) return setError(t(launchKey + "errorDirOutside"));
          } else save = { name, kind: "directory", directoryPath: target.kind === "local_git" ? target.top_level : target.canonical_dir };
          cwd = target.canonical_dir;
        }
      }
      const commit = async (options?: AgentLaunchTabOptions) => {
        if (!current()) throw new Error();
        const store = useStore.getState();
        if (title && store.terminal.tabs.some(tab => getActivePane(tab)?.status !== "dead" && tabEffectiveTitle(tab) === title))
          failure = t("tabs.renameDuplicate", { name: title });
        if (projectMode && (!store.codingMode || project && !store.workspaceProjects.some(p => p.id === id && p.kind === project.kind &&
            p.repoKey === project.repoKey && p.directoryPath === project.directoryPath))) failure = invalid;
        if (!failure && save) {
          const added = store.addWorkspaceProject(save);
          if (!added.ok) failure = t(dialogKey + (added.error === "duplicate" ? "errorDuplicate" : "errorUnknown"));
        }
        if (failure) throw new Error();
        // 从同步保存到创建之间没有 await。后续 PTY 启动失败仍保留可重连 Tab。
        token.committed = true;
        if (store.viewMode === "chat-focused") store.setViewMode("split");
        const tab = await createTab(options);
        if (title) store.renameTab(tab.id, title);
        if (projectMode && project?.kind === "git") store.recordProjectKnownDir(project.id, cwd);
        return tab;
      };
      let tabId: string;
      if (projectMode && agent) {
        const result = await launchInNewTab(agent, commit, cwd, token.controller.signal);
        if (result.state !== "queued") {
          if (current()) setError(failure || t(result.state === "unavailable" ? "launch." + result.reason : "newOverviewTab.busy"));
          return;
        }
        tabId = result.tabId;
        const created = useStore.getState().terminal.tabs.find(tab => tab.id === tabId);
        if (created?.activePaneId === result.paneId && !isTerminalOnlyAgent(agent)) {
          keepTaskDraft(created, String(input.get("task") ?? ""));
        }
      } else tabId = (await commit(projectMode ? { cwd } : undefined)).id;
      const tab = useStore.getState().terminal.tabs.find(tab => tab.id === tabId);
      if (current() && tab) onCreated(tab);
      else if (current()) setError(invalid);
    } catch {
      if (current()) setError(failure || t(dialogKey + "errorUnknown"));
    } finally {
      if (current()) { request.current = null; setBusy(false); }
    }
  }
  const dirs = new Set([...(project?.knownDirs ?? []), ...trees.map(tree => tree.path)]);
  return <dialog className="agents-runtime-dialog overview-tab-dialog" ref={dialog} aria-labelledby="new-tab-title"
    onCancel={e => { e.preventDefault(); close(); }}
    onKeyDown={e => {
      if (e.key === "Escape" && !e.nativeEvent.isComposing && e.keyCode !== 229) { e.preventDefault(); close(); }
    }}>
    <header><h2 className="agents-runtime-title" id="new-tab-title">{t("tabs.newTab")}</h2>
      <button className="icon-btn" aria-label={t("toast.dismiss")} onClick={close}>✕</button></header>
    <form autoComplete="off" onSubmit={submit} onChange={() => setError("")}>
      <fieldset disabled={busy}>
        {coding && <div className="project-dialog-segment">
          {[true, false].map(mode => <button type="button" key={String(mode)} aria-pressed={projectMode === mode}
            onClick={() => { setProjectMode(mode); setError(""); }}>
            {t(mode ? "newOverviewTab.projectMode" : "newOverviewTab.shellMode")}</button>)}
        </div>}
        {projectMode ? <>
          <label className="agents-runtime-field">{t("newOverviewTab.project")}
            <select value={id} onChange={e => {
              setId(e.target.value);
              setPath(firstDir(projects.find(p => p.id === e.target.value)));
            }}>
              {projects.map(p => <option key={p.id} value={p.id}>{p.name}</option>)}
              <option value="">{t(projectsKey + "add")}</option>
            </select></label>
          {!id && <label className="agents-runtime-field">{t(dialogKey + "nameLabel")}
            <input name="name" value={projectName} onChange={e => setProjectName(e.target.value)}
              type="text" maxLength={64} placeholder={t(dialogKey + "namePlaceholder")} /></label>}
          <label className="agents-runtime-field">{t(launchKey + "dirLabel")} / Worktree
            <input type="text" list="overview-dirs" value={path} onChange={e => setPath(e.target.value)}
              placeholder={t(dialogKey + "dirPathPlaceholder")} /></label>
          <datalist id="overview-dirs">{[...dirs].map(dir =>
            <option key={dir} value={dir}>{trees.find(tree => tree.path === dir)?.branch}</option>)}</datalist>
          <label className="agents-runtime-field">{t(launchKey + "agentLabel")}
            <select value={agent} onChange={e => setAgent(e.target.value)}>
              <option value="">{t("newOverviewTab.noAgent")}</option>
              {agents.map(a => <option key={a.id} value={a.id}>{a.display_name}</option>)}
            </select></label>
          {agent && !isTerminalOnlyAgent(agent) && <label className="agents-runtime-field">
            {t("terminal:initialTask.label")}
            <textarea name="task" value={task} onChange={e => setTask(e.target.value)} maxLength={4000} rows={2} />
            <small>{t("terminal:initialTask.hint")}</small>
          </label>}
        </> : <p className="agents-runtime-note">{t("newOverviewTab.inherit", { dir: activePane?.cwd ?? useStore.getState().shell.cwd })}</p>}
        <label className="agents-runtime-field">{t(projectMode ? "newOverviewTab.taskTitle" : "newOverviewTab.tabTitle")}
          <input name="title" type="text" maxLength={64} /></label>
      </fieldset>
      {error && <p className="agents-runtime-invalid" role="alert">{error}</p>}
      <div className="agents-runtime-actions">
        <button type="button" onClick={close}>{t("cancel")}</button>
        <button type="submit" disabled={busy}>{t(busy ? "starting" : projectMode && agent ? "newOverviewTab.launch" : "newOverviewTab.create")}</button>
      </div>
    </form>
  </dialog>;
}
