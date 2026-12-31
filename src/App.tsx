import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Chat } from "./components/Chat";
import { AgentWorkspace } from "./components/AgentWorkspace";
import { TerminalPanelMulti } from "./components/TerminalPanelMulti";
import { TabOverview } from "./components/TabOverview";
import { TabStrip } from "./components/TabStrip";
import { Settings } from "./components/Settings";
import { AppNavigationContext, useAppNavigationController } from "./components/AppNavigation";
import { UnsavedChangesDialog } from "./components/UnsavedChangesDialog";
import { normalizeLegacyDestination } from "./lib/appNavigation";
// 2026-10-12 设置页重设计 Task 2:AgentsPanel 已并入 Settings「编程 Agent」
// tab(SettingsAgents),顶栏/菜单的 agents 入口改为打开设置直落该 tab。
import { appExitAfterMerge, copyGlobalHistoryToTab, jsDebug } from "./lib/tauri";
import { loadFailedMergeTabIds } from "./lib/terminalTabs";
import { refreshPtyHostStatus } from "./lib/ptyHostState";
import { reconcileHostedTabsAtBoot } from "./lib/ptyHostBoot";
import { ChatSessionActions } from "./components/ChatSessionActions";
import { PendingDecisionsDrawer } from "./components/PendingDecisionsDrawer";
import { usePendingDecisions } from "./lib/pendingDecisions";
import { useOverlayOpening } from "./lib/useOverlayOpening";
import kayaLogo from "./assets/kaya-logo.png";
import { AccountChip } from "./components/AccountChip";
import { ToolsView } from "./components/ToolsView";
import { CodingIcon, ChecklistIcon, WorkspaceIcon } from "./components/icons";
import { AppMenu } from "./components/AppMenu";
import { ToastContainer } from "./components/Toast";
import { CodexGitApproval } from "./components/CodexGitApproval";
import { CodexNativeApproval } from "./components/CodexNativeApproval";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { LocaleProvider } from "./components/LocaleProvider";
import { useStore } from "./lib/store";
import { useAuth } from "./lib/auth";
import { startSupervision } from "./lib/supervision";
import {
  onShellDebug,
  installWindowCloseIntercept,
  markKeyboardClosePending,
  isKeyboardClosePending,
  onTuiInteraction,
  pruneHistoryOrphans,
  agentStatusSnapshot,
  resolveEffectiveShell,
  imageAttachmentsSweep,
  agentRuntimeConfigApply,
  agentRuntimeConfigApplyUser,
} from "./lib/tauri";
import {
  installShellOutputRouter,
  drainBeforeClose,
  useTerminalTabs,
  prewarmPendingTabs,
  isLastPaneOfLastTab,
  confirmAndCloseApp,
  confirmAndQuitStopAllTerminals,
  isQuitStopAllInFlight,
  isAppCloseConfirmOpen,
  askAppCloseConfirm,
} from "./lib/terminalTabs";
import {
  FONT_SIZE_DEFAULT,
  FONT_SIZE_MAX,
  FONT_SIZE_MIN,
  FONT_SIZE_STEP,
  flushPersistedState,
} from "./lib/store";
import { showToast } from "./lib/toast";
import { findPaneInDirection } from "./lib/paneNav";
import { initSecretsFromKeychain } from "./lib/secrets";
import {
  loadModelLibraryIntoStore,
  migrateChatProfilesToLibrary,
} from "./lib/modelProfiles";
import { confirmClosePane } from "./lib/tabCloseConfirm";
import { registerLlmEventListener, cancelPendingLlmListenerInstall } from "./lib/llmEventListener";
import { startTaskSnapshotSync, startPaneLabelsSync, stopAgent } from "./lib/llm";
import { startChannelTabTitlesSync } from "./lib/channelTabTitles";
import { initSchedules } from "./lib/schedules";
import { initAnalytics } from "./lib/analytics";
import { handleInteractionEvent } from "./lib/interactionNotices";
import { handleCodingInteraction, refreshCodingWatches, syncChannelCodingMode } from "./lib/codingMode";
import { queueCodingAgyStatusReport, queueCodingInteractionReport } from "./lib/codingReports";
import { beginAgentStatusSnapshot, applyInteractionEvent, applyAgyStatus, refreshRunningAgentStatuses } from "./lib/runningAgents";
import type { AgyStatus } from "./lib/tauri";
import { isTerminalOnlyAgent } from "./lib/antigravity";
import { installAgentRuntimeConfigExecutor } from "./lib/agentRuntimeConfig";
import { fetchCodexRuntimeStatus } from "./lib/codexRuntime";
import { handleQueueInteraction, reconcileTodoList } from "./lib/handoffDispatch";
import { AgentsSidebar } from "./components/AgentsSidebar";
import {
  channelStartErrorText,
  startChannelWatchdog,
  startChannelWhenReadyOnce,
  watchChannelAuthLoss,
  watchChannelAuthRecovery,
} from "./lib/channelClient";
import { installAgentInstallNotices } from "./lib/agentInstallNotices";
import { startPeerSync } from "./lib/peerSync";
import { initPeerGrants, stopPeerGrants } from "./lib/peerGrants";
import { ensureAgentTaskListener } from "./lib/agentTaskState";
import {
  startChannelStatusPolling,
} from "./lib/channelStatus";
import { llmLastPersistError } from "./lib/llmClient";
import { getAppInfo } from "./lib/appInfo";
import {
  checkAppUpdate,
  failedCheckTimestamp,
  shouldAutoCheck,
} from "./lib/updateCheck";
import { listen } from "@tauri-apps/api/event";
import { UpdateDialog } from "./components/UpdateDialog";
import { openExternalUrl } from "./lib/tauri";
import { installReloadBlocker } from "./lib/reloadBlocker";
import {
  appModifierPressed,
  appAltModifierPressed,
  appHotkeyNoShift,
  appHotkeyShiftVariant,
  appHotkeyDigit,
  isMacPlatform,
  isWindowsHost,
} from "./lib/platform";
import "./App.css";

const MIN_CHAT = 30; // %  ← 从 24 升到 30
const MIN_TERMINAL = 30;  // ← 从 24 升到 30
const DEFAULT_CHAT = 43;

// Shared by the AppMenu 「聚焦」 item and the ⌘⇧F hotkey: in split mode
// collapse to the last-active pane (terminal or chat); in a focused mode
// expand back to split. Reads the store fresh so both callers stay in
// sync without capturing stale render-scope values.
// 2026-11-16:三态直达在顶栏 `.workspace-views`,「按最后活跃 pane
// 折叠」只留这里(⌘⇧F 与综合菜单);chat-rail 管 terminal-focused 进出。
function toggleFocusMode() {
  const st = useStore.getState();
  if (st.viewMode === "split") {
    const target = st.lastActivePane === "terminal" ? "terminal" : "chat";
    st.setViewMode(target === "terminal" ? "terminal-focused" : "chat-focused");
    st.setLastActivePane(target);
  } else {
    st.setViewMode("split");
  }
}

