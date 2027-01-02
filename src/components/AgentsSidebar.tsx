// 工作区唯一 Agent 侧栏，窄窗口为临时浮层；切换 Chat/Terminal 不重挂。
// 卡片选择复用 activateAgentFromSidebar，配置导航只保留来源、不改绑定。
// 2026-10-16(跨机协同 Task 12):远程实例(origin 非空)卡片 = 本地卡片 +
// 设备名徽标;点击绑定 Chat，不切本地 tab；独立按钮按需查看远端输出。
// 2026-10-17(跨机卡片字段对齐):远程卡片的项目标签 / cwd 行改由 peer
// 帧字段(RemoteProjectLine / RemoteCwdLine,只读)渲染 —— 与本地同名
// 行同款样式;副标题(tab 重命名)与编辑交互不跨机。
// 2026-10-29(运行中 Agent 实例级运行时配置,Task 5):本地卡片增加独立
// 「配置」按钮(不替代卡片点击的 activate 联动);弹窗是
// AgentRuntimeConfigDialog(原生 <dialog>);卡片另显示待生效 / 执行中 /
// 失败状态(数据源 = agentRuntimeConfig 的易失队列,不落 persist)。
import { useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { useStore, findPaneById } from "../lib/store";
import { agentInteractionUnavailableReason, canAnswerAgentInteraction, readRemoteAgentOutput } from "../lib/agentAccess";
import { peerDevicesVersion, subscribePeerDevices } from "../lib/peerSync";
import type { AgentUiStatus } from "../lib/tauri";
import { collapseHome, cwdDisplayParts } from "../lib/cwdUtil";
import { useResolvedHome } from "../lib/useResolvedHome";
import { FolderIcon, GitBranchIcon, GitRepoIcon, WorkspaceIcon } from "./icons";
import { askConfirm } from "../lib/confirmDialog";
import {
  getGitProjectCacheSnapshot,
  gitProjectCacheVersion,
  requestGitProjectResolve,
  subscribeGitProjectCache,
} from "../lib/gitProjectCache";
import {
  buildProjectGroups,
  type ProjectGroup,
} from "../lib/projectGroups";
import {
  getRunningAgent,
  listRunningAgents,
  runningAgentsSummary,
  runningAgentsVersion,
  subscribeRunningAgents,
} from "../lib/runningAgents";
import { activateAgentFromSidebar } from "../lib/agentActivation";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import {
  agentRuntimeConfigVersion,
  getAgentRuntimeConfigState,
  retryAgentRuntimeConfig,
  subscribeAgentRuntimeConfig,
} from "../lib/agentRuntimeConfig";
import { AgentNativeObservationRow } from "./AgentNativeObservationRow";
import { mainStateForProjection, mainStateIsWaiting, type AgentMainState } from "../lib/agentMainStatus";
import { usesObservationFeed, localObservationFor, nativeObservationVersion, subscribeNativeObservation } from "../lib/nativeObservationStore";
import { AgentRuntimeConfigDialog } from "./AgentRuntimeConfigDialog";
import { ProjectAccessDialog } from "./ProjectAccessDialog";
import { ProjectEditDialog, type ProjectEditInitial } from "./ProjectEditDialog";
import { ProjectLaunchDialog } from "./ProjectLaunchDialog";
import { useTerminalTabs } from "../lib/terminalTabs";
import { AgentControlRequestButton } from "./AgentControlRequestButton";
import { useOptionalAppNavigation } from "./AppNavigation";
import type { NavigationAgentOrigin } from "../lib/appNavigation";
import "./AgentsSidebar.css";

/** 内联展开的最小容器宽度:侧栏固定占 34%(此时 ~163px)+ Chat
 *  可用下限 ~300px。低于该值展开态改渲染浮层抽屉(覆盖在 Chat 上、
 *  可关),Chat 保持全宽可读。jsdom 里 clientWidth 恒为 0 —— 0 视为
 *  「不可测」按不窄处理,单测不受布局影响。 */
const INLINE_MIN_WIDTH = 480;

/** 卡片副标题行(tab 标题)。pane 消失(tab 被关)时不显示 ——
 *  条目本身由事件/snapshot 清理兜底。
 *  2026-09-20 降噪(用户拍板):只在 tab 被用户重命名(customTitle
 *  非空)时显示 —— 默认进程名标题(zsh/kimi/…)与实例名 + cwd 行
 *  信息重复,是噪声;重命名过的 tab 保留「卡片 ↔ tab」锚点。 */
function usePaneSubtitle(paneId: string): string {
  return useStore((s) => {
    const found = findPaneById(s.terminal.tabs, paneId);
    if (!found) return "";
    return found.tab.customTitle?.trim() ?? "";
  });
}

export function AgentsSidebar({
  docked = false,
  dockedWidth,
  inlineWidth,
  onInlineWidthChange,
  overlayMode,
  onOpenPending,
  onManage,
}: {
  docked?: boolean;
  /** docked(terminal 满屏)展开面板宽度(2026-09-20 可调):App 侧
   *  拖拽把手维护,缺省 200(CSS 同款默认值)。非 docked 忽略。 */
  dockedWidth?: number;
  /** 内联(Chat 可见)侧栏的手动 px 宽度(2026-09-20 用户拍板 B):
   *  null/缺省 = 维持 CSS min(34%,280px) 比例现状;拖拽把手
   *  (agents-inline-resize,仅内联展开态渲染)拖动后切到 px 值。
   *  会话级(App state,不落 persist)。 */
  inlineWidth?: number | null;
  onInlineWidthChange?: (w: number) => void;
  overlayMode?: boolean;
  onOpenPending?: (paneId: string) => void;
  onManage?: () => void;
}) {
  const { t } = useTranslation();
  const navigation = useOptionalAppNavigation();
  const { createTab } = useTerminalTabs();
  const workspaceVisible = !navigation || navigation.location.kind === "workspace";
  const open = useStore((s) => s.agentsSidebarOpen);
  const codingMode = useStore((s) => s.codingMode);
  const setOpen = useStore((s) => s.setAgentsSidebarOpen);
  const boundPaneId = useStore((s) => s.agentTarget?.tabId ?? null);
  const workspaceProjects = useStore((s) => s.workspaceProjects);
  const autoProjectCollapsed = useStore((s) => s.autoProjectCollapsed);
  const terminalTabs = useStore((s) => s.terminal.tabs);
  // 模块级 Map 的非 React 状态 → useSyncExternalStore(Task 3 的
  // version 计数器当 getSnapshot,订阅器范式同 TabStrip 角标)。
  const runningAgentsVer = useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  useSyncExternalStore(subscribePeerDevices, peerDevicesVersion);
  const nativeObservationVer = useSyncExternalStore(subscribeNativeObservation, nativeObservationVersion);
  // 运行中 Agent 实例级运行时配置(2026-10-29 Task 5):待生效队列的版本
  // 计数器。卡片上的「待生效 / 执行中 / 失败」由这个易失队列驱动 ——
  // **不是**草稿值(草稿只活在弹窗里),也不落 persist。
  useSyncExternalStore(subscribeAgentRuntimeConfig, agentRuntimeConfigVersion);
  const gitProjectCacheVer = useSyncExternalStore(subscribeGitProjectCache, gitProjectCacheVersion);
  const allAgents = useMemo(() => {
    void runningAgentsVer;
    return listRunningAgents();
  }, [runningAgentsVer]);
  // codingMode === false 时仍显示本机 AGY 与已授权远程 Agent（可只读看屏/看报、人工回答确认菜单）。
  const list = useMemo(
    () => (codingMode ? allAgents : allAgents.filter((a) => !!a.origin || isTerminalOnlyAgent(a.agentId))),
    [codingMode, allAgents],
  );
  const canOpen = codingMode || list.length > 0;
  const summaryAgents = canOpen ? list : allAgents;
  const summary = useMemo(() => runningAgentsSummary(summaryAgents), [summaryAgents]);
  const observationsEnabled = usesObservationFeed();
  const observedStates = useMemo(() => {
    void nativeObservationVer;
    return new Map(
      summaryAgents
        .filter((agent) => observationsEnabled && !agent.origin && !isTerminalOnlyAgent(agent.agentId))
        .map((agent) => {
          const pane = findPaneById(terminalTabs, agent.paneId)?.pane;
          const projection = localObservationFor(agent.paneId, pane?.sessionId, agent.agentId, agent.generation)?.projection;
          return [agent.paneId, projection ? mainStateForProjection(projection) : "unknown"] as const;
        }),
    );
  }, [nativeObservationVer, observationsEnabled, summaryAgents, terminalTabs]);
  const observedWaitingByPane = useMemo(() => {
    if (!observationsEnabled) return undefined;
    const map = new Map<string, boolean>();
    for (const [paneId, state] of observedStates) {
      if (state !== "unknown" && state !== "conflict") {
        map.set(paneId, mainStateIsWaiting(state));
      }
    }
    return map;
  }, [observationsEnabled, observedStates]);
  const anyWaiting = useMemo(() => (
    observationsEnabled
      ? summaryAgents.some((agent) => {
          if (agent.origin || isTerminalOnlyAgent(agent.agentId)) {
            return agent.state === "waiting" || agent.agyState === "waiting";
          }
          const state = observedStates.get(agent.paneId);
          return state && state !== "unknown" && state !== "conflict"
            ? mainStateIsWaiting(state)
            : agent.state === "waiting" || agent.agyState === "waiting";
        })
      : summary.anyWaiting
  ), [observationsEnabled, summaryAgents, observedStates, summary.anyWaiting]);

  const paneCwdById = useMemo(() => {
    const map = new Map<string, string>();
    for (const tab of terminalTabs) {
      for (const pane of Object.values(tab.panes)) {
        if (pane.cwd) map.set(pane.id, pane.cwd);
      }
    }
    return map;
  }, [terminalTabs]);

  const gitByCwd = useMemo(() => {
    void gitProjectCacheVer;
    return getGitProjectCacheSnapshot();
  }, [gitProjectCacheVer]);
  const ungroupedLabel = t("agentsSidebar.projects.ungrouped");
  const groups = useMemo(
    () =>
      buildProjectGroups({
        agents: list,
        paneCwdById,
        gitByCwd,
        savedProjects: workspaceProjects,
        autoProjectCollapsed,
        codingMode,
        ungroupedLabel,
        observedWaitingByPane,
      }),
    [list, paneCwdById, gitByCwd, workspaceProjects, autoProjectCollapsed, codingMode, ungroupedLabel, observedWaitingByPane],
  );

  const localCwds = useMemo(() => {
    const set = new Set<string>();
    for (const a of list) {
      if (a.origin) continue;
      const cwd = paneCwdById.get(a.paneId)?.trim();
      if (cwd) set.add(cwd);
    }
    return Array.from(set).sort();
  }, [list, paneCwdById]);
  const localCwdsKey = localCwds.join("\0");

  // 2026-10-29 Task 5:实例级配置弹窗。同刻只开一个(多开会让「改错
  // 实例」的风险上升);null = 未打开。**打开瞬间的身份**一并定格 ——
  // 弹窗期间前台换人 / 实例退出 / **同类型换实例**都必须判为失效,不能
  // 跟着侧栏列表漂移(agentId 分不出同类型的两个实例)。
  const [configTarget, setConfigTarget] = useState<{
    paneId: string;
    agentId: string;
    instanceId: string;
  } | null>(null);
  // 各卡片配置按钮的 DOM 引用 —— 弹窗关闭后把焦点还给触发它的那个按钮
  // (原生 dialog 在浏览器里会自己还焦点;jsdom 不会,这里显式补齐,
  // 两边行为一致)。
  const configButtons = useRef(new Map<string, HTMLButtonElement | null>());
  // 阶段二:项目能力接入对话框(仅本地实例)。同刻只开一个;打开时冻结
  // 实例 ID,同类型换实例后弹窗失效(后端仍按 generation 复验)。
  const [accessTarget, setAccessTarget] = useState<{
    paneId: string;
    agentId: string;
    instanceId: string;
  } | null>(null);
  const [projectEditTarget, setProjectEditTarget] = useState<{
    mode: "create" | "edit" | "promote";
    initial?: ProjectEditInitial;
  } | null>(null);
  const [projectLaunchGroup, setProjectLaunchGroup] = useState<ProjectGroup | null>(null);

  // 窄距检测:观察宿主 .chat-pane-inner(本组件的直接父级)宽度。
  // 宽度由外层 chatWidth% 决定,与本组件渲染形态无反馈环。
  // useLayoutEffect:首帧绘制前完成测量 —— 窄窗口 + 持久化 open=true 时,
  // 若等 useEffect 会先按内联展开渲一帧(挤压 Chat)再跳回 rail,闪一下。
  // docked(terminal 满屏持久显示)恒为内联语义,不存在窄距浮层,跳过测量。
  const [measuredNarrow, setMeasuredNarrow] = useState(false);
  // 窄距浮层态的展开是 transient 本地态(2026-09-15 二次布局修订):
  // 持久化的 agentsSidebarOpen 只管内联(宽)态与 docked 态。窄窗口下
  // 抽屉一展开就盖住大半 Chat(~450px pane 里抽屉 240px),重启/变窄时把
  // 持久化 open 原样恢复等于一进来 Chat 就不可用 —— 所以窄距只认「本次
  // 显式点 rail 打开」,关掉不写回偏好,变回宽窗口仍按偏好还原内联展开。
  const [overlayOpen, setOverlayOpen] = useState(false);
  // 远程视图(2026-10-16,Task 12):点远程卡片进来的只读详情(设备名 +
  // 状态 + 摘要),替换卡片列表渲染;收起侧栏时一并清掉(下次展开回列表)。
  const [remoteViewPaneId, setRemoteViewPaneId] = useState<string | null>(null);
  const rootRef = useRef<HTMLElement | null>(null);
  const restoreRailFocus = useRef(false);
  // 内联拖拽把手的「监听已挂载」守卫(见把手 onMouseDown 注释)。
  const inlineDragAttached = useRef(false);
  useLayoutEffect(() => {
    if (docked || overlayMode !== undefined) return;
    const host = rootRef.current?.parentElement;
    if (!host) return;
    const measure = () => {
      const w = host.clientWidth;
      setMeasuredNarrow(w > 0 && w < INLINE_MIN_WIDTH);
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(host);
    return () => ro.disconnect();
  }, [docked, overlayMode]);

  const narrow = overlayMode ?? (!docked && measuredNarrow);

  // 离开窄距或工作区时清掉浮层本地态，隐藏工作区不保留键盘所有权。
  useEffect(() => {
    if (!narrow || !workspaceVisible) setOverlayOpen(false);
  }, [narrow, workspaceVisible]);

  // 内联态(宽窗口 / docked):开合就是持久化偏好本身(默认展开,收起
  // 写回 false 记住);窄距浮层态只动本地 overlayOpen,不碰偏好。
  // 收起时顺带清远程视图(它是面板内的详情页,下次展开回卡片列表)。
  const close = () => {
    restoreRailFocus.current = true;
    setRemoteViewPaneId(null);
    if (narrow) setOverlayOpen(false);
    else setOpen(false);
  };
  const openOverlay = () => {
    if (narrow) setOverlayOpen(true);
    else setOpen(true);
  };

  // 2026-10-29 Task 5:实例级配置弹窗的开关。关闭时把焦点还给触发按钮
  // (键盘用户不会因为开一次弹窗就丢焦点位置)。
  const openConfig = (paneId: string, agentId: string, instanceId: string) =>
    setConfigTarget({ paneId, agentId, instanceId });
  const closeConfig = () => {
    const paneId = configTarget?.paneId;
    setConfigTarget(null);
    if (!paneId) return;
    configButtons.current.get(paneId)?.focus();
  };

  // 项目新建/编辑/启动弹窗关闭时把焦点还给触发按钮（或 <details> 的 <summary>）。
  const projectDialogOpenerRef = useRef<HTMLElement | null>(null);
  const captureProjectDialogOpener = (el: HTMLElement | null) => {
    if (!el) return;
    const summary = el.closest("details")?.querySelector<HTMLElement>("summary");
    projectDialogOpenerRef.current = summary ?? el;
  };
  const restoreProjectDialogFocus = () => {
    const target = projectDialogOpenerRef.current;
    projectDialogOpenerRef.current = null;
    if (target?.isConnected) {
      target.focus();
    }
  };
  const closeProjectEdit = () => {
    setProjectEditTarget(null);
    restoreProjectDialogFocus();
  };
  const closeProjectLaunch = () => {
    setProjectLaunchGroup(null);
    restoreProjectDialogFocus();
  };

  // 用户直接操作的本机 AGY 可独立查看。协作卡片与操作仍需 Coding。
  const expanded = canOpen && (narrow ? workspaceVisible && overlayOpen : open);
  const prevExpandedRef = useRef(expanded);
  useEffect(() => {
    const reopened = expanded && !prevExpandedRef.current;
    prevExpandedRef.current = expanded;
    if (!expanded || localCwds.length === 0) return;
    void requestGitProjectResolve(localCwds, reopened ? { force: true } : undefined);
  }, [expanded, localCwdsKey]);

  useEffect(() => {
    if (!expanded || !workspaceVisible || localCwds.length === 0) return;
    const onFocus = () => {
      void requestGitProjectResolve(localCwds, { force: true });
    };
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [expanded, workspaceVisible, localCwdsKey]);

  // 命中已保存 Git 项目的本机运行目录顺带记入 knownDirs，便于空态快捷启动。
  // 一次性按项目汇总并计算稳定有界（≤16）的目标列表，避免多目录或 17+ 活跃目录
  // 在 16 条容量上限处循环驱逐与重渲染。
  useEffect(() => {
    const updates: Array<{ projectId: string; activeDirs: string[] }> = [];
    for (const group of groups) {
      if (!group.saved || !group.savedProjectId || group.kind !== "git") continue;
      const activeDirs: string[] = [];
      for (const item of group.agents) {
        if (item.agent.origin) continue;
        const dir = item.topLevel || item.cwd;
        if (dir) activeDirs.push(dir);
      }
      if (activeDirs.length > 0) {
        updates.push({ projectId: group.savedProjectId, activeDirs });
      }
    }
    if (updates.length > 0) {
      useStore.getState().syncProjectKnownDirs(updates);
    }
  }, [groups]);

  const toggleGroupCollapsed = (group: ProjectGroup) => {
    const st = useStore.getState();
    if (group.saved && group.savedProjectId) {
      st.toggleWorkspaceProjectCollapsed(group.savedProjectId);
    } else {
      st.toggleAutoProjectCollapsed(group.key);
    }
  };

  const handleDeleteProject = async (group: ProjectGroup) => {
    if (!group.savedProjectId) return;
    const ok = await askConfirm({
      message: t("agentsSidebar.projects.deleteConfirm", { name: group.name }),
    });
    if (ok) {
      useStore.getState().removeWorkspaceProject(group.savedProjectId);
    }
  };
  useLayoutEffect(() => {
    if (!expanded && restoreRailFocus.current) {
      restoreRailFocus.current = false;
      if (workspaceVisible) rootRef.current?.focus();
    }
  }, [expanded, workspaceVisible]);
  useEffect(() => {
    if (!narrow || !expanded) return;
    rootRef.current?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229
        || [...document.querySelectorAll("dialog[open], .app-menu, [data-navigation-overlay], .confirm-dialog-overlay")]
          .some((element) => element !== rootRef.current && !element.closest("[inert], [hidden]"))) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopImmediatePropagation();
        restoreRailFocus.current = true;
        setRemoteViewPaneId(null);
        setOverlayOpen(false);
      } else if (event.key === "Tab") {
        const controls = Array.from(rootRef.current?.querySelectorAll<HTMLElement>(
          'button:not(:disabled), summary, input:not(:disabled), [tabindex="0"]',
        ) ?? []).filter((element) => !element.closest("details:not([open])") || element.tagName === "SUMMARY");
        const index = controls.indexOf(document.activeElement as HTMLElement);
        if (index === -1 || (event.shiftKey ? index === 0 : index === controls.length - 1)) {
          event.preventDefault();
          (event.shiftKey ? controls.at(-1) : controls[0])?.focus();
        }
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [narrow, expanded]);
  if (!expanded) {
    return (
      <button
        ref={(el) => {
          rootRef.current = el;
        }}
        type="button"
        className={`agents-rail${anyWaiting ? " agents-rail--waiting" : ""}${!canOpen ? " agents-rail--disabled" : ""}`}
        data-testid="agents-sidebar-rail"
        aria-disabled={!canOpen}
        title={canOpen ? t("agentsSidebar.open") : t("agentsSidebar.codingRequired")}
        onClick={() => {
          if (!canOpen) return;
          openOverlay();
        }}
      >
        <span aria-hidden="true">›</span>
        {summary.count > 0 && <span className="agents-rail-badge">{summary.count}</span>}
      </button>
    );
  }
  return (
    <>
      {/* 窄距浮层态补背板(2026-09-15 布局修复):小窗口下 240px 抽屉会盖住
          大半 Chat,只能靠 ‹ 或点卡片脱困 —— 空列表时尤其无解。背板点击
          即关,与点卡片联动后顺手收起同款「用完即走」语义。内联态无背板
          (不遮任何东西)。浮层态的关闭只清本地 overlayOpen,不动持久化
          偏好(那是宽窗口内联态的)。 */}
      {narrow && (
        <div
          className="agents-sidebar-backdrop"
          data-testid="agents-sidebar-backdrop"
          onClick={close}
        />
      )}
      <div
        ref={(el) => {
          rootRef.current = el;
        }}
        className={`agents-sidebar${narrow ? " agents-sidebar--overlay" : ""}${docked ? " agents-sidebar--docked" : ""}`}
        style={
          docked && !narrow
            ? dockedWidth !== undefined
              ? { width: dockedWidth }
              : undefined
            : // 窄距浮层态不吃 inlineWidth:内联 style 会压过
              // .agents-sidebar--overlay 的 min(240px,85%),拖宽后缩窗
              // 抽屉仍以拖拽 px 渲染、盖住整个 Chat(round-2 复审)。
              !narrow && inlineWidth != null
              ? { width: inlineWidth }
              : undefined
        }
        data-testid="agents-sidebar"
        tabIndex={narrow ? -1 : undefined}
        data-navigation-overlay={narrow ? true : undefined}
        role={narrow ? "dialog" : "complementary"}
        aria-label={t("agentsSidebar.title")}
      >
      <div className="agents-sidebar-header">
        <span>{t("agentsSidebar.title")}</span>
        <div className="agents-sidebar-header-actions">
        {codingMode && (
          <button
            type="button"
            className="agents-sidebar-add icon-btn"
            title={t("agentsSidebar.projects.add")}
            aria-label={t("agentsSidebar.projects.add")}
            data-testid="agents-sidebar-add-project"
            onClick={(event) => {
              captureProjectDialogOpener(event.currentTarget);
              setProjectEditTarget({ mode: "create" });
            }}
          >
            <WorkspaceIcon name="plus" size={14} />
          </button>
        )}
        {onManage && <button type="button" className="agents-sidebar-manage icon-btn"
          title={t("chat:workspace.manageAgents")} aria-label={t("chat:workspace.manageAgents")}
          data-testid="agents-btn" onClick={() => { if (narrow) close(); onManage(); }}>
          <WorkspaceIcon name="settings" />
        </button>}
        <button
          type="button"
          className="agents-sidebar-collapse"
          data-testid="agents-sidebar-collapse"
          title={t("agentsSidebar.close")}
          onClick={close}
        >
          ‹
        </button>
        </div>
      </div>
      {remoteViewPaneId ? (
        <RemoteAgentView
          paneId={remoteViewPaneId}
          onBack={() => setRemoteViewPaneId(null)}
        />
      ) : (
      <>
      {groups.length === 0 && (
        <p className="agents-sidebar-empty">{t("agentsSidebar.empty")}</p>
      )}
      {groups.map((group) => {
        const count = group.agents.length;
        const collapsedWaiting = group.collapsed && group.anyWaiting;
        const canLaunch =
          codingMode && (group.kind === "git" || group.kind === "directory");
        const canManageGroup =
          codingMode &&
          (group.kind === "git" || group.kind === "directory");
        const headerTooltip =
          group.kind === "git"
            ? group.repoKey || group.name
            : group.directoryPath || group.name;
        const toggleAriaLabel = t(
          group.anyWaiting
            ? "agentsSidebar.projects.toggleLabelWaiting"
            : "agentsSidebar.projects.toggleLabel",
          { name: group.name, count },
        );
        return (
          <section
            key={group.key}
            className={`project-group${group.collapsed ? " project-group--collapsed" : ""}${collapsedWaiting ? " project-group--waiting" : ""}`}
            data-testid={`project-group-${group.key}`}
          >
            <div className="project-group-header">
              <button
                type="button"
                className="project-group-toggle"
                aria-expanded={!group.collapsed}
                aria-label={toggleAriaLabel}
                title={headerTooltip}
                data-testid={`project-group-toggle-${group.key}`}
                onClick={() => toggleGroupCollapsed(group)}
              >
                <span
                  className={`project-group-chevron${group.collapsed ? " project-group-chevron--collapsed" : ""}`}
                  aria-hidden="true"
                >
                  ▾
                </span>
                <span className="project-group-icon" aria-hidden="true">
                  {group.kind === "git" ? <GitRepoIcon size={12} /> : <FolderIcon size={12} />}
                </span>
                <span className="project-group-name">{group.name}</span>
                {group.kind === "remote_directory" && group.deviceName && (
                  <span className="project-group-device" title={group.deviceName}>
                    {group.deviceName}
                  </span>
                )}
              </button>
              <span
                className={`project-group-count${collapsedWaiting ? " project-group-count--waiting" : ""}`}
                data-testid={`project-group-count-${group.key}`}
              >
                {count}
              </span>
              {canLaunch && (
                <button
                  type="button"
                  className="project-group-action"
                  title={t("agentsSidebar.projects.launchTask")}
                  aria-label={t("agentsSidebar.projects.launchTask")}
                  data-testid={`project-group-launch-${group.key}`}
                  onClick={(e) => {
                    e.stopPropagation();
                    captureProjectDialogOpener(e.currentTarget);
                    setProjectLaunchGroup(group);
                  }}
                >
                  <WorkspaceIcon name="plus" size={12} />
                </button>
              )}
              {canManageGroup && (
                <details
                  className="project-group-more"
                  onClick={(event) => event.stopPropagation()}
                >
                  <summary
                    data-testid={`project-group-more-${group.key}`}
                    title={t("chat:workspace.more")}
                    aria-label={t("chat:workspace.more")}
                  >
                    <WorkspaceIcon name="more" size={13} />
                  </summary>
                  <div className="project-group-more-actions">
                    {group.saved ? (
                      <>
                        <button
                          type="button"
                          className="agents-card-config"
                          data-testid={`project-group-edit-${group.key}`}
                          onClick={(event) => {
                            event.stopPropagation();
                            captureProjectDialogOpener(event.currentTarget);
                            event.currentTarget.closest("details")?.removeAttribute("open");
                            setProjectEditTarget({
                              mode: "edit",
                              initial: {
                                projectId: group.savedProjectId,
                                kind: group.kind === "git" ? "git" : "directory",
                                name: group.name,
                                repoKey: group.repoKey,
                                repoUrl: group.repoUrl,
                                directoryPath: group.directoryPath,
                              },
                            });
                          }}
                        >
                          {t("agentsSidebar.projects.editProject")}
                        </button>
                        <button
                          type="button"
                          className="agents-card-config project-group-delete-btn"
                          data-testid={`project-group-delete-${group.key}`}
                          onClick={(event) => {
                            event.stopPropagation();
                            event.currentTarget.closest("details")?.removeAttribute("open");
                            void handleDeleteProject(group);
                          }}
                        >
                          {t("agentsSidebar.projects.deleteProject")}
                        </button>
                      </>
                    ) : (
                      <button
                        type="button"
                        className="agents-card-config"
                        data-testid={`project-group-save-${group.key}`}
                        onClick={(event) => {
                          event.stopPropagation();
                          captureProjectDialogOpener(event.currentTarget);
                          event.currentTarget.closest("details")?.removeAttribute("open");
                          setProjectEditTarget({
                            mode: "promote",
                            initial: {
                              autoGroupKey: group.key,
                              kind: group.kind === "git" ? "git" : "directory",
                              name: group.name,
                              repoKey: group.repoKey,
                              repoUrl: group.repoUrl,
                              directoryPath: group.directoryPath,
                              knownDirs: group.localDirs,
                            },
                          });
                        }}
                      >
                        {t("agentsSidebar.projects.saveProject")}
                      </button>
                    )}
                  </div>
                </details>
              )}
            </div>
            {!group.collapsed && (
              <div className="project-group-body">
                {group.agents.length === 0 ? (
                  <div className="project-group-empty">
                    <span>{t("agentsSidebar.projects.emptyGroup")}</span>
                    {canLaunch && (
                      <button
                        type="button"
                        className="project-group-empty-launch"
                        data-testid={`project-group-empty-launch-${group.key}`}
                        onClick={(event) => {
                          captureProjectDialogOpener(event.currentTarget);
                          setProjectLaunchGroup(group);
                        }}
                      >
                        {t("agentsSidebar.projects.launchShort")}
                      </button>
                    )}
                  </div>
                ) : (
                  group.agents.map((item) => {
                    const a = item.agent;
                    const terminalOnly = isTerminalOnlyAgent(a.agentId);
                    const observedState = a.agyState ? undefined : observedStates.get(a.paneId);
                    const cardState = a.agyState
                      ? a.agyState === "waiting"
                        ? "waiting"
                        : a.agyState === "idle" || a.agyState === "done"
                          ? "idle"
                          : "running"
                      : observedState
                        ? mainStateIsWaiting(observedState)
                          ? "waiting"
                          : observedState === "idle_candidate"
                            ? "idle"
                            : "running"
                        : a.state;
                    return (
        <div
          key={a.paneId}
          className={`agents-card agents-card--${cardState}`}
          data-testid={`agents-sidebar-item-${a.paneId}`}
          onClick={() => {
            // 共用绑定入口，远程目标不切本机 PTY。
            activateAgentFromSidebar(a.paneId);
            // 浮层抽屉态(窄距):点卡片 = 跳去那个 agent,抽屉留着会盖住
            // Chat 输入框,联动完成后顺手收起(点卡片本身就是一次明确的
            // 「用完」动作;内联态不动 —— 宽窗口内联与 docked 都不遮任何
            // 内容,用户排布局时列表要一直看得见)。
            if (narrow) setOverlayOpen(false);
          }}
        >
          <div className="agents-card-title">
            <button type="button" className="agents-card-name" id={`agent-source-${a.paneId}`}>{a.instanceId}</button>
            {boundPaneId === a.paneId && (
              <span className="agents-card-bound">{t("agentsSidebar.bound")}</span>
            )}
            {!terminalOnly && <details className="agents-card-more" onClick={(event) => event.stopPropagation()}>
              <summary data-testid={`agents-card-more-${a.paneId}`} title={t("chat:workspace.more")} aria-label={t("chat:workspace.more")}>
                <WorkspaceIcon name="more" />
              </summary>
              <div className="agents-card-more-actions">
            {navigation && <button type="button" className="agents-card-config"
              data-testid={`agents-default-settings-${a.paneId}`}
              onClick={(event) => {
                event.stopPropagation();
                const current = getRunningAgent(a.paneId);
                const pane = findPaneById(useStore.getState().terminal.tabs, a.paneId)?.pane;
                const identity: NavigationAgentOrigin | undefined = current?.origin
                  ? current.generation ? {
                    kind: "remote", paneId: current.paneId, deviceId: current.origin.deviceId,
                    agentId: current.agentId, generation: current.generation,
                  } : undefined
                  : current && pane ? {
                    kind: "local", paneId: current.paneId, sessionId: pane.sessionId,
                    agentId: current.agentId, instanceSeq: current.seq,
                  } : undefined;
                event.currentTarget.closest("details")?.removeAttribute("open");
                if (narrow) setOverlayOpen(false);
                void navigation.navigate({ kind: "settings", page: "agents", agentId: a.agentId }, {
                  location: { kind: "workspace" },
                  ...(identity ? { agent: identity, focusId: `agent-source-${a.paneId}` } : {}),
                });
              }}>
              <WorkspaceIcon name="settings" size={14} />
              <span>{t("settings:agents.gateway.defaultModel")}</span>
            </button>}
            {a.origin && (
              <button
                type="button"
                className="agents-card-config"
                data-testid={`agents-remote-output-open-${a.paneId}`}
                title={t("chat:agentAccess.viewOutput")}
                aria-label={t("chat:agentAccess.viewOutput")}
                onClick={(e) => { e.stopPropagation(); setRemoteViewPaneId(a.paneId); }}
              >↗</button>
            )}
            {/* 2026-10-29 Task 5:实例级配置入口(仅本地实例)。独立按钮
                —— 不替代卡片点击的 activate 联动,故整行 stopPropagation。 */}
            {!a.origin && (
              <button
                ref={(el) => {
                  configButtons.current.set(a.paneId, el);
                }}
                type="button"
                className="agents-card-config"
                data-testid={`agent-runtime-config-open-${a.paneId}`}
                title={t("chat:runtimeConfig.openHint")}
                aria-label={t("chat:runtimeConfig.openHint")}
                onClick={(e) => {
                  e.stopPropagation();
                  openConfig(a.paneId, a.agentId, a.instanceId);
                }}
              >
                <WorkspaceIcon name="settings" size={14} />
                <span>{t("chat:runtimeConfig.openHint")}</span>
              </button>
            )}
            {!a.origin && (
              <button
                type="button"
                className="agents-card-config"
                data-testid={`project-access-open-${a.paneId}`}
                title={t("chat:projectAccess.openHint")}
                aria-label={t("chat:projectAccess.openHint")}
                onClick={(e) => {
                  e.stopPropagation();
                  setAccessTarget({
                    paneId: a.paneId,
                    agentId: a.agentId,
                    instanceId: a.instanceId,
                  });
                }}
              >
                <FolderIcon size={14} />
                <span>{t("chat:projectAccess.openHint")}</span>
              </button>
            )}
            {!a.origin && <AgentNativeObservationRow key={`${a.paneId}:${a.generation}`} paneId={a.paneId} agentId={a.agentId} generation={a.generation} />}
              </div>
            </details>}
          </div>
          <div className="agents-card-meta">
            {a.agyState ? (
              <span className={`agents-pill agents-pill--${a.agyState}`}>
                {t(`chat:antigravityState.${a.agyState}`)}
              </span>
            ) : (
              <AgentStatePill paneId={a.paneId} legacyState={a.state} observedState={observedStates.get(a.paneId)} />
            )}
            <span className="agents-card-device" data-testid={`agents-card-device-${a.paneId}`}
              title={a.origin ? t("agentsSidebar.remoteFrom", { device: a.origin.deviceName }) : undefined}>
              {a.origin?.deviceName || t("chat:workspace.local")}
            </span>
            {a.origin && a.accessMode === "observe" && (
              <span className="agents-pill agents-pill--observe" data-testid={`agents-card-observe-${a.paneId}`}>
                {t("agentsSidebar.observeOnly")}
              </span>
            )}
            {!terminalOnly && <PaneQueueBadge paneId={a.paneId} />}
            {!a.origin && !terminalOnly && <AgentControlRequestButton paneId={a.paneId} compact />}
          </div>
          {/* 2026-10-17(跨机卡片字段对齐):远程卡片用 peer 帧带来的
              cwd / project 渲染同名行(只读);副标题是本地 tab 重命名
              的 UI 锚点,不跨机。 */}
          {a.origin ? (
            <>
              <RemoteProjectLine paneId={a.paneId} project={a.project} />
              <RemoteCwdLine paneId={a.paneId} cwd={a.cwd} />
              {item.branch && <PaneBranchLine paneId={a.paneId} branch={item.branch} />}
            </>
          ) : (
            <>
              <PaneProjectLine paneId={a.paneId} />
              <PaneCwdLine paneId={a.paneId} />
              {item.branch && <PaneBranchLine paneId={a.paneId} branch={item.branch} />}
              <PaneSubtitleLine paneId={a.paneId} />
            </>
          )}
          {a.status && <PaneStatusLine paneId={a.paneId} status={a.status} />}
          {/* 2026-10-29 Task 5:实例级配置的待生效 / 执行中 / 失败状态
              (数据源 = 易失队列,不是草稿)。远程实例只读,无此行。 */}
          {!a.origin && !terminalOnly && <AgentRuntimeConfigStateRow paneId={a.paneId} />}
          {a.excerpt && (
            <div className="agents-card-excerpt">
              {a.excerptSticky && (
                <span
                  className="agents-card-recent"
                  data-testid={`agents-card-recent-${a.paneId}`}
                >
                  {t("agentsSidebar.recentActivity")}
                </span>
              )}
              {a.excerpt}
            </div>
          )}
          {a.origin && a.state === "waiting" && !canAnswerAgentInteraction(a) && (
            <p className="agents-remote-view-hint">{agentInteractionUnavailableReason(a)}</p>
          )}
          {a.agyState === "waiting" && <p className="hint">{t("chat:agentAccess.useNativeTerminal")}</p>}
          {a.state === "waiting" && !terminalOnly && onOpenPending && (
            <div className="agents-card-options" onClick={(e) => e.stopPropagation()}>
              <button type="button" data-testid={`agents-sidebar-pending-${a.paneId}`}
                onClick={() => { if (narrow) setOverlayOpen(false); onOpenPending(a.paneId); }}>
                {t("chat:pendingDecisions.title")}
              </button>
            </div>
          )}
        </div>
                    );
                  })
                )}
              </div>
            )}
          </section>
        );
      })}
      </>
      )}
      </div>
      {/* 内联侧栏拖拽把手(2026-09-20 用户拍板 B):仅内联展开态(非
          docked、非窄距浮层)渲染,拖动把宽度从 CSS 34% 比例切到手动
          px(经 onInlineWidthChange 回写 App 会话态)。自含监听:
          mousedown 记起点,mousemove 调宽(clamp 160–480),mouseup
          收尾。 */}
      {!docked && !narrow && onInlineWidthChange && (
        <div
          className="agents-inline-resize"
          data-testid="agents-inline-resize"
          title={t("dragToResize")}
          onMouseDown={(e) => {
            if (e.button !== 0) return; // 只响应左键,右/中键不进入拖拽
            // 防重复挂载(round-2 复审,同 TabStrip dragListenersAttached
            // 先例):第一次 mouseup 未到时再来一次 mousedown(如触控板
            // 二次点按),不加守卫会叠两对 window 监听、startX 基线互相
            // 打架;ref 保证一次拖拽周期内监听至多挂一份。
            if (inlineDragAttached.current) return;
            inlineDragAttached.current = true;
            e.preventDefault();
            const startX = e.clientX;
            const startW = rootRef.current?.getBoundingClientRect().width ?? 200;
            document.body.style.cursor = "col-resize";
            document.body.style.userSelect = "none";
            const onMove = (ev: MouseEvent) => {
              onInlineWidthChange(
                Math.min(480, Math.max(160, Math.round(startW + ev.clientX - startX))),
              );
            };
            const onUp = () => {
              inlineDragAttached.current = false;
              document.body.style.cursor = "";
              document.body.style.userSelect = "";
              window.removeEventListener("mousemove", onMove);
              window.removeEventListener("mouseup", onUp);
            };
            window.addEventListener("mousemove", onMove);
            window.addEventListener("mouseup", onUp);
          }}
        />
      )}
      {/* 2026-10-29 Task 5:实例级配置弹窗(原生 <dialog> 顶层弹层)。
          挂在侧栏组件末尾 —— 与卡片列表同级,不受侧栏 overflow 影响。 */}
      {codingMode && configTarget && (
        <AgentRuntimeConfigDialog
          key={configTarget.paneId}
          paneId={configTarget.paneId}
          agentId={configTarget.agentId}
          instanceId={configTarget.instanceId}
          onClose={closeConfig}
        />
      )}
      {codingMode && accessTarget && (
        <ProjectAccessDialog
          key={`access-${accessTarget.paneId}`}
          paneId={accessTarget.paneId}
          agentId={accessTarget.agentId}
          instanceId={accessTarget.instanceId}
          onClose={() => setAccessTarget(null)}
        />
      )}
      {codingMode && projectEditTarget && (
        <ProjectEditDialog
          key={`edit-${projectEditTarget.mode}-${projectEditTarget.initial?.projectId ?? projectEditTarget.initial?.autoGroupKey ?? "new"}`}
          mode={projectEditTarget.mode}
          initial={projectEditTarget.initial}
          onClose={closeProjectEdit}
        />
      )}
      {codingMode && projectLaunchGroup && (
        <ProjectLaunchDialog
          key={`launch-${projectLaunchGroup.key}`}
          group={projectLaunchGroup}
          createTab={createTab}
          onClose={closeProjectLaunch}
          onLaunched={() => {
            if (narrow) setOverlayOpen(false);
          }}
        />
      )}
    </>
  );
}

/** 2026-10-29 Task 5:卡片上的实例级配置状态行(待生效 / 执行中 / 失败)。
 *
 * 数据源是 `agentRuntimeConfig` 的易失队列(Task 1):pending = 已保存、
 * 等该实例空闲后自动执行;applying = 正在执行;error = 可见错误 + 手动
 * 重试(不无限自动重试,spec §3.2)。
 *
 * **不渲染草稿值** —— 弹窗里的选择只存在于弹窗;卡片上的模型 / 思考 /
 * Permission 一律来自 watcher 观察到的真实状态。
 */
function AgentRuntimeConfigStateRow({ paneId }: { paneId: string }) {
  const { t } = useTranslation();
  const state = getAgentRuntimeConfigState(paneId);
  if (!state) return null;
  if (state.phase === "error") {
    return (
      <div
        className="agents-card-runtime agents-card-runtime--error"
        data-testid={`agent-runtime-config-state-${paneId}`}
      >
        <span className="agents-pill agents-pill--runtime-error">
          {t("chat:runtimeConfig.error")}
        </span>
        <span className="agents-card-runtime-error">
          {runtimeErrorText(t, state.error)}
        </span>
        <button
          type="button"
          className="agents-card-runtime-retry"
          data-testid={`agent-runtime-config-retry-${paneId}`}
          onClick={(e) => {
            e.stopPropagation();
            retryAgentRuntimeConfig(paneId);
          }}
        >
          {t("chat:runtimeConfig.retry")}
        </button>
      </div>
    );
  }
  return (
    <div
      className="agents-card-runtime"
      data-testid={`agent-runtime-config-state-${paneId}`}
    >
      <span
        className={`agents-pill agents-pill--runtime-${state.phase}`}
      >
        {t(
          state.phase === "applying"
            ? "chat:runtimeConfig.applying"
            : "chat:runtimeConfig.pending",
        )}
      </span>
      {state.phase === "pending" && state.retryable && (
        <button
          type="button"
          className="agents-card-runtime-retry"
          data-testid={`agent-runtime-config-retry-${paneId}`}
          onClick={(e) => {
            e.stopPropagation();
            retryAgentRuntimeConfig(paneId);
          }}
        >
          {t("chat:runtimeConfig.retry")}
        </button>
      )}
    </div>
  );
}

/**
 * 队列里的固定错误码 → 用户可读文案。未知码原样显示(技术细节不外泄,
 * 也不吞掉 —— 用户截图反馈时能带上这个码)。
 */
function runtimeErrorText(
  t: (key: string, opts?: Record<string, unknown>) => string,
  code?: string,
): string {
  if (!code) return "";
  // 错误码可能带字段后缀(`agent_runtime_invalid_value:model`)——
  // i18n 的命名空间分隔符也是冒号,查表前先取前缀。
  const base = code.split(":")[0] ?? code;
  const key = `chat:runtimeConfig.errors.${base}`;
  const text = t(key);
  return text === key ? code : text;
}

/** 2026-09-21(跨 Agent ToDoList 重设计,spec §9)卡片标题行的队列
 *  状态徽章。复用 agents-pill 既有 badge 样式(--queue 修饰色)。
 *  数据源是 store.todoList:只认 state === "running" 且 target.paneId
 *  匹配本 pane 的条目(执行中),文案 chat:queue.state.running;
 *  pending / failed / 无 paneId / 非本 pane 条目一律不显示。
 *  回归锁:__tests__/AgentsSidebar.queueBadge.test.tsx。 */
function PaneQueueBadge({ paneId }: { paneId: string }) {
  const { t } = useTranslation();
  const item = useStore((s) =>
    s.todoList.find((q) => q.state === "running" && q.target.paneId === paneId),
  );
  if (!item) return null;
  return (
    <span
      className="agents-pill agents-pill--queue"
      data-testid={`agents-card-queue-${paneId}`}
    >
      {t("chat:queue.state.running")}
    </span>
  );
}

/** spec §4.3 行 2 的副标题行,只在 tab 被用户重命名(customTitle 非空)
 *  时渲染 —— 默认进程名标题是噪声(语义见 usePaneSubtitle 注释)。
 *  独立组件让每条卡片有自己的 narrow selector,其它卡片的状态变化
 *  不触发本行重渲。 */
function PaneSubtitleLine({ paneId }: { paneId: string }) {
  const subtitle = usePaneSubtitle(paneId);
  if (!subtitle) return null;
  return <div className="agents-card-subtitle">{subtitle}</div>;
}

/** 2026-09-20 卡片状态行:agent TUI 状态栏的运行态解析(模型 /
 *  thinking 档位 / 权限模式 / context 用量,Rust watcher status_patterns
 *  + status_update 事件)。按段拼接、缺段跳过 —— 哪家 agent 拿不出哪段
 *  就不显示哪段,不硬凑。permission 是规范化小写原文,已知值走 i18n
 *  映射(空格转下划线作 key),未知值原样显示(agent 升级出新模式名
 *  时不留白)。
 *  2026-09-20 窄宽优化(用户拍板):
 *  - 段序 模型 · 上下文 · 权限 · 思考 —— 单行 ellipsis 从尾部截断,
 *    把用户最关心的 context 排在权限/思考之前,截断优先保住它;
 *  - 每段独立 span(段内 nowrap),context 的括号明细 (132k/1M) 再拆
 *    一层 span —— 窄容器(docked 200px / overlay)由 CSS 容器查询隐藏
 *    明细,只留「上下文 N%」,尽量维持单行、不增高卡片(见
 *    AgentsSidebar.css 的 @container 段);title 兜完整内容。 */
function AgentStatePill({ paneId, legacyState, observedState }: {
  paneId: string;
  legacyState: "waiting" | "idle" | "running";
  observedState?: AgentMainState;
}) {
  const { t } = useTranslation();
  if (!observedState) {
    return <span className={`agents-pill agents-pill--${legacyState}`}>{t(`agentsSidebar.state.${legacyState}`)}</span>;
  }
  const color = mainStateIsWaiting(observedState) ? "waiting"
    : observedState === "running" || observedState === "screen_active" ? "running"
    : observedState === "idle_candidate" ? "idle" : "unknown";
  const label = t(`settings:agents.observation.mainState.${observedState}`);
  return <span className={`agents-pill agents-pill--observation agents-pill--${color}`} title={label}
    data-testid={`agent-main-state-${paneId}`} data-observation-state={observedState}>
    {label}
  </span>;
}

function PaneStatusLine({ paneId, status }: { paneId: string; status: AgentUiStatus }) {
  const { t } = useTranslation();
  const parts: { key: string; text: string; detail?: string }[] = [];
  if (status.model) parts.push({ key: "model", text: status.model });
  if (status.context_pct !== undefined) {
    parts.push({
      key: "context",
      text: t("agentsSidebar.status.context", { pct: status.context_pct }),
      detail: status.context_detail ? ` (${status.context_detail})` : undefined,
    });
  }
  if (status.permission) {
    const key = `agentsSidebar.perm.${status.permission.replace(/\s+/g, "_")}`;
    parts.push({ key: "perm", text: t(key, { defaultValue: status.permission }) });
  }
  if (status.thinking) {
    parts.push({
      key: "thinking",
      text: t("agentsSidebar.status.thinking", { level: status.thinking }),
    });
  }
  if (parts.length === 0) return null;
  const full = parts.map((p) => p.text + (p.detail ?? "")).join(" · ");
  return (
    <div className="agents-card-status" data-testid={`agents-card-status-${paneId}`} title={full}>
      {parts.map((p, i) => (
        <span key={p.key}>
          {i > 0 ? " · " : null}
          <span className={`agents-card-status-seg agents-card-status-seg--${p.key}`}>
            {p.text}
            {p.detail && (
              <span className="agents-card-status-detail">{p.detail}</span>
            )}
          </span>
        </span>
      ))}
    </div>
  );
}

/** v46(2026-09-19)卡片项目标签行:v51 起是 **pane 级**持久化字段
 *  project 的展示 + inline 编辑(同 tab 双窗格各自命名;v46-50 挂在
 *  tab 上,tab 内所有 pane 共享一份,改一个等于改全部)。
 *  交互照 TabStrip 重命名模式 —— Enter/blur 提交、
 *  Escape 取消、IME 守卫(isComposing || keyCode===229,合成中的
 *  Enter 是选候选字不算提交)、不用 autoFocus(挂载后下一帧 rAF 再
 *  聚焦,防被其它 rAF 抢焦导致 blur 误提交)、maxLength 64、空串清除。
 *  整行 stopPropagation:点编辑不该触发卡片的 activate 联动。 */
function PaneProjectLine({ paneId }: { paneId: string }) {
  const { t } = useTranslation();
  // 两个 primitive selector(findPaneById 每次返回新对象,不能整个
  // 当选中值,否则每次 store 变化都重渲)。
  const paneAlive = useStore(
    (s) => findPaneById(s.terminal.tabs, paneId)?.pane.id ?? "",
  );
  const project = useStore(
    (s) => findPaneById(s.terminal.tabs, paneId)?.pane.project ?? "",
  );
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);
  // 同 TabStrip R3 教训:input 挂载即聚焦会被迟到的 rAF 抢走 → onBlur
  // 误提交。挂载后下一帧再聚焦。
  useEffect(() => {
    if (!editing) return;
    const id = requestAnimationFrame(() => inputRef.current?.focus());
    return () => cancelAnimationFrame(id);
  }, [editing]);
  if (!paneAlive) return null; // pane 已关(条目残留窗口期)
  const commit = () => {
    // 空串/空白 = 清除(store 侧归一化,64 截断双保险)。
    useStore.getState().setPaneProject(paneId, draft);
    setEditing(false);
  };
  const startEdit = () => {
    setDraft(project);
    setEditing(true);
  };
  return (
    <div
      className="agents-card-project"
      data-testid={`agents-card-project-${paneId}`}
      onClick={(e) => e.stopPropagation()}
    >
      {editing ? (
        <input
          ref={inputRef}
          className="agents-card-project-input"
          value={draft}
          maxLength={64}
          placeholder={t("agentsSidebar.projectPlaceholder")}
          aria-label={t("agentsSidebar.projectEditHint")}
          onChange={(e) => setDraft(e.target.value)}
          onBlur={commit}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              const ne = e.nativeEvent as KeyboardEvent;
              if (ne.isComposing || ne.keyCode === 229) return;
              commit();
            }
            if (e.key === "Escape") {
              setDraft(project);
              setEditing(false);
            }
          }}
          data-testid={`agents-card-project-input-${paneId}`}
        />
      ) : (
        <>
          <span
            className={`agents-card-project-name${project ? "" : " agents-card-project-name--empty"}`}
            onDoubleClick={startEdit}
          >
            {project || t("agentsSidebar.project")}
          </span>
          <button
            type="button"
            className="agents-card-project-edit"
            title={t("agentsSidebar.projectEditHint")}
            aria-label={t("agentsSidebar.projectEditHint")}
            onClick={startEdit}
            data-testid={`agents-card-project-edit-${paneId}`}
          >
            ✎
          </button>
        </>
      )}
    </div>
  );
}

