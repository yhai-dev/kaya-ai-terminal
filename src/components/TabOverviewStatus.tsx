import { useCallback, useEffect, useReducer, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { useStore, tabEffectiveTitle, type TerminalTab } from "../lib/store";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import { getRunningAgent } from "../lib/runningAgents";
import { mainStateForProjection, mainStateIsWaiting } from "../lib/agentMainStatus";
import { localObservationFor, nativeObservationVersion, subscribeNativeObservation, usesObservationFeed } from "../lib/nativeObservationStore";
import { getGitProjectCacheSnapshot, requestGitProjectResolve, subscribeGitProjectCache } from "../lib/gitProjectCache";
import { resolveProjectContext } from "../lib/projectGroups";
import { isInteractionBadgeSuppressed, isInteractionWaiting, subscribeInteractions } from "../lib/interactionNotices";
import { interactionSessionCurrent, interactionSource, sameWaitingDecision } from "../lib/interactionIdentity";
import { usePendingDecisions } from "../lib/pendingDecisions";
import "./TabOverviewStatus.css";

const labels = { all: "common:taskPanel.all", waiting: "overviewStatus.waiting", running: "common:agentsSidebar.state.running",
  shell: "overviewStatus.shell", dead: "common:tabs.dead" };
type Mode = keyof typeof labels;
const modes = Object.keys(labels) as Mode[];

// 仅保留浏览偏好。耗时的订阅和动态卡片随总览正文一起卸载。
export function useOverviewView() {
  return { across: useState(false), masked: useState(false), position: useRef(0),
    mode: useState<Mode>("all"), group: useState(""), query: useState("") };
}

export function useTabOverviewStatus(tabs: TerminalTab[], view: ReturnType<typeof useOverviewView>) {
  const { t } = useTranslation("terminal");
  const coding = useStore(s => s.codingMode);
  const saved = useStore(s => s.workspaceProjects);
  const git = useSyncExternalStore(subscribeGitProjectCache, getGitProjectCacheSnapshot);
  useSyncExternalStore(subscribeNativeObservation, nativeObservationVersion);
  const [, refresh] = useReducer(n => n + 1, 0);
  useEffect(() => subscribeInteractions(refresh), []);
  const { mode: [mode, setMode], group: [group, setGroup], query: [query, setQuery] } = view;
  const clearFilters = useCallback(() => { setGroup(""); setQuery(""); setMode("all"); }, [setGroup, setQuery, setMode]);
  const cwds = [...new Set(tabs.flatMap(tab => Object.values(tab.panes).map(p => p.cwd.trim())))].filter(Boolean).sort().join("\0");
  const [resolvedDirs, setResolvedDirs] = useState("");
  useEffect(() => {
    let current = true;
    setResolvedDirs("");
    if (cwds) void requestGitProjectResolve(cwds.split("\0")).then(() => {
      if (current) setResolvedDirs(cwds);
    });
    return () => { current = false; };
  }, [cwds]);

  const pending = new Set<string>();
  for (const item of usePendingDecisions()) { // 同时订阅 runningAgents 的版本。
    if (item.kind === "waiting") pending.add(item.agent.paneId);
    else if (item.category === "interaction" && item.paneId) {
      const notice = useStore.getState().messages.find(m => m.id === item.messageId)?.interactionNotice;
      const source = notice && interactionSource(notice);
      if (source && interactionSessionCurrent(source)) pending.add(item.paneId);
    }
  }

  const projects = new Map<string, ReturnType<typeof resolveProjectContext>>();
  const counts = { all: 0, waiting: 0, running: 0, shell: 0, dead: 0 };
  const cards = tabs.flatMap((tab, index) => {
    const title = tabEffectiveTitle(tab);
    const rows = Object.values(tab.panes).map(p => {
      const project = resolveProjectContext(undefined, p.cwd, saved, git);
      if (project.name) projects.set(project.key, project);
      const alive = p.status === "alive" && !!p.sessionId;
      const agent = alive ? getRunningAgent(p.id) : undefined;
      const agy = agent && isTerminalOnlyAgent(agent.agentId);
      const visible = agent && (coding || agy) ? agent : undefined;
      const observed = agent && !agy && usesObservationFeed();
      const projection = observed ? localObservationFor(p.id, p.sessionId, agent.agentId, agent.generation)?.projection : undefined;
      const main = projection ? mainStateForProjection(projection) : observed ? "unknown" : undefined;
      const legacy = visible?.agyState ?? visible?.state;
      // 与标签栏一致，未知/冲突仅保留当前交互角标，不让旧 waiting 快照冒充新会话。
      const waiting = alive && !isInteractionBadgeSuppressed(p.id) &&
        (main && main !== "unknown" && main !== "conflict" ? mainStateIsWaiting(main)
          : (!main && legacy === "waiting") || isInteractionWaiting(p.id));
      const running = main ? main === "running" : legacy === "running" || legacy === "working";
      const dead = p.status === "dead";
      const error = alive && visible?.agyState === "error";
      const state = dead ? t("common:tabs.dead") : !alive ? t("common:starting")
        : main ? t("settings:agents.observation.mainState." + main)
        : visible?.agyState ? t("chat:antigravityState." + visible.agyState)
        : visible ? t("common:agentsSidebar.state." + visible.state)
        : t(p.hasForeground ? "overviewStatus.foreground" : "overviewStatus.connected");
      const handle = visible?.instanceId || p.title;
      const excerpt = !view.masked[0] && visible?.excerpt && (visible.excerptSticky ? t("common:agentsSidebar.recentActivity") : "") + visible.excerpt;
      const fields = [handle, project.name, project.branch, p.project, p.cwd];
      const hint = [...fields, state, excerpt].filter(Boolean).join(" · ");
      const matches = (!group || group === project.key)
        && [title, ...fields].join(" ").toLowerCase().includes(query.trim().toLowerCase());
      const target = waiting && coding && visible && !agy && pending.has(p.id);
      return { p, agent, handle, project, state, hint, matches, alive, waiting, running, dead, error, target };
    });
    const shell = rows.every(r => !r.agent);
    const filteredRows = rows.filter(r => r.matches);
    const inMode = (r: typeof rows[number], m: Mode) => m === "all" || (m === "shell" ? shell : r[m]);
    for (const m of modes) if (filteredRows.some(r => inMode(r, m))) counts[m]++;
    const selected = filteredRows.filter(r => inMode(r, mode));
    const focus = selected.find(r => r.p.id === tab.activePaneId) ?? selected[0];
    if (!focus) return [];
    const w = rows.filter(row => row.waiting).length, r = rows.filter(row => row.running).length;
    const lost = rows.some(row => row.dead);
    const label = [w && t("overviewStatus.waitingCount", { n: w }), r && t("overviewStatus.runningCount", { n: r }),
      lost && t("common:tabs.dead")].filter(Boolean).join(" · ") || focus.state;
    const n = new Set(rows.map(row => row.project.key).filter(key => key !== "-")).size;
    const name = focus.project.name;
    const project = [n > 1 && name ? t("overviewStatus.mixed", { name, n }) : name || t("overviewStatus.none"),
      focus.project.branch].filter(Boolean).join(" · ");
    const waiting = selected.find(row => row.target);
    return [{
      tab, ordinal: index + 1, detailPane: focus.p, waitingPaneId: waiting?.p.id,
      canOpenPending() {
        if (!waiting?.agent) return false;
        const { id, sessionId } = waiting.p;
        const current = useStore.getState().terminal.tabs.find(item => item.id === tab.id)?.panes[id];
        return useStore.getState().codingMode && current?.status === "alive" && current.sessionId === sessionId
          && !isInteractionBadgeSuppressed(id) && sameWaitingDecision(waiting.agent, getRunningAgent(id));
      },
      heading: <span className="overview-state" data-tone={w ? "waiting" : r ? "running" : lost ? "dead" : focus.error ? "error" : ""} title={label}>{label}</span>,
      project: <div className="overview-project" title={project}>{project}</div>,
      panes: Object.fromEntries(rows.map(row => [row.p.id, <span className="overview-who" title={row.hint}>
        {row.handle} <span data-tone={row.waiting ? "waiting" : row.running ? "running" : row.dead ? "dead" : row.error ? "error" : ""}>{row.state}</span>
      </span>])),
      footer: <><code title={focus.p.cwd}>{focus.p.cwd}</code>
        <span data-tone={lost ? "dead" : ""}>{t("overview.connected", { live: rows.filter(row => row.alive).length, total: rows.length })}</span></>,
    }];
  });

  const missing = tabs.length > 0 && group !== "" && group !== "-" && !projects.has(group);
  // 目录变动先等本批解析完成。子目录尚未命中缓存时不能将筛选放宽到全部项目。
  useEffect(() => { if (missing && resolvedDirs === cwds) setGroup(""); }, [missing, resolvedDirs, cwds, setGroup]);
  const options = [...projects.values()];
  const filters = <nav className="overview-filters" aria-label={t("overviewStatus.status")}>
    <div>{modes.map(m => <button type="button" key={m} aria-pressed={mode === m} onClick={() => setMode(m)}>
      {t(labels[m])} <span data-tone={m}>{counts[m]}</span></button>)}</div>
    <select value={group} aria-label={t("overviewStatus.projects")} onChange={e => setGroup(e.target.value)}>
      <option value="">{t("overviewStatus.projects")}</option>
      {missing && <option disabled value={group}>…</option>}
      {options.map(p => <option value={p.key} key={p.key}>
        {options.some(q => q.key !== p.key && q.name === p.name) ? p.name + " · " + p.detail : p.name}
      </option>)}
      <option value="-">{t("overviewStatus.none")}</option>
    </select>
    <input type="search" placeholder={t("overviewStatus.search")} aria-label={t("overviewStatus.search")}
      autoComplete="off" value={query} onChange={e => setQuery(e.target.value)} />
  </nav>;
  return { filters, cards, clearFilters, filtered: !!group || !!query || mode !== "all" };
}