function App() {
  const { t } = useTranslation("common");
  useEffect(startSupervision, []);
  const setShellAlive = useStore((s) => s.setShellAlive);
  const pushMessage = useStore((s) => s.pushMessage);
  const setPersistError = useStore((s) => s.setPersistError);
  const setAppInfo = useStore((s) => s.setAppInfo);
  // v21: collapsible panes (round-74)
  const viewMode = useStore((s) => s.viewMode);
  const setViewMode = useStore((s) => s.setViewMode);
  const setLastActivePane = useStore((s) => s.setLastActivePane);
  // round-76: shared tabs hook — used by the ⌘W hotkey (bubble-phase
  // keydown effect for browsers that surface the event) AND by the Tauri
  // window close-requested interceptor (which handles macOS native ⌘W).
  // Single source of truth for createTab/closePane/selectTab references
  // across both code paths.
  const tabsHook = useTerminalTabs();
  // v31 / Task 6:⌘W 走 pane 级关闭(整 tab 关闭只剩 TabStrip ×)。
  const { closePane } = tabsHook;
  const [chatPct, setChatPct] = useState(DEFAULT_CHAT);
  // v21: derive chat pane width from viewMode. focused modes collapse
  // to 0% / 100%; split mode uses the persisted chatPct.
  const chatWidth =
    viewMode === "terminal-focused" ? 0
    : viewMode === "chat-focused" ? 100
    : chatPct;
  // v2.2.2（2026-09-11，OpenCode 卡死根因之二）：chat-focused 下终端 pane 是
  // display:none，其 width 不参与布局。历史上它被按 chatWidth 折成 0%，取消
  // 聚焦重新显示时宽度从 0 跳到 split 宽度；若存在宽度过渡（v2.2.2 已一并
  // 移除 `.pane` 的 width transition，见 App.css），中途的极窄帧会让 FitAddon
  // 算出极小 cols，立即分支把 MIN_COLS=10 的 SIGWINCH 发给正在跑的 TUI，
  // OpenCode 反复被重置到 10 列后卡死。让终端 pane 隐藏时也保持「可见宽度」
  // 是额外防线（不依赖过渡是否回归）：取消聚焦时宽度不再变化，fit 直接落在
  // 正确尺寸上；隐藏交给 display:none 即可。
  const terminalWidth =
    viewMode === "chat-focused" ? 100 - chatPct : 100 - chatWidth;
  const [narrowWindow, setNarrowWindow] = useState(() => window.innerWidth <= 960);
  useEffect(() => {
    const resize = () => setNarrowWindow(window.innerWidth <= 960);
    window.addEventListener("resize", resize);
    return () => window.removeEventListener("resize", resize);
  }, []);
  useEffect(() => {
    window.addEventListener("pagehide", flushPersistedState);
    return () => window.removeEventListener("pagehide", flushPersistedState);
  }, []);
  const decisions = usePendingDecisions();
  // 2026-11-21 #242:抽屉开合改用「打开实例」hook —— 导航 location 的
  // 被动 effect 可能极端延迟到「手动关闭并重开」之后才落地,旧 boolean
  // 快照会把新实例误关。见 src/lib/useOverlayOpening.ts。
  const {
    opening: pendingOpening,
    setOpening: setPendingOpen,
    toggleOpening: togglePendingOpen,
    dismissOpening: dismissPendingOpening,
  } = useOverlayOpening();
  const pendingOpen = pendingOpening !== null;
  const [pendingPaneId, setPendingPaneId] = useState<string>();
  const [revealMessage, setRevealMessage] = useState<{ id: string }>();
  const projectCwd = useStore((s) => s.shell.cwd);
  const [ready, setReady] = useState(false);
  const navigation = useAppNavigationController();
  const navigationRef = useRef(navigation);
  navigationRef.current = navigation;
  const [overview, setOverview] = useState(false);
  const closeOverview = useCallback(() => setOverview(false), []);
  const workspaceVisible = navigation.location.kind === "workspace";
  const overviewOpen = overview && workspaceVisible;
  const workspaceHidden = !workspaceVisible || overviewOpen;
  useLayoutEffect(() => {
    if (!workspaceVisible) closeOverview();
  }, [workspaceVisible, closeOverview]);
  // 2026-11-21 #242:只关闭「调度该 effect 的那一帧」拥有的打开实例。
  // 闭包里的 pendingOpening 来自 location 变化的那次渲染;被动 effect
  // 极端延迟到用户手动关闭再重开之后才落地时,实例号已换代,dismiss
  // 自然 no-op,不会误关新抽屉。不能把 pendingOpening 放进 deps:开关
  // 本身不得触发导航 effect,否则每次开合都会立刻被自关。
  useEffect(() => {
    if (pendingOpening === null) return;
    dismissPendingOpening(pendingOpening);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [navigation.location]);
  // 关于页归入设置；只有显式检查更新才打开更新弹窗。
  const [updateOpen, setUpdateOpen] = useState(false);
  const openSettings = useCallback((page?: string) => {
    setUpdateOpen(false);
    const nav = navigationRef.current;
    return nav.navigate(page ? normalizeLegacyDestination(page) : nav.lastSettings);
  }, []);
  useEffect(() => {
    const frame = requestAnimationFrame(() => {
      if (document.querySelector(".tab-overview")) return;
      if (!workspaceVisible) {
        const active = document.activeElement;
        if (active instanceof HTMLElement && active.closest('[data-app-surface="workspace"]')) {
          active.blur();
        }
        if (!(document.activeElement instanceof HTMLElement)
          || !document.activeElement.closest('[data-app-surface="settings"], [data-app-surface="tool"]')) {
          document.querySelector<HTMLElement>("[data-surface-heading]")?.focus({ preventScroll: true });
        }
      } else if (navigation.returnOrigin) {
        const target = navigation.returnOrigin.focusId
          ? document.getElementById(navigation.returnOrigin.focusId) : null;
        const available = target && !target.closest('[inert], [hidden], [aria-hidden="true"]')
          && target.getClientRects().length > 0;
        (available ? target : document.querySelector<HTMLElement>('[data-app-surface="workspace"]'))
          ?.focus({ preventScroll: true });
      }
    });
    return () => cancelAnimationFrame(frame);
  }, [workspaceVisible, navigation.location, navigation.returnOrigin]);
  const taskPanelOpen = useStore((s) => s.taskPanelOpen);
  const setTaskPanelOpen = useStore((s) => s.setTaskPanelOpen);
  const taskPanelPage = navigation.location.kind === "tool" && navigation.location.page === "tasks";
  useEffect(() => {
    if (!taskPanelOpen) return;
    // 已直达任务页 = 请求得到满足,直接消费。
    if (taskPanelPage) {
      setTaskPanelOpen(false);
      return;
    }
    // 只在导航真正成功后消费请求:被草稿守卫或并发导航拒绝时保留 toggle 意图,
    // 不静默丢弃、也不自动重试(重试会被同一守卫再拦一次并反复弹确认);
    // 用户之后直达任务页时由上面的分支收口。
    void navigationRef.current.navigate({ kind: "tool", page: "tasks" }).then((opened) => {
      if (opened) setTaskPanelOpen(false);
    });
  }, [taskPanelOpen, taskPanelPage, setTaskPanelOpen]);
  // coding 模式顶栏开关(2026-08-17,从 Composer 迁入):开启时主动回填
  // 当前已挂在画面上的等待(事件转移触发,见 refreshCodingWatches)。
  const codingMode = useStore((s) => s.codingMode);
  const setCodingMode = useStore((s) => s.setCodingMode);
  const draggingRef = useRef(false);

  // —— v22 / round-100: App 启动不再直接调 createShellSession ——
  // 之前 boot IIFE 给每个 persisted tab 调 createShellSession({shell, cwd})
  // 不传 cols/rows,PTY 一开始是 Rust fallback 200x50。Claude Code (或任何
  // 在启动时读 process.stdout.columns 的 TUI) 在 mount-fit effect (~50-200ms
  // 后) resize PTY 之前就已经以 200 cols 渲染了 welcome banner —— 即使 resize
  // 之后,旧的 200-col 内容已经在 scrollback 里以 200 cols 绘制,xterm 在新
  // cols 下重新 wrap 显示,user 看到 "这条线的layout 还是换行了"。
  //
  // Round-100 fix:boot path 不再 spawn PTY,把每个 tab 标成 status="pending"
  // (v27 migrate body 已经做这一步),让 Terminal.tsx::mount effect 跑 D1:
  // measure pane → createShellSession({shell, cwd, cols, rows}) →
  // setPaneSessionId → streamScrollbackThenLive(静态历史 → early/buffered live)。
  // 这样 boot 和
  // ⌘T 走完全相同的 D1 路径,PTY 永远是 measured cols,无 200x50 fallback
  // window。静态历史交接由 Terminal.tsx 按 pane 独立完成。
  //
  // shellAlive 在 boot 末尾是 false(没有 tab 活着),D1 成功后第一个 tab
  // 调 setPaneSessionId 会把 shellAlive 翻 true(看 store.ts setPaneSessionId)。
  // 失败 pane 标 dead(TabStrip 只显示 dead 状态),user 走 Settings 的
  // 「立即重连」(reconnectShell)。
  useEffect(() => {
    let unlistenDebug: (() => void) | null = null;
    let unlistenLlm: (() => void) | null = null;
    // B 工作流(2026-08-16):tui:interaction 事件 listener 的 unlisten
    let unlistenInteraction: (() => void) | null = null;
    let unlistenAgyStatus: (() => void) | null = null;
    // 2026-08-21:agent 安装/更新 Done toast(聊天发起时面板关闭也有反馈)
    let unlistenInstallNotices: (() => void) | null = null;
    // Round-130: auth event 订阅的 unlisten 列表
    let authUnlistens: Array<() => void> = [];
    // 窗口 focus / 回前台 entitlement 补刷的 cleanup(App.tsx 卸载时调)
    let entitlementRefreshCleanup: (() => void) | null = null;
    // 2026-08-29:IM 渠道 auth 恢复自愈订阅的 cleanup(同上)
    let channelRecoveryCleanup: (() => void) | null = null;
    // 2026-09-06:登录丢失处置(登出停 IM 渠道,不关 coding 模式)订阅的
    // cleanup(同上;2026-11-09 由付费丢失收敛为登录丢失)
    let channelAuthLossCleanup: (() => void) | null = null;
    // 2026-09-28:内置模型目录的 auth 联动订阅 cleanup(model picker,同上)
    let chatModelsCleanup: (() => void) | null = null;
    // 2026-09-01:channel_status 全局轮询的停止函数(幂等,StrictMode 双跑安全)
    let stopChannelPolling: (() => void) | null = null;
    // 2026-09-06:渠道看门狗的停止函数(同上,幂等)
    let stopChannelWatchdog: (() => void) | null = null;
    // 2026-09-02:定时任务调度器的停止函数(幂等,StrictMode 双跑安全)
    let stopSchedules: (() => void) | null = null;
    // 2026-09-04:使用情况统计心跳的停止函数(同上,幂等)
    let stopAnalytics: (() => void) | null = null;
    // 2026-10-15(跨机协同 Task 7):peer:frame 同步的停止函数
    let stopPeerSync: (() => void) | null = null;
    // 跨机授权终局监听是否已在本挂载中启动（卸载时成对清理）
    let peerGrantsStarted = false;
    // round-87: cancellation flag so the async boot IIFE can short-circuit
    // before mutating store / calling setReady on an unmounted component.
    // Without this, HMR or fast user-reloads race the boot — the IIFE
    // eventually resolves and React 19 warns "state update on unmounted
    // component" (the actual mutations are no-ops on a dead tree, but the
    // warning noise masks real bugs in dev).
    let cancelled = false;
    // B3(2026-08-26):boot 渠道自动拉起取消令牌,组件卸载或 effect 重新执行时
    // 中断 auth settled 等待 / 退避重试,避免后台任务与用户操作(关闭
    // channelEnabled)竞态。
    const channelBootAbort = new AbortController();
    // 安全审查 Task 4:persist rehydrate(sync localStorage,模块加载时
    // 已跑)之后,把 API key 从 OS keychain 回填内存 store;旧 localStorage
    // 明文一次性迁移进 keychain(详见 src/lib/secrets.ts)。独立于下方
    // boot IIFE:keychain 读写失败不阻塞 shell / history 启动链路。
    //
    // v43(2026-09-10 统一模型库)起顺序敏感,三步串行:
    //   1) migrateChatProfilesToLibrary —— 旧 chat profile 一次性上推统一库
    //      (旗标幂等,失败下次 boot 重试);
    //   2) loadModelLibraryIntoStore —— 从库读回运行时镜像(store 的
    //      modelProfiles 不再持久化,库是唯一事实源);
    //   3) initSecretsFromKeychain —— 靠镜像找到 active byok profile 才能
    //      取到 per-profile key 写进 llm 快照,必须最后跑。
    // 三步内部各自兜底(失败只 console.error),不阻塞下方 boot IIFE。
    void (async () => {
      await migrateChatProfilesToLibrary();
      await loadModelLibraryIntoStore({ preserveConversation: true });
      await initSecretsFromKeychain();
    })();
    // Task 3(2026-08-22):任务清单快照 → Rust 共享的 store 订阅,
    // 启动一次(函数内部去重,StrictMode/HMR 双跑安全)。
    startTaskSnapshotSync();
    // 2026-10-29(运行中 Agent 实例级运行时配置,Task 5):把**真实** IPC
    // 装进待生效队列的 executor(Task 1 队列只排队,执行器在这里接上)。
    // 幂等:重复安装覆盖同一个 executor;退订函数只在「仍是当前那个」
    // 时才摘,不会误摘后来者。执行结果里的 status(观察到的真实状态)
    // 这里不用 —— 状态由 watcher / registry 链路回灌,队列只结算逐字段
    // 的 applied / failed。
    //
    // 第 4 参是**期望实例代号**(Task 5 fix round 1):队列在保存时记下
    // 用户编辑的那个实例的代号,后端在**执行前**复核 —— 代号变了 = 那个
    // 实例已被同类型的另一个顶替 → 旧意图零写入地作废。
    const uninstallRuntimeConfigExecutor = installAgentRuntimeConfigExecutor(
      async (paneId, agentId, changes, expectedGeneration) => {
        const outcome = await agentRuntimeConfigApply(
          paneId,
          agentId,
          changes,
          expectedGeneration,
        );
        return { applied: outcome.applied, failed: outcome.failed };
      },
      async (paneId, agentId, changes, expectedGeneration) => {
        const outcome = await agentRuntimeConfigApplyUser(paneId, agentId, changes, expectedGeneration);
        return { applied: outcome.applied, failed: outcome.failed };
      },
    );
    // 2026-09-24(分层上下文 v2,spec §3.3):pane 项目标签 → Rust 注册表
    // (pane_labels_sync);boot 直推 + tabs 变化 1s debounce + agent 出现
    // 重发回填。幂等,与上行同一惯例。
    startPaneLabelsSync();
    // 2026-09-06(任务 6):pane 标题快照 → Rust(channel_set_tab_titles,
    // IM 通知 / host 注入文本的可读 tab 名);boot 立即推一次 + 标题变化
    // 500ms debounce 推送。幂等,与上行同一惯例。
    startChannelTabTitlesSync();
    // 2026-09-01:channel_status 全局轮询(15s + focus 补拉)上提为
    // 全局数据源,结果缓存进 store.channelStatus(运行时字段),顶栏
    // 镜像 icon 与 Settings 面板共用;幂等,StrictMode 双跑安全。
    stopChannelPolling = startChannelStatusPolling();
    // 2026-09-06:渠道看门狗(60s 自检,页面可见时)——boot 拉起与 auth
    // 自愈都只在特定时机跑一次,渠道之后死掉(WS 假死/panic)且 auth 无
    // 迁移时由看门狗补拉;与 boot/自愈共享 startChannelWhenReadyOnce 在途
    // 去重。幂等,StrictMode 双跑安全。
    stopChannelWatchdog = startChannelWatchdog();
    (async () => {
      try {
        // 1) installShellOutputRouter 与 refreshPtyHostStatus 最早并行就绪：
        //    先按存活托管窗格自愈 dead 态并认领孤儿窗格，再计算 pruneHistoryOrphans
        //    与 copyGlobalHistoryToTab，避免误删存活托管窗格历史或覆盖其 HISTFILE。
        const [, hostStatus] = await Promise.all([
          installShellOutputRouter(),
          refreshPtyHostStatus(),
        ]);
        if (cancelled) return;
        const bootReconcile = reconcileHostedTabsAtBoot(hostStatus);
        if (bootReconcile.adoptedPaneIds.length > 0) {
          refreshRunningAgentStatuses({ includeEmpty: true });
        }
        const survivingHostedPaneIds = new Set(
          hostStatus.mode !== "in_process" ? hostStatus.live_pane_ids : [],
        );
        await Promise.all([
          (async () => {
            try {
              const keepIds = useStore
                .getState()
                .terminal.tabs.flatMap((t) => Object.keys(t.panes));
              // Round-120 F1 fix: pass the localStorage-persisted
              // list of tab_ids whose `append_history_to_global`
              // failed during closeTab. Their HISTFILEs must NOT
              // be deleted by the boot-time sweep — the user
              // deserves a chance to retry the merge on a
              // future boot (or a future manual-merge UI). Without
              // this, the data is silently lost across restarts.
              const preserveIds = loadFailedMergeTabIds();
              const removed = await pruneHistoryOrphans(
                keepIds,
                preserveIds,
              );
              if (import.meta.env.DEV && removed > 0) {
                console.log(
                  `[round-113] pruned ${removed} orphan history file(s) on boot`,
                );
              }
            } catch (e) {
              if (import.meta.env.DEV) {
                console.warn("[round-113] prune_history_orphans failed", e);
              }
            }
          })(),
          (async () => {
            const persistedTabs = useStore.getState().terminal.tabs;
            // v31: HISTFILE 键是 paneId(createTab/splitPane/closePaneCore
            // 同键),boot seeding 按 pane 遍历；存活托管窗格已有活跃 shell，跳过。
            const persistedPaneIds = persistedTabs
              .flatMap((t) => Object.keys(t.panes))
              .filter((pid) => !survivingHostedPaneIds.has(pid));
            await Promise.all(
              persistedPaneIds.map(async (paneId) => {
                try {
                  await copyGlobalHistoryToTab(paneId);
                } catch (e) {
                  if (import.meta.env.DEV) {
                    console.warn(
                      "[round-119] copy_global_to_tab failed for persisted pane",
                      paneId,
                      e,
                    );
                  }
                }
              }),
            );
          })(),
        ]);
        // W01(2026-09-18,Windows 兼容):persisted store 的默认 shell 是
        // macOS 语义的 "/bin/zsh"。Windows 上 create_shell_session 经
        // resolve_session_shell 拒收该值、落 pwsh/powershell 兜底链 ——
        // 终端能跑,但 Settings → 通用 仍显示失效的 "/bin/zsh",与实际
        // PTY 不一致(Windows 测试 SET-001)。boot 时用 Rust 的同一条
        // 裁决链把 store 调和到实际值:unix 上非空 requested 恒被采用
        // (resolved === stored,零改写);Windows 上只有 persisted 值会
        // 被兜底链拒收时才改写(该值本就无法 spawn,改写 = 自愈)。
        // v2.3.3 review R2:blank(空/纯空白)store 值 = 「用系统默认」的
        // 合法语义(Settings 清空保存即此),R1 起 Rust 对 blank 返回兜底
        // 链的具体路径 —— 若照原样写回,会把「跟随系统默认」静默钉死成
        // 具体路径(用户日后 chsh 不再跟随)。blank 跳过调和,无 IPC。
        // 失败只 console.warn,不阻塞 boot 主链路。
        try {
          const storedShell = useStore.getState().shell.shell;
          if (storedShell.trim()) {
            const effectiveShell = await resolveEffectiveShell(storedShell);
            // R1 复核(2026-09-18):await 窗口内用户可能已在 Settings 保存了
            // 新 shell 路径 —— CAS 守卫,store 值已变就放弃本次自愈,不把
            // 快照时刻的裁决值盖到用户的新配置上。
            if (
              effectiveShell &&
              effectiveShell !== storedShell &&
              useStore.getState().shell.shell === storedShell
            ) {
              useStore.getState().setShellConfig({ shell: effectiveShell });
            }
          }
        } catch (e) {
          console.warn("[boot] resolve_effective_shell failed", e);
        }
        // 2) (round-100) 不再 batch createShellSession — Terminal.tsx
        //    mount effect 各自负责自己的 pane。需要做的只是确保 pane 状态
        //    是 "pending"(v31 migrate body 已经做了,这里 double-check)。
        const tabs = useStore.getState().terminal.tabs;
        const needsReset = tabs.some((t) =>
          Object.values(t.panes).some(
            (p) => p.status === "alive" && !p.sessionId,
          ),
        );
        if (needsReset) {
          useStore.getState().setTerminalTabs(
            tabs.map((t) => ({
              ...t,
              panes: Object.fromEntries(
                Object.entries(t.panes).map(([pid, p]) => [
                  pid,
                  p.status === "alive" && !p.sessionId
                    ? { ...p, status: "pending" as const }
                    : p,
                ]),
              ),
            })),
          );
        }
        // v33 (2026-08-18): boot 时兜底自愈悬空 activeTabId。migrate 的
        // 同款校验只在 version bump 时跑;同版本运行期(closeTab 两次
        // persist 写之间被 kill)产生的悬空 payload 走不到 migrate。
        // 悬空后果: 无 active tab → 全部 display:none → D1 fit-bail →
        // shellAlive 恒 false, Settings 重连报 "no pane to reconnect"。
        // 这里翻正后 Terminal.tsx 的 pending+isThisTabActive retry
        // effect 会自动补跑 D1。
        {
          const term = useStore.getState().terminal;
          if (
            term.tabs.length > 0 &&
            !term.tabs.some((t) => t.id === term.activeTabId)
          ) {
            useStore.getState().setActiveTabId(term.tabs[0]!.id);
          }
        }
        // 2026-08-19: boot 自愈兜底「零 tab」——kaya 是 terminal,启动后
        // 必须至少有一个 tab。真新装(localStorage 无 kaya key)zustand
        // persist **不会**调 migrate,此前自动建 tab 只在 migrate 的
        // fresh-install 分支,导致真新装 tab 栏全空、且首次 mutation 把
        // 空 tabs 持久化后自锁死。在这里补建与 ⌘T 完全同路径
        // (pending tab → Terminal.tsx D1 建 PTY;createTab 自身
        // fire-and-forget 种 HISTFILE)。被写坏的存量用户(盘上同版本
        // + tabs:[])同样由这里救回,无需 bump persist version。
        // createTab 全程同步写 store(仅 HISTFILE 种子异步),boot IIFE
        // 即使并发跑两次(StrictMode/HMR),第二次 fresh-read 会看到 tab
        // 已存在而 no-op。
        if (useStore.getState().terminal.tabs.length === 0) {
          void tabsHook.createTab();
        }
        // (round-114 P1-6): the former "2.5) orphan prune" block moved
        // up into the Promise.all alongside installShellOutputRouter.
        // Pruning is an independent IPC; the two run concurrently
        // now instead of sequentially.
        // shellAlive 在第一个 tab D1 成功之前是 false(看 setTabSessionId
        // action 里 "return { ..., shellAlive: true }")。这里显式 set 一次
        // false 以防 store 之前是 true(例如 HMR 残留)。
        useStore.getState().setShellAlive(false);
        // 3) debug 事件 → 前端 console.log。review 修复:加 DEV 门控。
        // pre-fix 无条件 console.log —— 生产构建也会打进 WebView console,
        // 且 `shell:debug` 事件内容不受 scrub 链约束;目前 Rust 端尚无
        // emit 端(死监听),但一旦接上,生产环境也不应打印。
        if (import.meta.env.DEV) {
          unlistenDebug = await onShellDebug((msg) => console.log("[yh-debug]", msg));
        }
        // 首次安装和 v13 孤立空会话重新初始化。历史线程可能没有可展示正文，
        // 仍须保留 /sessions 的首发约束，不能在重载时静默切到新会话。
        const { chatSessionId, messages, pendingChatThread, startNewChatSession } = useStore.getState();
        if (!chatSessionId || (messages.length === 0 && !pendingChatThread)) {
          startNewChatSession();
        }
        // 5) Register LLM event listener (Rust → frontend store updates)
        unlistenLlm = await registerLlmEventListener();
        // 5.1) 2026-09-02:定时任务调度器(60s tick + focus/visibilitychange
        //      补查,init 时立即一次 due-check;幂等,StrictMode 双跑安全)。
        //      必须在 registerLlmEventListener 之后挂载:init 的立即
        //      due-check 可能直接 fire host 回合,Tauri 事件不重放 ——
        //      listener 未就位时 chat_finished 丢失会让 llmStreaming
        //      永久卡 true(终审 I-1)。cancelled 时跳过:StrictMode 首跑
        //      cleanup 已先于本 await 完成,再 init 会漏 stop。
        if (!cancelled) {
          stopSchedules = initSchedules();
        }
        // 5.1c) 2026-10-02 粘贴图片 P2(Task 9):boot 清扫临时图片根目录
        //      (~/.kaya/tmp-images)—— R6:图片不跨进程存活,app 关闭不
        //      保证删(崩溃/直接退出),最迟下次启动清除。fire-and-forget,
        //      失败只 console.warn,不阻断 boot 主链路。
        void imageAttachmentsSweep().catch((e) =>
          console.warn("[boot] image_attachments_sweep failed", e),
        );
        void fetchCodexRuntimeStatus().catch(() => {});
        // 5.5) B 工作流(2026-08-16):tui:interaction → 交互等待通知卡片流。
        //      单例 listener(onTuiInteraction 内部幂等),payload 照 Task 3
        //      的 TuiInteractionPayload。
        unlistenAgyStatus = await listen<AgyStatus & { tab_id: string }>("agy:status", (evt) => {
          applyAgyStatus(evt.payload);
          queueCodingAgyStatusReport(evt.payload.tab_id);
        });
        if (cancelled) { unlistenAgyStatus(); return; }
        unlistenInteraction = await onTuiInteraction((evt) => {
          // 运行中 agent 状态栏(2026-09-14):同一事件流做三态增量
          // (waiting/idle/busy/appeared/exited),首屏全量靠 snapshot。
          applyInteractionEvent(evt);
          if (isTerminalOnlyAgent(evt.agent_id)) {
            if (evt.kind === "agent_exited") {
              queueCodingInteractionReport(evt);
            }
            return;
          }
          handleInteractionEvent(evt);
          // 先更新事实,再做绑定维护与完成/等待的低频只读跟进。
          handleCodingInteraction(evt);
          // 任务队列(2026-09-19):同一事件流驱动派发/验收(引擎内部
          // 有门禁,非队列 pane 是 no-op)。
          void handleQueueInteraction(evt);
        });
        if (cancelled) { unlistenInteraction(); return; }
        // 5.6b/c) 跨机协同 v2 同步与跨机授权监听必须先于 reconcileTodoList 完成订阅，
        // 避免冷启动首轮对账前遗漏设备/实例状态或 grant_sync / peer:grant-resolved 事件。
        // 停止句柄在 await 前同步登记，确保等待期间卸载也能完整清理。
        peerGrantsStarted = true;
        const peerGrantsReady = initPeerGrants();
        const peerSync = startPeerSync();
        stopPeerSync = peerSync.stop;
        const peerResults = await Promise.allSettled([peerGrantsReady, peerSync.ready]);
        for (const result of peerResults) {
          if (result.status === "rejected") {
            console.warn("[boot] peer listener registration failed:", result.reason);
          }
        }
        if (cancelled) {
          stopPeerSync?.();
          stopPeerSync = null;
          if (peerGrantsStarted) {
            stopPeerGrants();
            peerGrantsStarted = false;
          }
          return;
        }
        // coding 模式(2026-08-17):模式持久化为开时,启动即主动回填
        // 「listener 就绪前已挂在画面上的等待」(事件是转移触发的,不重发)。
        syncChannelCodingMode(useStore.getState().codingMode);
        if (useStore.getState().codingMode) {
          // 恢复持久化开关仅补事实;用户主动开启才发整体汇报。
          // 必须先于 reconcileTodoList 完成，避免后者的 agentStatusSnapshot 推高
          // latestAppliedSnapshotRequest 导致 waiting/idle 补拉被静默丢弃。
          try {
            await refreshCodingWatches({ reportOverview: false });
          } catch {
            // best-effort backfill
          }
          if (cancelled) {
            stopPeerSync?.();
            stopPeerSync = null;
            if (peerGrantsStarted) {
              stopPeerGrants();
              peerGrantsStarted = false;
            }
            return;
          }
        }
        // 跨 Agent ToDoList(2026-09-21 重设计):boot 开机归一 —— 进程死时
        // 回合必然中断,所有 running → pending(不烧 attempts,spec §6)。
        // boot 是唯一传 normalizeOnRestart 的调用点;时机信号有 watcher
        // busy→idle 边沿与 chat_finished 后 sweepTimingAsks 两条 live 路径。
        await reconcileTodoList({ normalizeOnRestart: true });
        // 渠道自动拉起(2026-08-22):此前启用过且五件套配置齐全 → 随
        // boot 静默重连(成功不打扰,连接状态 Settings 可见);失败
        // app_log + 一条 error toast,绝不阻塞 boot 主链路。配置不齐
        // (返回 false)静默跳过 —— 半配置用户不该每次开机吃报错。
        // channelEnabled 门控放 boot 侧(不放 startChannelFromStore):
        // Settings 手动启动是显式用户意图,不该被复选框静默吞掉。
        // B3(2026-08-26):改走 startChannelWhenReady —— 先等 auth
        // settled 再拉起,entitlement 门禁类失败退避重试 3 次(冷启动
        // 与 spawn_initial_entitlement_fetch 的竞态曾致静默不拉起);
        // 最终失败仍走本 catch(app_log + toast)。
        // 2026-08-29:改走 startChannelWhenReadyOnce —— 与 auth 恢复自愈
        // (watchChannelAuthRecovery,下方 auth 订阅块安装)共享在途去重,
        // boot 拉起与恢复自愈并发时只发一次 channel_start。
        if (useStore.getState().channelEnabled) {
          void startChannelWhenReadyOnce(channelBootAbort.signal).catch(async (e) => {
            try {
              const { appendAppLog } = await import("./lib/tauri");
              void appendAppLog("channel", "error", {
                event: "boot_auto_start_failed",
                error: String(e),
              }).catch(() => {});
            } catch {}
            try {
              // 2026-09-06:entitlement 门禁类错误(未登录/未订阅)不抛原文
              // 上屏(channelStartErrorText 统一映射)。
              showToast("error", channelStartErrorText(e));
            } catch {}
          });
        }
        // 5.6) 2026-08-21:agent 安装/更新 Done → 全局 toast(agent_manage
        //      工具 / 面板按钮共用的后台任务;面板关闭时用户也有反馈)。
        unlistenInstallNotices = await installAgentInstallNotices();
        // 5.7) 2026-10-12 设置页重设计 Task 2:agent 任务状态(安装/更新/卸载)
        //      的常驻监听 —— SettingsAgents 随 tab 切换 unmount,状态与监听
        //      收在 agentTaskState 模块级 store;boot 即注册,保证 chat 里
        //      agent_manage 发起的任务在 tab 首次打开前也有状态记录(等价旧
        //      AgentsPanel 常驻挂载的语义)。幂等,失败不阻断 boot。
        void ensureAgentTaskListener().catch(() => {});
        // 6) Round-23: fetch the latest conversation-persist error so
        //    the user sees a banner if their history stopped being
        //    saved (e.g. disk full) before the app reloaded.
        try {
          const persistError = await llmLastPersistError();
          const lastDismissed = useStore.getState().lastDismissedError;
          if (persistError && persistError !== lastDismissed) {
            setPersistError(persistError);
          }
        } catch {
          // Ignore — if the IPC throws, the banner stays hidden
        }
        // 7) Round-56: 拉一次 app 构建元信息 → store
        try {
          const info = await getAppInfo();
          if (!cancelled) setAppInfo(info);
          // 8) 2026-08-09: 自动更新检查 —— 24h 节流(lastUpdateCheckAt 持久化),
          //    debug build 跳过(dev 版本号与线上相同,提示无意义),失败静默
          //    且回拨成 1h 短节流(review W3,2026-08-31,见 catch 分支)。
          //    有更新 → store.updateInfo + toast 一次(指向系统菜单「检查更新…」)。
          //    手动「检查更新」在 UpdateDialog(系统菜单),不受节流限制。
          if (!cancelled && info && info.build_mode === "release") {
            const st = useStore.getState();
            if (shouldAutoCheck(st.lastUpdateCheckAt, Date.now())) {
              // 先写时间戳再请求:即使本次请求失败也节流,避免每次启动都打 API
              // (失败只节流 1h —— catch 分支用 failedCheckTimestamp 回拨时间戳)。
              st.setLastUpdateCheckAt(Date.now());
              const bootChannel = st.updateChannel;
              try {
                const r = await checkAppUpdate(bootChannel);
                if (
                  !cancelled &&
                  r &&
                  r.channel === bootChannel &&
                  useStore.getState().updateChannel === bootChannel
                ) {
                  st.setUpdateInfo(r);
                  if (r.has_update) {
                    showToast(
                      "info",
                      t("settings:update.availableToast", {
                        version: r.latest_version,
                      }),
                    );
                  }
                }
              } catch {
                // 静默 —— 网络 / endpoint 故障不该打扰启动;UpdateDialog 手动检查可见错误。
                // review W3(2026-08-31):失败时把时间戳回拨成 1h 短节流,
                // 一次网络抖动不再把下次自动检查推到 24h 之后。
                // 仅当通道未变且未卸载时才回拨,避免旧通道晚到失败覆盖新通道刚写下的成功时间戳。
                if (
                  !cancelled &&
                  useStore.getState().updateChannel === bootChannel
                ) {
                  st.setLastUpdateCheckAt(failedCheckTimestamp(Date.now()));
                }
              }
            }
          }
        } catch {
          // 静默失败 —— AboutDialog 自带 fallback fetch 兜底
        }
        // 5.3) 2026-09-04:使用情况统计心跳(隐私路线 A 默认开,Settings 可关;
        //      未登录不启动)。排在 getAppInfo 之后挂载:beat 带 app_version,
        //      早于它首拍会落成 "unknown"。review 修复:放在 try 外——
        //      getAppInfo 抛错不应静默禁用整会话的 analytics(makeBeat
        //      有 "unknown" 版本兜底)。
        if (!cancelled) {
          stopAnalytics = initAnalytics();
        }
        if (!cancelled) setReady(true);
        // Round-130 (2026-07-20): boot 预热 —— 后台串行为其余 pending tab
        // 跑它们自己的 D1(createShellSession + scrollback replay),消除
        // "重启后第一次切到某 tab 看到空白 → 重放洪水"的晃眼。fire-and-
        // forget:预热失败不影响 boot;拿不到代理尺寸时整体放弃,tab 保持
        // pending,退回激活时懒创建(pre-round-130 行为)。预热内部会等
        // active tab 的首次 fit 记录代理尺寸(隐含等 Terminal 全部 mount
        // 并注册 D1),所以 setReady 之后立即可调。
        if (!cancelled) {
          void prewarmPendingTabs().catch(() => {});
        }
        // Round-130: 订阅 auth 事件 + 拉 entitlement 缓存
        // 不阻塞 boot —— auth 状态有 init/Settings 入口兜底。
        // 把 unlisten 数组存到外层 closure,cleanup 时调,
        // 避免 HMR / re-mount 时 listen 累加（每次 subscribe 都 +1）。
        void (async () => {
          try {
            const { subscribeAuthEvents, subscribeEntitlementRefresh, useAuth } =
              await import("./lib/auth");
            if (cancelled) return;
            authUnlistens = await subscribeAuthEvents();
            // 窗口聚焦 / 回前台补刷 entitlement(支付完成后切回 app 即时
            // 刷新)。同步注册不 await —— 与事件订阅解耦,focus 补刷依赖
            // store state 而非监听队列,即使 auth 事件订阅失败也生效。
            entitlementRefreshCleanup = subscribeEntitlementRefresh();
            // 2026-08-29:IM 渠道 auth 恢复自愈 —— boot 拉起失败(如未登录)
            // 后,登录态恢复(未登录 → 已登录,2026-11-09 起只看登录)时自动
            // 重试拉起;与 boot 共享 startChannelWhenReadyOnce 在途去重,不会
            // 双发 channel_start。必须在下方 init() 之前安装,init 写入
            // snapshot 的迁移才能被看到。
            channelRecoveryCleanup = watchChannelAuthRecovery();
            // 2026-09-06:对偶方向 —— 登录丢失(登出)时停运行中的 IM 渠道
            // (2026-11-09 收敛:订阅过期/取消不停,也不关 coding —— Rust
            // 登录门只管启动点,运行中的渠道不会自己停;Rust 另有 60s 登录
            // 看门狗硬兜底,这里是即时 UX 层)。同一安装点:必须在 init()
            // 之前装好。
            channelAuthLossCleanup = watchChannelAuthLoss();
            // 2026-09-28(model picker):登录态建立/恢复后拉一次内置模型
            // 目录(时机①,需求文档 §3.1);权限丢失清缓存。TTL/退避双闸
            // 在 chatModels.refresh 内,重复触发安全(E4 禁轮询)。
            chatModelsCleanup = (
              await import("./lib/chatModels")
            ).watchChatModelsAuth();
            if (cancelled) {
              // race: 订阅后 component 立即 unmount，立刻 cleanup
              authUnlistens.forEach((u) => u());
              authUnlistens = [];
              entitlementRefreshCleanup?.();
              entitlementRefreshCleanup = null;
              channelRecoveryCleanup?.();
              channelRecoveryCleanup = null;
              channelAuthLossCleanup?.();
              channelAuthLossCleanup = null;
              chatModelsCleanup?.();
              chatModelsCleanup = null;
              return;
            }
            await useAuth.getState().init();
          } catch (e) {
            console.error("[auth] init failed:", e);
          }
        })();
      } catch (e) {
        if (cancelled) return;
        setShellAlive(false);
        pushMessage({
          role: "assistant",
          content: t("shellStartFailed", {
            message: e instanceof Error ? e.message : String(e),
          }),
        });
      }
    })();
    return () => {
      cancelled = true;
      channelBootAbort.abort();
      uninstallRuntimeConfigExecutor();
      if (unlistenDebug) unlistenDebug();
      if (unlistenLlm) unlistenLlm();
      else cancelPendingLlmListenerInstall();
      if (unlistenInteraction) unlistenInteraction();
      if (unlistenAgyStatus) unlistenAgyStatus();
      if (unlistenInstallNotices) unlistenInstallNotices();
      authUnlistens.forEach((u) => u());
      entitlementRefreshCleanup?.();
      channelRecoveryCleanup?.();
      channelAuthLossCleanup?.();
      chatModelsCleanup?.();
      stopChannelPolling?.();
      stopChannelWatchdog?.();
      stopSchedules?.();
      stopAnalytics?.();
      stopPeerSync?.();
      stopPeerSync = null;
      if (peerGrantsStarted) {
        stopPeerGrants();
        peerGrantsStarted = false;
      }
    };
    // setShellAlive 和 pushMessage 是 zustand 稳定引用,纳入 deps 不会重新执行 effect
  }, [setShellAlive, pushMessage, setAppInfo, setPersistError]);

  // 首屏、开启 Coding 或打开侧栏时读取本机注册表，供协作卡片与手动 AGY 卡片共用。
  // 收起侧栏只改变界面，后续事件仍会更新实例。
  const agentsSidebarOpen = useStore((s) => s.agentsSidebarOpen);
  const agentsSnapshotPrevRef = useRef<{ coding: boolean; open: boolean } | null>(null);
  useEffect(() => {
    const prev = agentsSnapshotPrevRef.current;
    agentsSnapshotPrevRef.current = { coding: codingMode, open: agentsSidebarOpen };
    // 只读 AGY 在 Coding 关闭时也需要首屏和展开回填。此处只读本机状态。
    const shouldPull = !prev || (codingMode && !prev.coding) || (agentsSidebarOpen && !prev.open);
    if (!shouldPull) return;
    let cancelled = false;
    const snapshotGuard = beginAgentStatusSnapshot();
    agentStatusSnapshot()
      .then((entries) => {
        if (!cancelled) snapshotGuard.apply(entries);
      })
      .catch(() => {})
      .finally(() => snapshotGuard.cancel());
    return () => {
      cancelled = true;
      snapshotGuard.cancel();
    };
  }, [codingMode, agentsSidebarOpen]);

  // Round-130: 订阅 zustand `requestSettingsOpen` 标志（由 llm.ts 后端
  // 硬门拒绝时调 `useAuth.getState().setRequestSettingsOpen(true)` 触发），
  // 自动打开 Settings 让用户看到订阅状态 / 续费入口。
  //
  // 为什么走 zustand flag 而不是 Tauri event listen：App.tsx 多加一个
  // `await import("@tauri-apps/api/event").then(listen(...))` 跟现有
  // `app-exit-requested` useEffect 并发跑时，vitest 的 vi.mock + dynamic
  // import 在并发 await 场景下会让第二次 listen 走真实 Tauri 模块（报
  // `Cannot read properties of undefined (reading 'transformCallback')`）。
  // 走 zustand store flag 完全避开 dynamic import listen。
  const requestSettingsOpen = useAuth((s) => s.requestSettingsOpen);
  const setRequestSettingsOpen = useAuth((s) => s.setRequestSettingsOpen);
  useEffect(() => {
    if (requestSettingsOpen) {
      setUpdateOpen(false);
      // 2026-09-06:落地 tab 可选指定(默认 null = 不改变,保留既有行为;
      // 「切自有模型」引导显式给 "general")—— 消费后复位,防粘住。
      const tab = useAuth.getState().requestSettingsTab;
      useAuth.getState().setRequestSettingsTab(null);
      void openSettings(tab ?? undefined);
      setRequestSettingsOpen(false);
    }
  }, [requestSettingsOpen, setRequestSettingsOpen, openSettings]);

  // 2026-08-14: switch 抽成 handleMenuAction —— 原生菜单 menu://action 与
  // AppMenu(应用内综合菜单)共用同一路由。about/settings/update 三弹窗互斥,
  // 避免叠层;docs 走 openExternalUrl(scheme 白名单)。
  // 2026-10-12 设置页重设计 Task 2:AgentsPanel 独立弹窗撤掉(并入 Settings
  // 「编程 Agent」tab),互斥集合里不再有 agentsPanelOpen。
  function handleMenuAction(id: string) {
    switch (id) {
      case "about":
        void openSettings("about");
        break;
      case "check_update":
        void navigation.confirmLeave().then((ok) => {
          if (ok) setUpdateOpen(true);
        });
        break;
      case "settings":
        void openSettings();
        break;
      case "shortcuts":
      case "channel":
      case "agents":
        void openSettings(id);
        break;
      case "docs":
        void openExternalUrl("https://www.yunhouai.com/docs");
        break;
      case "quit_stop_terminals":
        if (!isQuitStopAllInFlight()) {
          void navigation.confirmLeave().then((ok) => {
            if (ok) void confirmAndQuitStopAllTerminals();
          });
        }
        break;
    }
  }
  const menuActionRef = useRef(handleMenuAction);
  menuActionRef.current = handleMenuAction;

  // 2026-08-09: 原生菜单事件路由(src-tauri/src/menu_tauri.rs),逻辑在 handleMenuAction。
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    // unmount 早于 listen resolve 时,late-arriving unlisten 立即调用,防泄漏。
    let cancelled = false;
    void listen<string>("menu://action", (e) => {
      menuActionRef.current(e.payload);
    }).then((u) => {
      if (cancelled) u();
      else unlisten = u;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Round-112 fix: removed the dead `handleReconnect` helper. It was
  // only called from the dead shell.cwd watcher (also removed in this
  // round); Settings.tsx has its own `handleReconnect` for the
  // "重连 shell" button that calls the same `reconnectShell` helper.

  // —— round-78: close-requested source awareness (X vs ⌘W) ——
  // 【v2.0.1 起:⌘W 不再路由到这里】原生菜单的 Close Window 项已
  // 移除(menu_tauri.rs),⌘W 只触发 WebView keydown;close-requested
  // 现在只剩红 X / 系统关闭。下面 round-78 的 flag 机制保留为安全网,
  // 不再有 native ⌘W close-requested 需要它拦截。
  //
  // 历史(round-76/78,⌘W 仍绑在菜单项上的时代):macOS 把红 X 和
  // ⌘W 都路由到 Tauri `close-requested`。Round-76 一刀切拦截,破坏
  // 了用户心智模型:
  //   - Red X (close button)  → user expects the APP to close.
  //   - ⌘W (Cmd+W hotkey)     → user expects the active TAB to close.
  //
  // Round-78 separates the two by signaling through a module-level flag:
  // ⌘W's JS-keydown handler in the effect below calls
  // `markKeyboardClosePending()` BEFORE invoking closeTab().  When
  // close-requested fires shortly after, the handler below sees the
  // flag and returns "intercept" — keeping the window alive (the tab
  // is being closed by onKey in parallel; we do NOT call closeTab
  // again here to avoid a double-close race).  Close-requested with
  // no preceding ⌘W means the X button or system close — return
  // "allow" so the OS closes the window normally.
  //
  // Round-91 / v33 之后的 ⌘W 语义(与这段注释的原始版本不同,以
  // 此处为准):
  //   - ⌘W 焦点在 shell + 有非最后 tab → 关 active pane(tab 级确认)
  //   - ⌘W 焦点在 shell + 最后一个 tab 的最后一格 → confirmAndCloseApp
  //     (app 级确认 → drain → requestAppClose;v33,iTerm2 语义:
  //     最后一个 tab 就是窗口,不再允许零 tab 僵尸窗口)
  //   - ⌘W 无 tab / 焦点不在 shell → 同一 confirmAndCloseApp 路径
  // 只有「焦点在 shell」的两条路径会 markKeyboardClosePending
  // (trailing native close-requested 据此 intercept);
  // not-in-shell 路径刻意不标 flag(它要的就是关 app,不是拦截)。
  // confirmAndCloseApp 的 finally 会在 resolve 后立刻清 flag
  // (round-91 race fix 同款)。
  //
  // ⌘Q is unaffected — it goes to NSApplication.applicationShouldTerminate:
  // which is a separate path that doesn't reach this handler.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    (async () => {
      try {
        unlisten = await installWindowCloseIntercept(async () => {
          // Check the keyboard-close flag FIRST, before any async log, so
          // the round-78/91 ⌘W race semantics don't shift due to jsDebug
          // microtask latency.
          if (isKeyboardClosePending()) {
            await jsDebug("keyboard close pending -> intercept");
            return "intercept";
          }
          if (!await navigationRef.current.confirmLeave()) return "intercept";
          await jsDebug("onCloseRequested handler entered");
          // Red X / system close / menu Quit: always confirm (round-90).
          // Custom in-app modal (round-90c) — replaced plugin-dialog's
          // NSAlert for icon / position control. app-center position
          // (whole window), warning variant not needed (no NSAlert icon).
          await jsDebug("showing askConfirm");
          // v2.0.1 防御性去重(收窄版,review Important-1):仅当屏上
          // 已是【app 级关闭确认】时才 intercept —— 那是同一次关闭
          // 手势重复触发的 handler 实例(历史注册竞态的双弹窗直接来
          // 源,~/.kaya/logs 2026-08-15 实证 2 个、08-09 4 个;根因
          // 已在 tauri.ts 修掉)。屏上是 tab 关闭 / logout 等其它确认
          // 框时放行:askConfirm 的 singleton「最新者优先」会替换它,
          // 红 X 的合法关闭意图不被静默吞掉。检查紧贴
          // askAppCloseConfirm,收窄 check-then-act 窗口(review
          // Minor-1)。
          if (isAppCloseConfirmOpen()) {
            await jsDebug(
              "app-close confirm already open -> intercept (dedup)",
            );
            return "intercept";
          }
          const confirmed = await askAppCloseConfirm();
          await jsDebug(`askConfirm resolved ${confirmed}`);
          if (!confirmed) return "intercept";
          // Round-111 (review C6): merge every alive tab's HISTFILE
          // into the global `~/.zsh_history` before the window
          // actually closes. Pending / dead tabs are skipped (no
          // HISTFILE to merge from). `mergeAllAliveTabHistory` uses
          // Promise.allSettled internally so a single failing merge
          // doesn't block the others — the per-tab HISTFILE is
          // preserved on disk for a future successful merge. Also
          // called from `requestAppClose` (⌘W + focus not in shell)
          // and via closePane (per-pane ⌘W + focus in shell — that path
          // is already handled inside closePane itself, awaited).
          //
          // ⌘Q on macOS still bypasses both `onCloseRequested` and
          // `requestAppClose` — that path requires a Rust-side
          // tauri::Builder::run ExitRequested hook (planned follow-up;
          // see CLAUDE.md round-111 review section).
          //
          // round-114 (P0-A): drain the debounced persist buffer so a
          // trailing set() from a still-streaming tool call, or from the
          // ⌘W confirmation flow that mutates `shellAlive`, survives
          // the close. `drainBeforeClose` wraps both the history merge
          // AND the persist flush so future close paths (the planned
          // Rust ExitRequested hook for ⌘Q) cannot forget either half.
          await jsDebug("draining before close");
          await drainBeforeClose();
          await jsDebug("drain done, allowing close");
          return "allow";
        });
      } catch {
        // Tauri API not available (e.g. in tests without shim).  Fail
        // silently — the bubble-phase window keydown handler below
        // still catches ⌘W when the event reaches JS (Chromium behavior),
        // so dev workflows are not broken.
      }
    })();
    return () => {
      if (unlisten) unlisten();
    };
  }, [t]);

  // Round-119 (v1.1.6): ⌘Q on macOS bypasses the WebView's
  // onCloseRequested handler (it goes through
  // NSApplication.applicationShouldTerminate: which fires a
  // Tauri-level RunEvent::ExitRequested instead). The Rust hook
  // (src-tauri/src/lib.rs::run) catches that event with
  // api.prevent_exit() and emits "app-exit-requested". This
  // listener drains the per-tab HISTFILE content into
  // ~/.zsh_history (the same drainBeforeClose helper used by the
  // red-X and ⌘W-not-in-shell paths) and then acks via
  // appExitAfterMerge — which calls app.exit(0), fires a SECOND
  // RunEvent::ExitRequested with code=Some(0), and the Rust hook
  // allows that one through to actually close the process.
  //
  // The listener is registered once at App mount and lives for
  // the App's lifetime (no dependencies — we never re-subscribe).
  // A failure in the drain (e.g. an IPC rejection) still proceeds
  // to appExitAfterMerge so the user isn't trapped in a hung app
  // — the worst case is the same bug we're trying to fix (lost
  // history on quit), which is no worse than the pre-round-119
  // baseline. drainBeforeClose itself uses Promise.allSettled
  // internally so one failing merge doesn't block the others.
  useEffect(() => {
    let unlistenExit: (() => void) | null = null;
    (async () => {
      try {
        const { listen } = await import("@tauri-apps/api/event");
        unlistenExit = await listen("app-exit-requested", async () => {
          try {
            await drainBeforeClose();
          } catch (e) {
            if (import.meta.env.DEV) {
              console.warn("[round-119] drainBeforeClose on ⌘Q failed", e);
            }
            // Fall through and ack anyway so the app actually
            // exits — see comment above.
          }
          try {
            await appExitAfterMerge();
          } catch (e) {
            if (import.meta.env.DEV) {
              console.warn(
                "[round-119] appExitAfterMerge invoke failed",
                e,
              );
            }
            // If the ack command itself fails, the Rust hook is
            // still holding the exit open. Force-exit via the
            // Tauri window API as a last resort so the user isn't
            // stuck. The two known failure modes (Rust IPC
            // channel closed because the WebView is already
            // tearing down, or the user force-quit mid-flight) are
            // both already past the point where we can preserve
            // history — we just want the app to actually close.
            try {
              const { getCurrentWindow } = await import(
                "@tauri-apps/api/window"
              );
              await getCurrentWindow().close();
            } catch {
              // No-op: in a Tauri dev WebView (Chromium) there's
              // no Tauri-runtime close to invoke. The browser
              // window is still up.
            }
          }
        });
      } catch {
        // Tauri API not available (e.g. in tests without shim).
        // Fail silently — the red-X and ⌘W paths still drain via
        // the installWindowCloseIntercept handler above.
      }
    })();
    return () => {
      if (unlistenExit) unlistenExit();
    };
  }, []);

  // Round-133: 拦截 WebView 内置 reload 入口(右键菜单 / Cmd+R /
  // Shift+Cmd+R / F5 / Ctrl+R)。装一次,App 生命周期内不重装。
  // 详见 src/lib/reloadBlocker.ts。
  useEffect(() => {
    return installReloadBlocker();
  }, []);

  // —— Round-112 fix: removed the dead round-91 `shell.cwd` watcher.
  //
  // 原意图:用户通过 Settings → General 输入新 cwd → `setShellCwd`
  // 写 store → 这个 watcher 触发 `handleReconnect()` 给 active tab
  // 重建 PTY + 锚定新 cwd。
  //
  // 删除原因(兑现 round-91 TODO 选项 b — dead code 清理):
  //   - `setShellCwd` 在 round-91 之后没有任何生产调用方(连带
  //     删掉,tests 同步清理)。
  //   - round-111 review C5 给 `setTabCwdById` 加了"active tab 时
  //     镜像到 shell.cwd"的逻辑,意外让这个 watcher 复活:每次
  //     用户在 PTY 里 `cd`,OSC 7 → scanner → setTabCwdById →
  //     shell.cwd 变化 → watcher 触发 handleReconnect → 整个 shell
  //     重新加载。这是用户报告的 "cd 命令切换目录 整个shell 就会
  //     重新加载" bug 的根因。
  //   - 修法:删 watcher + 删 setShellCwd(都无生产调用方);**保留**
  //     setTabCwdById 的 mirror,因为 safety.ts /
  //     SettingsAudit.tsx 直接读 shell.cwd 来取 active shell 的 cwd。
  //     mirror 在,只是没了 watcher 这个唯一副作用触发器。
  //
  // —— 拖拽分隔条 ——
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      if (!draggingRef.current) return;
      const left = document.querySelector(".pane-chat")?.getBoundingClientRect().left ?? 0;
      const w = Math.max(1, window.innerWidth - left);
      const pct = Math.min(
        100 - MIN_TERMINAL,
        Math.max(MIN_CHAT, ((e.clientX - left) / w) * 100),
      );
      setChatPct(pct);
    };
    const onUp = () => {
      draggingRef.current = false;
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, []);

  // —— v22: hotkey handler ——
  // - ⌘T       → new tab
  // - ⌘W       → close active pane (v31 / Task 6; 最后一格 = 关整 tab)
  // - ⌘D/⌘⇧D   → split active pane vertically/horizontally (v31 / Task 5)
  // - ⌘1-⌘9    → select tab at index i-1 (steals ⌘1 from layout)
  // - ⌘⇧[/⌘⇧]  → cycle prev/next tab with wrap
  // - ⌘2       → terminal-focused (still owned by round-74 layout)
  // - ⌘0       was split-mode (round-74); v22 reassigns to last tab
  //
  // Windows 移植 Phase 3a(2026-08-24):modifier 判定统一走
  // src/lib/platform.ts 的 helper —— macOS = ⌘(metaKey,行为与下表
  // 逐字节等价),Windows = Ctrl+Shift(⌘T→Ctrl+Shift+T、⌘W→Ctrl+Shift+W、
  // ⌘D→Ctrl+Shift+D(仅 row 变体)、⌘1-9/⌘0→Ctrl+Shift+数字、
  // ⌘=/⌘-→Ctrl+Shift+= / -、⌘⇧[/]→Ctrl+Shift+[/]、⌘⇧F→Ctrl+Shift+F);
  // ⌘⌥ 组合(pane 导航 / TabStrip 重排)在 Windows 上是 Ctrl+Alt。
  // 裸 Ctrl+letter 两个平台都透传 PTY(round-118 设计意图不变)。
  //
  // round-79:form-field guard 已 REMOVED —— app 热键无论焦点是否在
  // INPUT/TEXTAREA/contentEditable 都生效(详见下方 handler 内的
  // round-79 注释;macOS 标准:⌘T/W/1/0/⇧[/⇧] 是全局 app shortcut)。
  // xterm overlay 的 textarea 不会把 ⌘T/⌘W/⌘1-⌘9/⌘⇧[/⌘⇧] 当字符消费
  // (encodeKey 不处理 modifier 组合),window 级 capture 拦截是安全的。
  //
  // Note: v2.0.1 起原生菜单不再绑定 ⌘W(menu_tauri.rs 移除了
  // Close Window 项 —— 它会在 OS 层触发 performClose: →
  // close-requested,抢在 keydown 前,使这里的上下文语义在真机
  // 落空)。⌘W 现在在 macOS / Chromium 都到达这个 listener,它是
  // ⌘W 的唯一 owner:焦点在 shell 关 pane,否则 confirmAndCloseApp。
  // close-requested 只剩红 X / 系统关闭(由上面的 interceptor 处理)。
  const { createTab, selectTab, splitPane } = tabsHook;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // 2026-11-16:既有行为,本轮补契约说明 —— 模态浮层打开时全局热键
      // **整体让位**。键盘归属不在 App:待处理抽屉自己处理 Escape(窗口
      // capture 里关抽屉)与数字应答(抽屉内 onKeyDown → 聚焦项按钮);Tab
      // 隔离由 App 给抽屉兄弟面(app-body / 设置与工具容器)加的 `inert` 与
      // 窄窗 Agent 浮层各自的 Tab 循环负责,抽屉本身不做 Tab 循环。因此后台
      // tab 的 ⌘1-⌘9 / ⌘W / ⌘T / ⌘⇧F 在这里一律不触发:抽屉开着时按键不该
      // 在背后换 tab、关 tab 或弹退出确认。顶栏鼠标导航走 pointer 路径,不
      // 经过这个 keydown 早退,不需要为「还能点顶栏」放行后台热键。
      // 可见性条件:两个浮层都是**条件挂载**(未打开时不渲染),这里只排除
      // 落在 inert / hidden / aria-hidden 祖先里的节点(隐藏工作区保留的浮层
      // 不算接管),不是完整的 CSS 可见性判定。
      // 契约回归锁:App.hotkeys.test.tsx「浮层打开时全局热键让位」+ 真实
      // 组件的 PendingDecisionsDrawer.test.tsx(portal class 挂载 / 卸载)。
      if (document.querySelector("dialog.git-approval[open]")) return;
      if (document.querySelector(".tab-overview")) {
        if (appModifierPressed(e) && /^(t|w|d|s|f|[0-9])$/i.test(e.key)) e.preventDefault();
        return;
      }
      if ([...document.querySelectorAll(".pending-drawer-overlay, .agents-sidebar--overlay")]
        .some((element) => !element.closest('[inert], [hidden], [aria-hidden="true"]'))) return;
      if (navigationRef.current.location.kind !== "workspace") {
        if (e.isComposing || e.keyCode === 229) return;
        if (e.key === "Escape") {
          if (document.querySelector(".modal-mask, .confirm-dialog-overlay, .app-menu, [data-navigation-overlay]")) return;
          // 行内取消先交给目标控件；capture 阶段不能等局部 handler stopPropagation。
          if (e.target instanceof Element && e.target.closest("[data-local-escape]")) return;
          e.preventDefault();
          void navigationRef.current.back();
        } else if (appModifierPressed(e) && appHotkeyNoShift(e) && !e.altKey && e.key.toLowerCase() === "w") {
          e.preventDefault();
          void navigationRef.current.confirmLeave().then((ok) => { if (ok) void confirmAndCloseApp(); });
        } else if ((appModifierPressed(e) && /^(t|d|s|f|[0-9]|\[|\])$/i.test(e.key)) || appAltModifierPressed(e)) {
          e.preventDefault();
        }
        return;
      }
      // E23(2026-09-18):全局 Esc = 停止当前 LLM 回合。此前 Esc 只挂在
      // Composer textarea 的 onKeyDown 上,焦点不在输入框时(聊天滚动区 /
      // 顶栏 / body)永远到不了 stopAgent —— 用户按 Esc 无反应。
      // 守卫(顺序即优先级):
      //  - 仅在流式中(llmStreaming)生效;空闲时 Esc 无 app 语义,原样放行
      //    (不 preventDefault)。
      //  - modal/确认弹窗打开时不抢:Esc 属于 modal(关弹窗),选择器与
      //    Composer / Terminal 的 modal 守卫一致。
      //  - 焦点在终端 overlay 时不拦截:Esc 照常进 PTY(vim / fzf / TUI
      //    依赖它),Terminal.tsx 会把它编码成 \x1b 写下去。
      //  - 焦点在 composer 内时让位给 Composer 自己的 Esc 处理(同一按键
      //    不双路径;stopAgent 本身幂等,这里保持单一职责)。
      //  - v2.3.3 review R1:IME 合成中(Esc 属于输入法,取消候选窗)与
      //    自带 Esc 语义的局部 UI 一律放行 —— 这些 handler 在 bubble /
      //    target 阶段,capture 的 preventDefault 挡不住它们,不豁免会
      //    一次按键双生效(关面板 / 取消重命名的同时误停 LLM 回合):
      //    表单控件(tab 重命名输入框 / TaskPanel 行内编辑等)与
      //    TaskPanel 面板本体(Esc = 关面板)。
      if (e.key === "Escape") {
        if (!useStore.getState().llmStreaming) return;
        if (document.querySelector(".modal-mask, .confirm-dialog-overlay")) return;
        // v2.3.3 review R2:AppMenu / ModelSwitcher 下拉菜单打开时 Esc = 关
        // 菜单(bubble 阶段各自消费,focus 在 topbar 按钮上),与 modal 同款
        // 「存在即放行」——不豁免会双生效(菜单关了 + 回合被误停)。
        // .app-menu 仅在菜单打开时挂载(AppMenu / ModelSwitcher 同);
        // .tab-strip-agent-menu 同样只在新建 tab 的 Agent 启动菜单打开时
        // 挂载(TabStrip 的 document Escape 关菜单并回焦入口)。
        if (document.querySelector(".app-menu, .tab-strip-agent-menu")) return;
        if (e.isComposing || e.keyCode === 229) return;
        const ae = document.activeElement;
        // instanceof Element(非 HTMLElement):SVGElement 也有 closest,
        // focusable 裸 svg 不至于跳过全部豁免(agent-21 R2 观察)。
        if (ae instanceof Element) {
          if (ae.classList.contains("terminal-overlay")) return;
          if (ae.closest("input, textarea, select, [contenteditable]")) return;
          if (ae.closest(".composer")) return;
          if (ae.closest(".task-panel")) return;
        }
        e.preventDefault();
        stopAgent();
        return;
      }
      // ─── Round-79 (2026-07-07):form-field guard REMOVED for app hotkeys.
      // 之前的实现把这个 guard 放在 handler 开头,导致用户在 terminal
      // overlay (TEXTAREA) 或 chat composer (TEXTAREA) 里按 ⌘T/W/1/0
      // 时整个 handler 直接 return,browser 默认行为(开发模式开新
      // tab)发生。
      //
      // macOS 标准行为(iTerm2 / WezTerm / VSCode / Chrome):⌘T/W/1/0/⇧[/⇧]
      // 都是全局 app shortcut,无论焦点在哪个 pane 都要生效。form-field
      // guard 现在只用来防御未知 metaKey 组合(⌘Z / ⌘A 等)在所有分支
      // 都没匹配上时不要误吞 textarea 自带的快捷键。
      //
      // 关键事件顺序:这个 handler 现在注册在 **capture 阶段**,先于
      // Terminal.tsx 的 capture keydown 跑(因为 App 是父组件,先 mount),
      // 也先于 overlay 的 listener。对 Cmd+app-hotkeys 调 preventDefault
      // 后,事件继续往下走也不会让 Terminal 把 metaKey 当字符写 PTY
      // (因为 Terminal 的 capture listener 有 `__yhHandled` flag 机制
      // 处理;App 这边调了 preventDefault 也不影响 Terminal 的内部逻辑)。
      // v31 / Task 7 — ⌘⌥←/→/↑/↓(macOS)/ Ctrl+Alt+←/→/↑/↓(Windows,
      // Phase 3a): tab 内 pane 焦点导航。方向解析用 DOM 几何法
      // (paneNav.findPaneInDirection):读所有可见
      // .pane-leaf[data-pane-id] 的 rect,按「主轴距离 + 垂直轴偏移」
      // 打分取最近。命中后 setActivePaneId + rAF 内 focus 目标 pane
      // 的 overlay(与 terminalTabs.selectTab 的聚焦路径同模式)。
      //
      // 本分支自带 modifier 判定(appAltModifierPressed),放在主闸之前:
      // Windows 的 chord 是 Ctrl+Alt,与主 chord(Ctrl+Shift)不同,过不了
      // 主闸。macOS 上 appAltModifierPressed ≡ metaKey && altKey,而下方
      // 主闸内各分支都要求 !altKey,提前不改变任何 macOS 按键的分支归属。
      //
      // 与 TabStrip 的 ⌥⌘←/→(round-118,tab 重排)的关系:TabStrip
      // 的 handler 只在焦点位于 [role="tablist"] 内时生效;焦点在
      // tablist 时这里直接让位(不 preventDefault、不导航),避免
      // 同一按键既挪 pane 又重排 tab。TabStrip 的 listener 在
      // bubble 阶段,本 handler 在 capture 阶段,让位必须在这里做。
      if (
        appAltModifierPressed(e) &&
        (e.key === "ArrowLeft" ||
          e.key === "ArrowRight" ||
          e.key === "ArrowUp" ||
          e.key === "ArrowDown")
      ) {
        const target = e.target;
        if (
          target instanceof Element &&
          target.closest('[role="tablist"]')
        ) {
          return;
        }
        e.preventDefault();
        const st = useStore.getState();
        const tab = st.terminal.tabs.find(
          (t) => t.id === st.terminal.activeTabId,
        );
        if (!tab) return;
        const dirMap = {
          ArrowLeft: "left",
          ArrowRight: "right",
          ArrowUp: "up",
          ArrowDown: "down",
        } as const;
        const next = findPaneInDirection(
          tab.activePaneId,
          dirMap[e.key as keyof typeof dirMap],
        );
        if (next) {
          st.setActivePaneId(tab.id, next);
          requestAnimationFrame(() => {
            document
              .querySelector<HTMLTextAreaElement>(
                `textarea.terminal-overlay[data-pane-id="${CSS.escape(next)}"]`,
              )
              ?.focus({ preventScroll: true });
          });
        }
        return;
      }

      // ⌘ only(macOS)/ Ctrl+Shift only(Windows,Phase 3a,判定走
      // platform.ts::appModifierPressed)—— 裸 Ctrl+letter combinations
      // are deliberately passed through to the PTY. Industry-standard
      // (iTerm2 / WezTerm / Alacritty / VSCode integrated terminal all do
      // the same): readline / vim / bash / fzf need Ctrl+W
      // (backward-kill-word), Ctrl+T (transpose), Ctrl+1-9
      // (digit-arg / count), Ctrl+A/E/K/U (line ops), etc. The PTY encoder
      // (`src/lib/terminalKeys.ts::encodeKey`) already maps Ctrl+letter →
      // 0x01-0x1a; the only reason it wasn't being reached pre-round-118 was
      // this `mod` check treating Ctrl as an app-hotkey modifier.
      if (!appModifierPressed(e)) return;

      // ─── Tab hotkeys (v22, spec §Hotkeys) ─────────────────────────
      // ⌘T: new tab inheriting active tab's cwd
      if ((e.key === "t" || e.key === "T") && appHotkeyNoShift(e) && !e.altKey) {
        e.preventDefault();
        void createTab();
        return;
      }
      // v31 / Task 5 — ⌘D: 垂直分屏（左右,dir "row"）;⌘⇧D: 水平分屏
      // （上下,dir "col"）。iTerm2 语义。shift+"d" 的 e.key 是 "D",
      // 两个字面量都要匹配;alt 让位给 ⌥⌘D 类的未来绑定。
      // splitPane（terminalTabs.ts）内部 fresh-read store:cwd 继承
      // active pane、splitLeaf 插入 activePaneId 处、activePaneId 切到
      // 新 pane、HISTFILE seed;新 pane 是 pending,<Terminal> mount
      // 后走 D1 建 PTY。无 active tab 时返回 null（no-op）。
      // Windows(Phase 3a):基础 chord 自带 Shift,⌘D / ⌘⇧D 两个变体
      // 无法区分 —— Ctrl+Shift+D 恒为基础动作(dir "row"),水平分屏
      // (col)在 Windows 上改由 Ctrl+Shift+S(Stack,上下堆叠)承担
      // (2026-08-26,见下方分支);帮助面板同步列出该行。
      if ((e.key === "d" || e.key === "D") && !e.altKey) {
        e.preventDefault();
        void splitPane(isMacPlatform() && e.shiftKey ? "col" : "row");
        return;
      }
      // Windows-only:Ctrl+Shift+S = 水平分屏(上下,dir "col";2026-08-26)。
      // 必须 isWindowsHost() 门控 —— macOS 的 ⌘S 保持未绑定(不与未来的
      // 保存/设置语义抢键);Windows 上 ⌘⇧D 形态不可达(chord 自带 Shift),
      // 借 S(Stack)补位。alt 让位给 Ctrl+Alt 系(pane 导航)。
      if (isWindowsHost() && (e.key === "s" || e.key === "S") && !e.altKey) {
        e.preventDefault();
        void splitPane("col");
        return;
      }
      // ⌘W: close active pane (v31 / Task 6; round-78 — also mark
      // keyboard-close so a macOS-native close-requested could be
      // identified as ⌘W and intercepted, rather than treated as a
      // window-close button press).【v2.0.1】菜单 Close Window 项
      // 已移除,⌘W 不再产生 trailing native close-requested;
      // markKeyboardClosePending 保留为 legacy 安全网(见 tauri.ts
      // round-78 注释),不再有配对事件。
      //
      // Round-91 (2026-07-08): 拆分 ⌘W 行为基于焦点位置。
      //   - 焦点在 terminal-overlay (shell) → close active pane(v31 /
      //     Task 6;单 pane tab 下 = 关整 tab,与原行为一致)
      //   - 焦点不在 shell(chat composer / settings / body) → 关闭整个 app
      //     用户报告 2026-07-08:"聚焦不在 shell 中时, 要能关闭整个 app?"
      //   - 焦点在 body + no tabs → 仍然弹 app confirm(用户用 ⌘W 表达
      //     "关 app"的意图,空 strip 不会让 app 永远关不掉)
      if ((e.key === "w" || e.key === "W") && appHotkeyNoShift(e) && !e.altKey) {
        e.preventDefault();
        const ae = document.activeElement;
        const focusInShell =
          ae instanceof HTMLElement &&
          ae.classList.contains("terminal-overlay");
        const state = useStore.getState();
        const active = state.terminal.activeTabId;

        if (focusInShell && active) {
          // v31 / Task 6:⌘W(焦点在 shell)关 active tab 的 **active
          // pane**,不再是整 tab。v33 起有特判:最后一个 tab 的最后一格
          // 走 confirmAndCloseApp(关 app,见下);其余仍由 closePaneCore
          // 内部「树删空」分支处理(含邻居 tab 切换)。
          // hasForeground 确认由 confirmClosePane 按 pane 粒度处理。
          //
          // markKeyboardClosePending() 标记 ⌘W 意图 —— round-78 时代
          // 用来让紧随的 macOS native close-requested 识别 ⌘W 并
          // intercept。【v2.0.1】菜单 Close Window 项已移除,不再有
          // trailing native close-requested,这行调用是 legacy 安全网
          // (见 tauri.ts round-78 注释),保留以便未来路由变化时可辨识。
          //
          // Round-120 self-review #1 fix(时序保留):只在确认
          // tab/pane 存在之后才 set keyboard-close-pending flag。
          // Pre-fix flag 在 find() 之前就 set,stale activeTabId
          // (并发 closeTab / onError 翻 dead)会留下 flag 却没有
          // 对应的关闭动作 → trailing close-requested 被误 intercept
          // 200ms,用户看到"什么都没关"。Task 6 把 pane 存在性也
          // 纳入同一个 guard(corrupt activePaneId 同理不标记)。
          const tab = state.terminal.tabs.find((t) => t.id === active);
          const pane = tab ? tab.panes[tab.activePaneId] : undefined;
          if (!tab || !pane) return;
          markKeyboardClosePending();
          // v33 (2026-08-18): 最后一个 tab 的最后一格 → 关 app(iTerm2
          // 语义:最后一个 tab 就是窗口)。confirm 措辞是 app 级("退出
          // kaya"),confirmAndCloseApp 内部 drain + requestAppClose;
          // tab 保留在 store,下次启动 restore(同红 X 语义)。
          // 不做「自动补新 tab」—— shell 启动即退时会变成无限 spawn
          // 死循环(见 terminalTabs.ts v33 注释块)。
          if (isLastPaneOfLastTab(pane.id)) {
            void confirmAndCloseApp();
            return;
          }
          void confirmClosePane(tab, pane).then((ok) => {
            if (ok) void closePane(pane.id);
          });
          return;
        }

        // 新路径:焦点不在 shell(或者有 shell 但没 active tab,等价于
        // 焦点在 body) → 走 app close 流程。弹 askConfirm,resolve=true
        // 后调 requestAppClose(): markAppCloseConfirmed() 让
        // Tauri close-requested handler 不再弹第二次 confirm,然后调
        // getCurrentWindow().close()。
        //
        // 这里不调 markKeyboardClosePending — 我们要的是 app 关闭,不是
        // ⌘W → close-tab 拦截语义。
        //
        // Round-111 review C6: await the history merge BEFORE calling
        // requestAppClose() — `requestAppClose` sets the
        // `isAppCloseConfirmed` flag which the close intercept handler
        // short-circuits on, so the merge MUST happen here (not in the
        // handler body) for this close path.
        //
        // v33: 同一套 confirm+drain+close 收敛到 confirmAndCloseApp
        // (⌘W-not-in-shell / ⌘W-最后一格 / TabStrip ×-最后 tab / EOF-
        // 最后一格共用),行为不变:confirm 措辞、drain、requestAppClose。
        void confirmAndCloseApp();
        return;
      }
      // Round-77: read the CURRENT tab list fresh on every keypress.
      // Pre-fix bug: this effect's deps were [setViewMode, setLastActivePane]
      // so it ran ONCE at first render — `tabList` captured there was
      // stale after the user ⌘T'd new tabs or reordered by drag, and ⌘N /
      // ⌘⇧[ / ⌘⇧] would either clamp incorrectly or land on the wrong
      // tab.  Mirror the same fresh-state pattern as createTab / closeTab /
      // selectTab (all of which read `useStore.getState()` inside their
      // bodies and stay correct across re-renders).
      const curTabs = useStore.getState().terminal.tabs;
      // ⌘1-⌘9: select tab at index i-1 (clamped to tabs.length).
      // Round-81 (2026-07-07): the `e.key !== "2"` exclusion that kept
      // ⌘2 reserved for the layout hotkey (terminal-focused view mode)
      // is REMOVED. v22 multi-tab should let ⌘1-⌘9 all behave the
      // same (macOS-standard: iTerm2 / Chrome / VSCode all fire
      // ⌘1-⌘9 as tab/group switches). The layout hotkey is dropped
      // from this binding; users switch view mode via the UI button.
      // Regression guard in App.hotkeys.test.tsx
      // (`⌘2 selects the SECOND tab`).
      // Windows(Phase 3a):chord 自带 Shift,US 布局下 Shift+数字的
      // e.key 是符号(!@#…),appHotkeyDigit 改用物理键码 e.code 取数字;
      // macOS 维持 e.key 判定(布局感知,与现状一致)。
      const hotkeyDigit = appHotkeyDigit(e);
      if (
        hotkeyDigit !== null &&
        hotkeyDigit !== "0" &&
        appHotkeyNoShift(e) &&
        !e.altKey
      ) {
        const idx = parseInt(hotkeyDigit, 10) - 1;
        if (idx < curTabs.length) {
          e.preventDefault();
          selectTab(curTabs[idx]!.id);
        }
        return;
      }
      // ⌘0: round-98 — reset font size to FONT_SIZE_DEFAULT (12.5px).
      // Conflicts with the round-77 ⌘0 → last tab handler that lived
      // here before; the user explicitly approved the conflict
      // ("command + 0， 快捷键不重复就ok") because Cmd+0 → reset font
      // is the macOS-standard (Chrome / VSCode / iTerm2 reset zoom
      // on Cmd+0). Last-tab is still reachable via ⌘⇧] (next with
      // wrap, lands on last if cur is the first).
      //
      // ⌘= / ⌘+ : bump font size up by FONT_SIZE_STEP (1px), clamped
      // to FONT_SIZE_MAX. ⌘= on US Mac keyboards is the unshifted
      // "=" key; ⌘+ is the same physical key with Shift. Match both
      // so users with non-US layouts (where "+" is its own key) work.
      //
      // ⌘- : bump font size down by FONT_SIZE_STEP, clamped to
      // FONT_SIZE_MIN. The "-" key is unambiguous across layouts.
      //
      // All three go through useStore.setFontSize (which clamps).
      // Terminal.tsx subscribes to store.fontSize and re-fits its xterm
      // on every change — so the imperative ref.setFontSize call that
      // round-98 originally used here is gone. Inactive tabs that
      // mount AFTER a font change pick up the new value via the same
      // subscription. showToast gives a brief "Font: 14.5" hint so the
      // user can see the new size even when their terminal is full of
      // text. Skipped silently when no tab is active.
      if (hotkeyDigit === "0" && appHotkeyNoShift(e) && !e.altKey) {
        e.preventDefault();
        const store = useStore.getState();
        // round-98 (review): skip when already at the default so we
        // don't spam a redundant "Font: 12.5" toast on every ⌘0
        // press. Matches the ⌘=/⌘- boundary guards.
        if (store.fontSize !== FONT_SIZE_DEFAULT) {
          store.setFontSize(FONT_SIZE_DEFAULT);
          showToast("info", `Font: ${FONT_SIZE_DEFAULT}`);
        }
        return;
      }
      if ((e.key === "=" || e.key === "+") && !e.altKey) {
        e.preventDefault();
        const store = useStore.getState();
        const next = Math.min(FONT_SIZE_MAX, store.fontSize + FONT_SIZE_STEP);
        if (next !== store.fontSize) {
          store.setFontSize(next);
          showToast("info", `Font: ${next}`);
        }
        return;
      }
      // Windows(Phase 3a):chord 自带 Shift,US 布局下 Shift+- 的 e.key
      // 是 "_",两个字面量都匹配;macOS 上 "_" 必带物理 shift,被
      // appHotkeyNoShift 排除(与改造前的 !e.shiftKey 判定等价)。
      if ((e.key === "-" || e.key === "_") && appHotkeyNoShift(e) && !e.altKey) {
        e.preventDefault();
        const store = useStore.getState();
        const next = Math.max(FONT_SIZE_MIN, store.fontSize - FONT_SIZE_STEP);
        if (next !== store.fontSize) {
          store.setFontSize(next);
          showToast("info", `Font: ${next}`);
        }
        return;
      }
      // ⌘⇧[ / ⌘⇧] : cycle prev/next with wrap(Windows: Ctrl+Shift+[ / ],
      // shift 已含在 chord 里,appHotkeyShiftVariant 恒 true)
      if (appHotkeyShiftVariant(e) && (e.key === "[" || e.key === "{")) {
        e.preventDefault();
        const total = curTabs.length;
        if (total > 0) {
          const cur = useStore.getState().terminal.activeTabId;
          const idx = curTabs.findIndex((t) => t.id === cur);
          const prev = (idx - 1 + total) % total;
          selectTab(curTabs[prev]!.id);
        }
        return;
      }
      if (appHotkeyShiftVariant(e) && (e.key === "]" || e.key === "}")) {
        e.preventDefault();
        const total = curTabs.length;
        if (total > 0) {
          const cur = useStore.getState().terminal.activeTabId;
          const idx = curTabs.findIndex((t) => t.id === cur);
          const next = (idx + 1) % total;
          selectTab(curTabs[next]!.id);
        }
        return;
      }
      // ⌘⇧F: toggle focus mode (same as the AppMenu 「聚焦」 item).
      // F = Focus mnemonic; the ⌘⇧ prefix matches the other "variant"
      // hotkeys (⌘⇧D split-horizontal, ⌘⇧[/] prev/next tab). No conflict
      // with tab switching (⌘1-9) or Ctrl+letter pass-through.
      if (appHotkeyShiftVariant(e) && (e.key === "f" || e.key === "F") && !e.altKey) {
        e.preventDefault();
        toggleFocusMode();
        return;
      }

      // ─── Layout hotkeys (round-74) ────────────────────────────────
      // round-81: ⌘2 was REMOVED from the layout hotkey table. ⌘1-⌘9
      // now uniformly select tabs (macOS-standard: iTerm2 / Chrome /
      // VSCode). Focus-mode toggling now lives in the ⌘⇧F branch above
      // (plus the topbar .workspace-views three-state group).
    };
    // Capture 阶段:先于 Terminal.tsx 的 window-capture keydown 跑,
    // 也先于 overlay 的 capture listener。理由:app-level hotkeys
    // (⌘T/W/1/0/⇧[/⇧]) 必须在浏览器默认行为之前 preventDefault。
    window.addEventListener("keydown", onKey, { capture: true });
    return () =>
      window.removeEventListener("keydown", onKey, { capture: true });
  }, [setViewMode, setLastActivePane]);

  return (
    <LocaleProvider>
      <AppNavigationContext.Provider value={navigation}>
      <div className="app-root">
      <div className="app-topbar" onClickCapture={(event) => {
        const target = event.target as HTMLElement;
        if (target.closest("button") && !target.closest('[data-testid="pending-decisions-toggle"]')) {
          setPendingOpen(false);
        }
      }}>
        <AppMenu onAction={handleMenuAction} onToggleFocus={() => { setOverview(false); toggleFocusMode(); }} />
        <img className="app-logo" src={kayaLogo} alt="" />
        <span className="app-title">kaya</span>
        <span className="app-project" title={projectCwd}>{projectCwd?.split(/[/\\]/).filter(Boolean).at(-1)}</span>
        <div className="app-topbar-right">
          <div className="workspace-views" role="group" aria-label={t("chat:workspace.view")}>
            {([
              ["split", "split"], ["chat-focused", "chat"], ["terminal-focused", "terminal"],
            ] as const).map(([mode, icon]) => <button type="button" key={mode}
              className="icon-btn" title={t(`chat:workspace.${icon}`)} aria-label={t(`chat:workspace.${icon}`)}
              aria-pressed={viewMode === mode} onClick={() => { setOverview(false); setViewMode(mode); }}>
              <WorkspaceIcon name={icon} />
            </button>)}
          </div>
          <button
            className={`ghost-btn coding-mode-toggle${codingMode ? " coding-mode-toggle--active" : ""}`}
            onClick={() => {
              const next = !codingMode;
              // 2026-11-09(BYOK 全功能):coding 不再是付费功能 —— 已登录
              // 即可开启/关闭,无软门;Rust llm_chat 的登录门兜底 raw IPC。
              setCodingMode(next);
              syncChannelCodingMode(next);
              if (next) void refreshCodingWatches();
            }}
            title={t("codingMode")}
            aria-label={t("codingMode")}
            aria-pressed={codingMode}
            data-testid="coding-mode-toggle"
          >
            <CodingIcon size={16} />
            <span className="coding-label">Coding</span>
            <span className="coding-switch-track" aria-hidden="true" />
          </button>
          <button type="button" className="ghost-btn task-panel-toggle"
            data-testid="task-panel-toggle" title={t("taskPanel.title")} aria-label={t("taskPanel.title")}
            aria-pressed={navigation.location.kind === "tool" && navigation.location.page === "tasks"}
            onClick={() => { void navigation.navigate({ kind: "tool", page: "tasks" }); }}>
            <ChecklistIcon size={16} />
          </button>
          <button type="button" className={`ghost-btn pending-decisions-toggle${decisions.length ? " has-pending" : ""}`}
            data-testid="pending-decisions-toggle" title={t("chat:pendingDecisions.title")}
            aria-label={t("chat:pendingDecisions.title")} aria-expanded={pendingOpen}
            onClick={() => { setPendingPaneId(undefined); togglePendingOpen(); }}>
            <WorkspaceIcon name="inbox" />
            {decisions.length > 0 && <span className="pending-count">{decisions.length}</span>}
          </button>
          <button
            className="ghost-btn settings-btn"
            id="open-settings"
            onClick={() => { void openSettings(); }}
            title={t("settings")}
            aria-label={t("settings")}
            data-testid="settings-btn"
          >
            <WorkspaceIcon name="settings" />
          </button>
          <AccountChip onOpenSettings={() => { void openSettings("account"); }} />
        </div>
      </div>
      <div className="app-body" data-app-surface="workspace" tabIndex={-1}
        inert={workspaceHidden || pendingOpen} aria-hidden={workspaceHidden}
        style={{ visibility: workspaceHidden ? "hidden" : "visible" }}>
        <AgentsSidebar docked dockedWidth={208} overlayMode={narrowWindow}
          onManage={() => { void openSettings("agents"); }}
          onOpenPending={(paneId) => { setPendingPaneId(paneId); setPendingOpen(true); }} />
        <div
          className={`pane pane-chat${viewMode === "chat-focused" ? " pane-chat--focused" : ""}${viewMode === "terminal-focused" ? " pane-chat--hidden" : ""}`}
          style={{ width: `${chatWidth}%` }}
        >
          <ChatSessionActions />
          <div className="chat-pane-inner">
            {/* 2026-10-30 review C1:<Chat /> 必须恒在同一个位置。
                条件渲染「不同元素类型」(AgentWorkspace vs Chat)会让 React
                卸载并重建 Chat 子树 —— Composer 的草稿与待发图片都是组件
                本地 state(useState),重建即清零:用户在 Coding 模式切
                viewMode 或开关 Coding 模式时,正在打的字会静默消失。
                待处理入口已收进应用级抽屉,AgentWorkspace 只是稳定父链,
                Chat 的 element identity 保持稳定。
                terminal-focused 也只隐藏外层,不卸载这棵树。 */}
            <AgentWorkspace>
              <Chat revealMessage={revealMessage} />
            </AgentWorkspace>
          </div>
        </div>
        {/* 2026-09-20 Chat rail(用户拍板 A,同日拍板 D 改位置):20px
            收起/展开把手,贴在 Chat 面板右缘(与 splitter 相邻)——
            split / chat-focused 下显示 ‹(收起 Chat = terminal-focused),
            terminal-focused 下显示 ›(展开回 split,此时 Chat 仅隐藏不卸载,
            rail 落在 docked AgentsSidebar 与 terminal 左缘之间)。
            与顶栏三态直达 / ⌘⇧F 走同一 viewMode 状态机,只是给
            terminal-focused 补一个可发现的进出入口(viewMode 本就
            持久化,开合语义与现状一致,不加新字段)。位置与 agents-rail
            贴 AgentsSidebar 同款:把手必须贴着它控制的面板,放最左缘
            会被误读成控制别的区域。 */}
        <button
          type="button"
          className="chat-rail"
          data-testid="chat-rail"
          title={viewMode === "terminal-focused" ? t("chatRail.show") : t("chatRail.hide")}
          aria-label={viewMode === "terminal-focused" ? t("chatRail.show") : t("chatRail.hide")}
          onClick={() =>
            setViewMode(viewMode === "terminal-focused" ? "split" : "terminal-focused")
          }
        >
          <span aria-hidden="true">{viewMode === "terminal-focused" ? "›" : "‹"}</span>
        </button>
        {viewMode === "split" ? (
          <div
            className="splitter"
            onMouseDown={() => {
              draggingRef.current = true;
              document.body.style.cursor = "col-resize";
              document.body.style.userSelect = "none";
            }}
            title={t("dragToResize")}
          />
        ) : (
          <div
            className={`pane-drag-strip pane-drag-strip--${viewMode === "chat-focused" ? "right" : "left"}`}
            onMouseDown={() => {
              setViewMode("split");
              draggingRef.current = true;
              document.body.style.cursor = "col-resize";
              document.body.style.userSelect = "none";
            }}
            data-testid="drag-strip"
          />
        )}
        {/*
          v23 scrollback fix: ALWAYS render the terminal pane, only toggle
          its visibility via the HTML `hidden` attribute (= display:none)
          when viewMode === "chat-focused". The pre-v23 code used React
          conditional rendering (`{viewMode !== "chat-focused" && <…>}`),
          which unmounted TerminalPanelMulti → all <Terminal>s → triggered
          `term.dispose()` inside each Terminal's cleanup effect → wiped
          xterm's scrollback buffer. The PTY session itself stayed alive
          (sessionId preserved in zustand), so the shell kept running but
          the visible output history was gone — the user-reported "shell
          上下文全没了" bug.

          This mirrors the round-76 pattern TerminalPanelMulti itself uses
          for inactive tabs (mount all, hide via `hidden`). xterm happily
          keeps its scrollback buffer live inside `display:none` — verified
          in Chromium 132 + WKWebView 18.x. The HTML hidden attribute also
          hides the TabStrip inside this pane, matching the multi-tab spec
          line 386 "tab strip hidden in chat-focused" intent.

          Regression test: App.layout.test.tsx::"v23: terminal pane stays
          mounted across chat-focused ↔ split round-trip (scrollback
          preservation)" asserts TerminalPanelMulti's mountCount stays at 1
          through the round-trip.
        */}
        <div
          className="pane pane-terminal"
          style={{ width: `${terminalWidth}%` }}
          hidden={viewMode === "chat-focused"}
        >
          {/* v22: tab strip inside terminal pane header */}
          <TabStrip onOverview={() => setOverview(true)} />
          {ready ? <TerminalPanelWrapper /> : <TerminalBooting />}
        </div>
      </div>
      <TabOverview open={overviewOpen} blocked={pendingOpen} onClose={closeOverview}
        onOpenPending={paneId => { setPendingPaneId(paneId); setPendingOpen(true); }} />
      <div inert={pendingOpen}>
        {navigation.location.kind === "settings" && <Settings location={navigation.location}
          onCheckUpdate={() => { void handleMenuAction("check_update"); }} />}
        {navigation.location.kind === "tool" && <ToolsView page={navigation.location.page} />}
      </div>
      <PendingDecisionsDrawer open={pendingOpen} focusPaneId={pendingPaneId}
        onClose={() => setPendingOpen(false)}
        onViewMessage={async (messageId) => {
          if (!await navigation.navigate({ kind: "workspace" })) return;
          setPendingOpen(false);
          if (useStore.getState().viewMode === "terminal-focused") setViewMode("split");
          setOverview(false);
          setRevealMessage({ id: messageId });
        }} />
      {navigation.notice && <div className="navigation-notice" role="status">{navigation.notice}</div>}
      <UpdateDialog
        open={updateOpen}
        onClose={() => setUpdateOpen(false)}
      />
      <ToastContainer />
      {/* Round-90c: confirm modal — mounted once at App root. Subscribes
        * to the confirmDialog singleton and renders itself when there's
        * a pending askConfirm() call. Rendered via Portal so it's not
        * clipped by overflow:hidden on the split panes. */}
      <ConfirmDialog />
      <CodexGitApproval />
      <CodexNativeApproval />
      <UnsavedChangesDialog />
      </div>
      </AppNavigationContext.Provider>
    </LocaleProvider>
  );
}