/** 远程输出按钮打开的只读详情：
 *  设备名 + 实例 + 状态 + 状态行 + 项目 / cwd 行 + 最新 agent_event 摘要。
 *  不渲染本地 store 寻址的行(副标题是本地 tab 重命名的 UI 锚点,不跨机),
 *  菜单回答留在卡片和待决区；此处只按需读输出。
 *  实例消失(设备 bye 摘除)时降级为「已退出/离线」占位。
 *  展示性不可信文本(deviceName / excerpt / project / cwd 来自对端)全部
 *  走 React 文本节点,不进任何执行路径。 */
function RemoteAgentView({ paneId, onBack }: { paneId: string; onBack: () => void }) {
  const { t } = useTranslation();
  const [output, setOutput] = useState("");
  const [readError, setReadError] = useState("");
  const [reading, setReading] = useState(false);
  const request = useRef(0);
  // 父组件订阅了 runningAgents 版本号,实例状态变化时本组件随父重渲,
  // 这里每次渲染现取(与卡片列表同数据源)。
  const info = getRunningAgent(paneId);
  useEffect(() => {
    request.current += 1;
    setOutput("");
    setReadError("");
    setReading(false);
    return () => { request.current += 1; };
  }, [paneId, info?.agentId, info?.generation]);
  return (
    <div className="agents-remote-view" data-testid="agents-remote-view">
      <div className="agents-remote-view-header">
        <button
          type="button"
          className="agents-sidebar-collapse"
          data-testid="agents-remote-back"
          title={t("agentsSidebar.remoteBack")}
          aria-label={t("agentsSidebar.remoteBack")}
          onClick={onBack}
        >
          ‹
        </button>
        <span>{t("agentsSidebar.remoteViewTitle")}</span>
      </div>
      {!info || !info.origin ? (
        <p className="agents-sidebar-empty" data-testid="agents-remote-gone">
          {t("agentsSidebar.remoteGone")}
        </p>
      ) : (
        <>
          <div className="agents-card-title">
            <span className="agents-card-name">{info.instanceId}</span>
            <span className={`agents-pill agents-pill--${info.state}`}>
              {t(`agentsSidebar.state.${info.state}`)}
            </span>
            {info.accessMode === "observe" && (
              <span className="agents-pill agents-pill--observe" data-testid="agents-remote-observe">
                {t("agentsSidebar.observeOnly")}
              </span>
            )}
          </div>
          <div className="agents-remote-view-device" data-testid="agents-remote-device">
            {t("agentsSidebar.remoteFrom", { device: info.origin.deviceName })}
          </div>
          {/* 2026-10-17(跨机卡片字段对齐):详情页与卡片列表同源字段。 */}
          <RemoteProjectLine paneId={paneId} project={info.project} />
          <RemoteCwdLine paneId={paneId} cwd={info.cwd} />
          {info.status && <PaneStatusLine paneId={paneId} status={info.status} />}
          {info.excerpt && (
            <div className="agents-card-excerpt">
              {info.excerptSticky && (
                <span className="agents-card-recent">{t("agentsSidebar.recentActivity")}</span>
              )}
              {info.excerpt}
            </div>
          )}
          <div className="agents-card-options">
            <button type="button" disabled={reading} data-testid="agents-remote-read-output"
              onClick={() => {
                const id = ++request.current;
                setReading(true);
                setReadError("");
                void readRemoteAgentOutput(paneId, "screen").then((text) => {
                  if (id === request.current) setOutput(text);
                }).catch((error: unknown) => {
                  if (id === request.current) setReadError(error instanceof Error ? error.message : String(error));
                }).finally(() => { if (id === request.current) setReading(false); });
              }}>
              {t(reading ? "chat:agentAccess.reading" : "chat:agentAccess.readScreen")}
            </button>
            <button type="button" disabled={reading} data-testid="agents-remote-read-report"
              onClick={() => {
                const id = ++request.current;
                setReading(true);
                setReadError("");
                void readRemoteAgentOutput(paneId, "report").then((text) => {
                  if (id === request.current) setOutput(text);
                }).catch((error: unknown) => {
                  if (id === request.current) setReadError(error instanceof Error ? error.message : String(error));
                }).finally(() => { if (id === request.current) setReading(false); });
              }}>
              {t(reading ? "chat:agentAccess.reading" : "chat:agentAccess.readReport")}
            </button>
          </div>
          {readError && <p role="alert" className="agents-remote-view-hint">{readError}</p>}
          {output && <pre className="agents-remote-output" data-testid="agents-remote-output">{output}</pre>}
          <p className="agents-remote-view-hint">{t("chat:agentAccess.outputHint")}</p>
        </>
      )}
    </div>
  );
}

/** 远程卡片项目标签行(2026-10-17,跨机卡片字段对齐):数据来自 peer
 *  agent_event 帧的 project(对端 pane 的用户编辑值,已在其出门前 scrub)。
 *  只读 —— 编辑属于对端本机 UI 状态,远程不呈现 ✎ / 输入态;空值整行
 *  不渲染(本地卡片才显示「添加项目标签」占位)。 */
function RemoteProjectLine({ paneId, project }: { paneId: string; project?: string }) {
  if (!project) return null;
  return (
    <div
      className="agents-card-project"
      data-testid={`agents-card-project-${paneId}`}
    >
      <span className="agents-card-project-name">{project}</span>
    </div>
  );
}

/** 远程卡片 cwd 行(2026-10-17):显示对端机器上的绝对路径。home 折叠
 *  只对**本机** home 生效 —— 对端 home 不同(或用户名不同)时保留完整
 *  路径,靠目录前缀省略号截断兜窄宽。 */
function RemoteCwdLine({ paneId, cwd }: { paneId: string; cwd?: string }) {
  const home = useResolvedHome();
  if (!cwd) return null;
  const display = collapseHome(cwd, home);
  const { dir, base } = cwdDisplayParts(display);
  return (
    <div
      className="agents-card-cwd"
      data-testid={`agents-card-cwd-${paneId}`}
      title={display}
    >
      <FolderIcon size={11} />
      {dir && <span className="agents-card-cwd-dir">{dir}</span>}
      <span className="agents-card-cwd-base">{base}</span>
    </div>
  );
}