function TerminalBooting() {
  // 必须在 TerminalBooting 里重新解构 t —— 这是个独立的函数,App 函数作用域
  // 里的 t 不会传过来(round-65 漏修 2026-07-05:React tree 在第一次 render 时
  // 因为 `t is not defined` 直接崩,整个 UI 不 mount)。
  const { t } = useTranslation("common");
  return (
    <div className="terminal-pane">
      <div className="terminal-body terminal-body--booting">
        <span>⏳ {t("startingZsh")}</span>
      </div>
    </div>
  );
}

/**
 * v22 / round-76: render one <Terminal> per persisted tab via
 * `TerminalPanelMulti`.  Inactive tabs are hidden via the HTML `hidden`
 * attribute (= display:none); xterm.js happily maintains its scrollback
 * inside `display:none`, so a tab switch shows the up-to-date buffer
 * instead of a freshly mounted empty pane (pre-round-76 behavior).
 *
 * Single source of truth for "which tab is shown" lives in
 * `useStore((s) => s.terminal)`; we forward that into the panel so React's
 * reconciliation only re-renders on actual tab changes.
 */
function TerminalPanelWrapper() {
  const tabs = useStore((s) => s.terminal.tabs);
  const activeTabId = useStore((s) => s.terminal.activeTabId);
  return <TerminalPanelMulti tabs={tabs} activeTabId={activeTabId} />;
}

export default App;