/** 卡片 cwd 行(2026-09-17 可辨识性):文件夹图标 + home 折叠路径,
 *  目录基名加粗 —— 多个同名 agent 实例靠「在哪个目录干活」一眼区分。
 *  前缀省略号截断、基名完整可见(title 悬浮给全路径)。 */
function PaneCwdLine({ paneId }: { paneId: string }) {
  const home = useResolvedHome();
  const cwd = useStore(
    (s) => findPaneById(s.terminal.tabs, paneId)?.pane.cwd ?? "",
  );
  if (!cwd) return null;
  const display = collapseHome(cwd, home);
  const { dir, base } = cwdDisplayParts(display);
  return (
    <div className="agents-card-cwd" data-testid={`agents-card-cwd-${paneId}`} title={display}>
      <FolderIcon size={11} />
      {dir && <span className="agents-card-cwd-dir">{dir}</span>}
      <span className="agents-card-cwd-base">{base}</span>
    </div>
  );
}

/** Git 分支行：归属 Git 仓库（含无 remote 本地仓库）时在目录行下方紧凑展示。 */
function PaneBranchLine({ paneId, branch }: { paneId: string; branch: string }) {
  const { t } = useTranslation();
  return (
    <div
      className="agents-card-branch"
      data-testid={`agents-card-branch-${paneId}`}
      title={t("agentsSidebar.projects.branchLabel", { branch })}
    >
      <GitBranchIcon size={11} />
      <span className="agents-card-branch-name">{branch}</span>
    </div>
  );
}
