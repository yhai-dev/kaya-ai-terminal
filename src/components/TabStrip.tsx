import { launchInNewTab } from "../lib/agentLaunch";
import { useCallback, useEffect, useReducer, useRef, useState, useSyncExternalStore } from "react";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { useStore, getActivePane, tabEffectiveTitle } from "../lib/store";
import { useTerminalTabs, isLastTab, confirmAndCloseApp } from "../lib/terminalTabs";
import { confirmCloseTab } from "../lib/tabCloseConfirm";
import { agentsList, type AgentInfo } from "../lib/agents";
import { useOverlayOpening } from "../lib/useOverlayOpening";
import { controlGrantRevoke } from "../lib/tauri";
import { toast } from "../lib/toast";
import { askConfirm } from "../lib/confirmDialog";
import {
  hasDeferredResume,
  isGranted,
  removeGrant,
  subscribeGrants,
} from "../lib/controlGrants";
import { isInteractionBadgeSuppressed, isInteractionWaiting, subscribeInteractions } from "../lib/interactionNotices";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import { mainStateForProjection, mainStateIsWaiting } from "../lib/agentMainStatus";
import { usesObservationFeed, localObservationFor, nativeObservationVersion, subscribeNativeObservation } from "../lib/nativeObservationStore";
import { getRunningAgent, runningAgentsVersion, subscribeRunningAgents } from "../lib/runningAgents";
import { appAltModifierPressed } from "../lib/platform";
import { useOptionalAppNavigation } from "./AppNavigation";
import "./TabStrip.css";

interface TabButtonProps {
  tab: ReturnType<typeof useTerminalTabs>["tabs"][number];
  index: number;
  isActive: boolean;
  isDragging: boolean;
  dropPos: "before" | "after" | null;
  onSelect: (id: string) => void;
  onClose: (id: string) => void;
  onTabMouseDown: (e: React.MouseEvent, index: number) => void;
  onDragStart: (e: React.DragEvent, index: number) => void;
  onDragOver: (e: React.DragEvent) => void;
  onDrop: (e: React.DragEvent, toIndex: number) => void;
  onDragEnd: (e: React.DragEvent) => void;
  t: TFunction;
}

function TabButton({
  tab,
  index,
  isActive,
  isDragging,
  dropPos,
  onSelect,
  onClose,
  onTabMouseDown,
  onDragStart,
  onDragOver,
  onDrop,
  onDragEnd,
  t,
}: TabButtonProps) {
  const handleClose = (e: React.MouseEvent) => {
    e.stopPropagation();
    onClose(tab.id);
  };
  // v31 / Task 4: title/状态/前台进程指示全部取 tab 的 active pane
  // (单 pane tab 下即唯一 pane,与改造前 tab 级字段完全等价)。
  const activePane = getActivePane(tab);
  const paneStatus = activePane?.status;
  // v40:有效名 = customTitle?.trim() || active pane 标题 || "shell"
  // (store.tabEffectiveTitle 单一实现;重名预检也用同一份)。
  // 标题从 live store 读(renameTab 写 store 后本组件订阅即时重渲;
  // 单测里 useTerminalTabs 是静态桩,不靠这条订阅重命名后标题不刷新)。
  const liveTab = useStore((s) =>
    s.terminal.tabs.find((x) => x.id === tab.id),
  );
  const paneTitle = tabEffectiveTitle(liveTab ?? tab);
  const paneHasForeground = activePane?.hasForeground ?? false;
  // v40 tab 重命名:双击标题 inline edit,模式照 TaskPanel FolderBlock
  // (input / Enter 提交 / blur 提交 / Escape 取消 / IME 守卫)。
  const [renaming, setRenaming] = useState(false);
  const [renameDraft, setRenameDraft] = useState("");
  // R3-H2(2026-09-02):键盘路径(Enter 提交成功 / Escape 取消)后 input
  // 卸载,焦点无承接者会回落 <body>(pane 关闭当年同款断流)—— 把焦点
  // 还给该 tab active pane 的 terminal overlay。复用 selectTab 的 rAF
  // focus 模式(rAF 时 fresh read activePaneId)+ closePaneCore 的复核
  // 守卫:回调时若用户已把焦点移进别的 input/textarea 则不抢。blur
  // 提交不调它 —— 焦点应落在用户的点击目标上。
  const refocusActivePaneOverlay = () => {
    requestAnimationFrame(() => {
      const active = document.activeElement;
      if (
        active instanceof HTMLInputElement ||
        active instanceof HTMLTextAreaElement
      ) {
        return; // 用户已移焦到别的输入控件,不抢
      }
      const freshTab = useStore
        .getState()
        .terminal.tabs.find((x) => x.id === tab.id);
      const paneId = freshTab?.activePaneId;
      if (!paneId) return;
      document
        .querySelector<HTMLTextAreaElement>(
          `textarea.terminal-overlay[data-pane-id="${CSS.escape(paneId)}"]`,
        )
        ?.focus({ preventScroll: true });
    });
  };
  // R3-H1(2026-09-02):提交分触发源 —— Enter 撞名时焦点仍在 input,
  // 「留在编辑态」成立;blur 撞名时 input 已失焦,留在编辑态会变僵尸
  // (编辑态无焦点,Escape 落进终端,只能鼠标点回)—— toast 照发但
  // 退出编辑态、不落 store。
  const commitRename = (fromBlur: boolean) => {
    const name = renameDraft.trim();
    if (name) {
      // 与其他 tab 的有效名比对(不含自己);重复 → toast 并留在编辑态
      // (blur 触发则退出编辑态,见上方 H1 注释)。
      // R5-K4(2026-09-02):dead tab 显示的是「已断开」占位,其有效名
      // 用户看不见 —— 被一个看不见的名字拒绝改名无从排查,预检跳过。
      const dup = useStore
        .getState()
        .terminal.tabs.some(
          (other) =>
            other.id !== tab.id &&
            getActivePane(other)?.status !== "dead" &&
            tabEffectiveTitle(other) === name,
        );
      if (dup) {
        toast.error(t("tabs.renameDuplicate", { name }));
        if (fromBlur) setRenaming(false);
        return;
      }
    }
    useStore.getState().renameTab(tab.id, name); // 空串 = 清除自定义名
    setRenaming(false);
    if (!fromBlur) refocusActivePaneOverlay();
  };
  const renameInputRef = useRef<HTMLInputElement>(null);
  // 不能用 autoFocus:双击的两下 click 先触发 selectTab,后者的 rAF 会把
  // 焦点 programmatic 抢回 terminal overlay(terminalTabs.ts:2956)。input
  // 挂载即聚焦的话,一帧内就被抢走 → onBlur 误提交。改为挂载后下一帧再
  // 聚焦:本 rAF 排在抢焦 rAF 之后注册,焦点落定后不再被打扰。
  useEffect(() => {
    if (!renaming) return;
    const id = requestAnimationFrame(() => renameInputRef.current?.focus());
    return () => cancelAnimationFrame(id);
  }, [renaming]);
  // P1 (2026-08-16): 授权镜像订阅,授权/撤销时重渲染
  const [, force] = useReducer((x: number) => x + 1, 0);
  useEffect(() => subscribeGrants(() => force()), []);
  // 2026-08-20 tab/pane 失配修复:授权镜像的 key 是 paneId(Rust wire 的
  // tab_id 实为 paneId,v31 起每 pane 独立 PTY),角标按 tab 展示 = 「tab
  // 内任一 pane 已授权」。此前 isGranted(tab.id) 在 split pane / 新 tab
  // (tab.id ≠ paneId)下永远落空,角标不亮。
  const paneIds = Object.keys(tab.panes);
  // 2026-10-23 #129(item 104):入口按「有镜像 **或** 有 deferred 登记」的
  // 并集 —— round-6 把 supersede / agent 重启改成 invalidateGrantMirror 后,
  // 会出现「有 deferred 但镜像已失效」的 pane;只按镜像遍历会让它既不亮
  // 角标也不可撤销,与 removeGrant 宣称的「显式撤销会清 deferred」口径不符。
  const grantPanes = paneIds.filter((pid) => isGranted(pid) || hasDeferredResume(pid));
  const granted = grantPanes.length > 0;
  // 只有 deferred、镜像已失效(Rust 侧授权其实已不在):角标语义要区分 ——
  // 「AI 控制中」是误导,该角标此时只是「取消排队中的自动继续」的入口。
  const grantDeferredOnly = granted && !grantPanes.some((pid) => isGranted(pid));
  // B 工作流 task6 (2026-08-16): 交互等待镜像订阅,同 🤖 的
  // useReducer + useEffect(subscribe) 模式 —— waiting/resolved 时重渲染。
  useEffect(() => subscribeInteractions(() => force()), []);
  // 同授权角标:waiting 镜像 key 也是 paneId,按「tab 内任一 pane 等待」展示。
  useSyncExternalStore(subscribeNativeObservation, nativeObservationVersion);
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  const useObservation = usesObservationFeed();
  const currentPanes = (liveTab ?? tab).panes;
  const activePaneHasRunningAgent = Boolean(
    activePane &&
      activePane.status === "alive" &&
      getRunningAgent(activePane.id),
  );
  const effectiveHasForeground = paneHasForeground || activePaneHasRunningAgent;
  const paneAgyState = (paneId: string) => {
    const pane = currentPanes[paneId];
    if (!pane || pane.status !== "alive" || !pane.sessionId) return undefined;
    const agent = getRunningAgent(paneId);
    if (!agent || !isTerminalOnlyAgent(agent.agentId)) return undefined;
    return agent.agyState;
  };
  const paneObservableState = (paneId: string) => {
    const agent = getRunningAgent(paneId);
    if (!agent || isTerminalOnlyAgent(agent.agentId)) return undefined;
    const observation = localObservationFor(paneId, currentPanes[paneId]?.sessionId, agent.agentId, agent.generation);
    if (observation?.projection) return mainStateForProjection(observation.projection);
    return "unknown";
  };
  const activeAgyState = activePane ? paneAgyState(activePane.id) : undefined;
  const observationState = useObservation && activePane ? paneObservableState(activePane.id) : undefined;
  const waitingPaneId = paneIds.find((pid) => {
    if (paneAgyState(pid) === "waiting" && !isInteractionBadgeSuppressed(pid)) {
      return true;
    }
    if (!useObservation) return isInteractionWaiting(pid);
    const state = paneObservableState(pid);
    if (state === undefined || state === "unknown" || state === "conflict") {
      return isInteractionWaiting(pid);
    }
    return mainStateIsWaiting(state) && !isInteractionBadgeSuppressed(pid);
  });
  const waitingAgyState = waitingPaneId ? paneAgyState(waitingPaneId) : undefined;
  const agyTitleState = activeAgyState ?? (!observationState ? waitingAgyState : undefined);
  const observationTitle = observationState
    ? t(`settings:agents.observation.mainState.${observationState}`)
    : agyTitleState
      ? t(`chat:antigravityState.${agyTitleState}`)
      : undefined;
  const tabTitle = paneStatus === "dead" ? t("tabs.dead") : observationTitle;

  return (
    <div
      role="tab"
      aria-selected={isActive}
      // Round-118 (v1.1.6) a11y: make the tab focusable so keyboard
      // users can Tab to it and use the Alt+Cmd+Arrow reorder chord
      // (see useEffect below). Without tabindex, the div is not in
      // the tab order — WAI-ARIA APG for tabs requires tabindex on
      // the role="tab" element. We use roving tabindex lite: every
      // tab is tabindex=0 (simpler than the strict roving pattern,
      // sufficient for a small fixed-strip).
      tabIndex={0}
      draggable
      // Round-119 follow-up 2: mousedown-based drag fallback
      // for WKWebView (HTML5 dragstart doesn't fire there). The
      // mousedown handler lives on the parent div so it catches
      // mousedown on any child (title span, indicator, close
      // button). Note: the close button's `e.stopPropagation()`
      // is on its `onClick` handler, NOT on mousedown — so the
      // drag state is still initialized when the user mousedown
      // on the close button. Disambiguation between "close" and
      // "drag from close button area" is the 4px threshold in
      // onMove: a plain click (no movement) doesn't enter drag
      // mode, the close button's click handler fires, and
      // `stopPropagation` prevents the tab from being selected.
      // A drag (movement past threshold) does enter drag mode
      // and the drag handler takes over.
      onMouseDown={(e) => onTabMouseDown(e, index)}
      onDragStart={(e) => onDragStart(e, index)}
      onDragOver={onDragOver}
      onDrop={(e) => onDrop(e, index)}
      onDragEnd={onDragEnd}
      onClick={() => onSelect(tab.id)}
      // 键盘激活:role="tab" + tabIndex 让键盘用户能 Tab 到 tab,但
      // div 不会把 Enter/Space 转成 click —— 不补 onKeyDown 的话键盘
      // 用户能聚焦却无法切换(审计 a11y)。关闭按钮是原生 <button>,
      // 自己处理 Enter/Space(触发 click),冒泡上来的 keydown 要排除,
      // 否则在关闭按钮上按 Enter 会先误选中 tab。
      onKeyDown={(e) => {
        if ((e.target as HTMLElement).closest("[data-tab-close], [data-tab-grant]")) return;
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          onSelect(tab.id);
        }
      }}
      className={
        "tab-strip-tab" +
        (isActive ? " tab-strip-tab--active" : "") +
        (paneStatus === "dead" ? " tab-strip-tab--dead" : "")
      }
      title={tabTitle ? `${paneTitle} — ${tabTitle}` : paneTitle}
      data-tab-id={tab.id}
      data-tab-index={index}
      data-observation-state={observationState}
      data-agy-state={activeAgyState}
      data-dragging={isDragging ? "true" : undefined}
      data-drop-pos={dropPos ?? undefined}
    >
      <span className="tab-strip-tab-indicator" aria-hidden="true">
        {paneStatus === "dead"
          ? "✕"
          : effectiveHasForeground
            ? "●"
            : "○"}
      </span>
      {granted && (
        <button
          className="tab-strip-tab-grant"
          title={t(grantDeferredOnly ? "controlGrant.badgeDeferred" : "controlGrant.badge")}
          aria-label={t(grantDeferredOnly ? "controlGrant.badgeDeferred" : "controlGrant.badge")}
          data-tab-grant={tab.id}
          onClick={(e) => {
            e.stopPropagation();
            void (async () => {
              const ok = await askConfirm({
                message: t(
                  grantDeferredOnly
                    ? "controlGrant.revokeConfirmDeferred"
                    : "controlGrant.revokeConfirm",
                ),
                position: "shell-pane-center",
              });
              if (ok) {
                try {
                  // 2026-08-20 tab/pane 失配修复:revoke 的 key 是 paneId ——
                  // 对该 tab 内所有已授权 pane 逐一撤销(单 pane tab 下与
                  // 旧逐 tab 语义等价)。此前按 tab.id 撤销,Rust 侧查无此
                  // tab_id,镜像也清不掉,角标卡死。
                  // 2026-10-23 #129(item 104):遍历「镜像 ∪ deferred」并集。
                  // 只有镜像的 pane 才需要 Rust 侧 revoke;只有 deferred 的
                  // pane(镜像已被 supersede/重启清掉)本地 removeGrant 即可清
                  // 登记,不去调一条必然查无此授权的 revoke。
                  for (const pid of grantPanes) {
                    if (isGranted(pid)) await controlGrantRevoke(pid);
                    removeGrant(pid);
                  }
                } catch (err) {
                  // GrantCard.respond 同范式(MessageItem.tsx):IPC 失败
                  // toast 提示,镜像不动、角标保留,用户可重试;否则
                  // rejection 冒成 unhandled rejection 且角标静默残留。
                  toast.error(String(err));
                }
              }
            })();
          }}
        >
          🤖
        </button>
      )}
      {waitingPaneId && (
        <span
          className="tab-strip-tab-waiting"
          title={t("interactionNotice.badge")}
          data-testid="tab-waiting-badge"
          onClick={(e) => {
            e.stopPropagation();
            useStore.getState().setActiveTabId(tab.id);
            // 2026-08-20 tab/pane 失配修复:光切 tab 看不到 waiting 的
            // pane —— 顺带把 activePane 切到正在等待的那个 pane。
            useStore.getState().setActivePaneId(tab.id, waitingPaneId);
          }}
        />
      )}
      {renaming ? (
        <input
          className="tab-strip-tab-rename-input"
          ref={renameInputRef}
          value={renameDraft}
          // R8 复审裁决(2026-09-02):maxLength 按 UTF-16 code unit 计,与 store
          // normalizeCustomTitle 的 64 code point 口径差异是【有意接受】的 ——
          // input 层按 UTF-16 单元更保守(纯 emoji 名 32 个到顶),且浏览器在
          // 代理对边界整块拦截、不会造出孤代理;store 层 code point 64 仍兜底。
          maxLength={64}
          // 不用 autoFocus —— 见上方 useEffect 注释(selectTab 抢焦)
          // 输入框内的点击/鼠标不触发 tab 选中与拖拽初始化
          onClick={(e) => e.stopPropagation()}
          onMouseDown={(e) => e.stopPropagation()}
          onChange={(e) => setRenameDraft(e.target.value)}
          onBlur={() => commitRename(true)}
          onKeyDown={(e) => {
            // 不进 tab div 的 Enter/Space 选中 handler(TabStrip.tsx:110)
            e.stopPropagation();
            if (e.key === "Enter") {
              // IME 合成中的 Enter(选候选字)不算提交 —— 与 Composer /
              // TaskPanel 一致。
              const ne = e.nativeEvent as KeyboardEvent;
              if (ne.isComposing || ne.keyCode === 229) return;
              commitRename(false);
            }
            if (e.key === "Escape") {
              setRenameDraft("");
              setRenaming(false);
              refocusActivePaneOverlay();
            }
          }}
          data-testid="tab-rename-input"
          aria-label={t("tabs.renameHint")} // R4-J4:a11y(键盘进入重命名完整支持留后续)
        />
      ) : (
        <span
          className="tab-strip-tab-title"
          // R5-K3(2026-09-02):span 的 title 会顶掉外层 div 的
          // title={paneTitle},悬停看不到被截断的全名 —— 拼接两份信息,
          // 全名在前、重命名提示在后。
          title={`${paneTitle}${tabTitle ? ` — ${tabTitle}` : ""} — ${t("tabs.renameHint")}`}
          onDoubleClick={() => {
            setRenaming(true);
            setRenameDraft(tab.customTitle?.trim() ?? "");
          }}
        >
          {paneStatus === "dead" ? t("tabs.dead") : paneTitle}
        </span>
      )}
      <button
        className="tab-strip-tab-close"
        onClick={handleClose}
        title={t("tabs.closeTab")}
        aria-label={t("tabs.closeTab")}
        data-tab-close={tab.id}
      >
        ×
      </button>
    </div>
  );
}

export function TabStrip({ onOverview }: { onOverview?: () => void }) {
  const { t } = useTranslation("common");
  const navigation = useOptionalAppNavigation();
  const { tabs, activeTabId, createTab, closeTab, selectTab, reorderTabs } =
    useTerminalTabs();
  // round-114 (P1-5): subscribe only to shell.cwd (a primitive) instead of
  // the whole shell object. Previously every cwd mirror (`setPaneCwdById`
  // also mirrors active pane's cwd to shell.cwd) re-rendered TabStrip even
  // though TabStrip only reads shell.cwd as a fallback when the active
  // pane has no cwd of its own.
  const shellCwd = useStore((s) => s.shell.cwd);
  const activeTab = tabs.find((t) => t.id === activeTabId);
  // v31 / Task 4: cwd 继承源 = active tab 的 active pane。
  const activeCwd =
    (activeTab ? getActivePane(activeTab)?.cwd : undefined) ??
    shellCwd ??
    "~/.kaya";

  // ─── Round-119 follow-up 2: mouse-based drag (WKWebView fix) ─────
  //
  // The round-118 HTML5 native DnD wire-up (draggable=true +
  // onDragStart/Over/Drop/End) DOES NOT FIRE reliably in
  // WKWebView on macOS — the well-known "Tauri WebView drag
  // doesn't work" issue. The user reported
  // "tab 完全无法拖动" (tabs can't be dragged at all) on
  // v1.1.6. Chromium-based browsers (Playwright tests pass)
  // work fine, but the production Tauri build uses WKWebView
  // where the HTML5 dragstart event never fires.
  //
  // Fix: implement drag using mousedown/mousemove/mouseup on
  // the document. This is the standard cross-browser pattern
  // and works in WKWebView. We keep the HTML5 attrs as a
  // fallback for browsers that DO support it (and for the
  // vitest tests which use synthetic DragEvents), but the
  // actual drag state is driven by the mouse handlers.
  //
  // Windows 移植 Phase 3b 排查(2026-08-24):mouse 路径在
  // WebView2(Chromium)下同样可靠,且是现有测试与真机唯一
  // 走过的路径 —— 保留为全平台主路径,不按平台分叉。
  const dragFromIndex = useRef<number | null>(null);
  const dragStartX = useRef<number | null>(null);
  const dragStartY = useRef<number | null>(null);
  // dragInFlightRef is the synchronous mirror of isDragging. The
  // isDragging state is what drives React re-renders (so the
  // dragged-tab CSS class flips), but the useEffect closure's
  // `isDragging` is the value at attach-time and lags by one
  // render. Without this ref, the FIRST mousemove that crosses
  // DRAG_THRESHOLD_PX is "wasted" — the closure sees the old
  // `isDragging=false` and returns early before calling
  // updateDropPos. The ref is set synchronously so the same
  // mousemove that crosses the threshold also processes the
  // drop indicator (no 1-frame visual lag).
  const dragInFlightRef = useRef(false);
  const [isDragging, setIsDragging] = useState(false);
  const [dropPos, setDropPos] = useState<
    { index: number; before: boolean } | null
  >(null);
  // Round-120 self-review B1 fix: dropPosRef holds the LAST
  // committed drop position (updated only inside updateDropPos).
  // onUp (a document-level event listener whose useCallback
  // deps are [reorderTabs, onMove], not dropPos) reads from this
  // ref instead of the closure-captured `dropPos` (which was
  // always the initial null on the production WKWebView path).
  //
  // Separation of concerns:
  //   - updateDropPos updates BOTH dropPosRef and setDropPos
  //     (locks in a commit position + visual indicator)
  //   - setDropPos(null) calls elsewhere (onMove over source
  //     tab, onMove over non-tab, onUp cleanup) ONLY clear the
  //     React state for visual purposes — they MUST NOT touch
  //     dropPosRef, otherwise the commit position is lost
  //     before mouseup fires.
  const dropPosRef = useRef<{ index: number; before: boolean } | null>(null);
  const justDraggedAt = useRef<number>(0);
  const DRAG_THRESHOLD_PX = 4;

  const handleNewTab = useCallback(() => {
    void createTab({ cwd: activeCwd });
  }, [createTab, activeCwd]);

  // ─── Agent Hub M1 (Task 6): split-button agent quick-launch ──────
  // The `+` button is split: left half creates a plain shell tab,
  // right half (▾) opens a menu of installed agents; picking one
  // queues an explicit launch on a new pane using the current catalog
  // command.
  // 2026-11-21 #243:boolean 快照分不出 A/B 打开实例(迟到 location
  // effect 会误关重开的新菜单),改用单调打开实例 hook;直接关闭入口
  // (Escape / 菜单外点击 / launchAgent)仍无条件,setOpening 见 hook 注释。
  const {
    opening: agentMenuOpening,
    setOpening: setAgentMenuOpen,
    toggleOpening: toggleAgentMenu,
    dismissOpening: dismissAgentMenuOpening,
  } = useOverlayOpening();
  const agentMenuOpen = agentMenuOpening !== null;
  const [installedAgents, setInstalledAgents] = useState<AgentInfo[]>([]);
  const [agentsLoading, setAgentsLoading] = useState(false);
  const probeGeneration = useRef(0);
  const consumedReturn = useRef(navigation?.returnOrigin);

  useEffect(() => {
    const generation = ++probeGeneration.current;
    if (!agentMenuOpen) return;
    setInstalledAgents([]);
    setAgentsLoading(true);
    void agentsList().then((r) => {
      if (probeGeneration.current === generation) setInstalledAgents(r.agents);
    }).catch(() => {
      if (probeGeneration.current === generation) setInstalledAgents([]);
    }).finally(() => {
      if (probeGeneration.current === generation) setAgentsLoading(false);
    });
    return () => { probeGeneration.current += 1; };
  }, [agentMenuOpen]);
  // #243:离开 workspace 时只关闭「调度该 effect 的那一帧」拥有的打开
  // 实例 —— 迟到 effect 落地前用户可能已手动关 A 重开 B,实例号换代时
  // dismiss 自然 no-op。reopenLaunch 消费逻辑保持原样(不受 guard 影响)。
  useEffect(() => {
    if (navigation && navigation.location.kind !== "workspace") {
      if (agentMenuOpening !== null) dismissAgentMenuOpening(agentMenuOpening);
      return;
    }
    const origin = navigation?.returnOrigin;
    if (origin && consumedReturn.current !== origin) {
      consumedReturn.current = origin;
      if (origin.reopenLaunch) setAgentMenuOpen(true);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [navigation?.location, navigation?.returnOrigin]);

  // 点击菜单外关闭
  useEffect(() => {
    if (!agentMenuOpen) return;
    const onDown = () => setAgentMenuOpen(false);
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      setAgentMenuOpen(false);
      document.getElementById("tab-strip-launch-menu")?.focus();
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [agentMenuOpen]);

  const launchAgent = useCallback(
    (agent: AgentInfo) => {
      if (!agent.installed) {
        void navigation?.navigate({ kind: "settings", page: "agents", agentId: agent.id }, {
          location: { kind: "workspace" }, focusId: "tab-strip-launch-menu", reopenLaunch: true,
        });
        return;
      }
      void launchInNewTab(agent.id, createTab, activeCwd).then((result) => {
        if (result.state === "unavailable") {
          toast.warning(t(`launch.${result.reason}`));
        }
      });
      setAgentMenuOpen(false);
    },
    [createTab, activeCwd, navigation, t],
  );

  // HTML5 dragstart kept as a fallback for browsers that
  // support it (vitest, Chromium). WKWebView never fires this
  // in our setup, but having it lets the vitest drag tests
  // (which dispatch synthetic DragEvents) continue to work.
  const handleDragStart = useCallback((e: React.DragEvent, index: number) => {
    if (dragFromIndex.current === null) {
      dragFromIndex.current = index;
      setIsDragging(true);
    }
    e.dataTransfer.effectAllowed = "move";
  }, []);

  // Compute drop position from a (clientX, tabIndex) pair.
  // Used by both the HTML5 dragover handler (when browsers
  // support HTML5 drag) and the mouse-based drag handler
  // (WKWebView fallback). before=true means the indicator
  // renders on the LEFT side of this tab (drop here inserts
  // before the tab).
  const updateDropPos = useCallback(
    (clientX: number, index: number) => {
      const targetEl = document.querySelector(
        `div[role="tab"][data-tab-index="${index}"]`,
      ) as HTMLElement | null;
      if (!targetEl) return;
      const rect = targetEl.getBoundingClientRect();
      const before = clientX < rect.left + rect.width / 2;
      // Round-120 (v1.1.6 follow-up) — sticky drop indicator.
      // When dragging forward (from < toIndex, established via
      // dragFromIndex.current), show the "after" indicator as
      // soon as the mouse crosses tab[toIndex]'s LEFT edge —
      // matches iTerm2 / VSCode / Chrome tab UX where the drop
      // position commits to "right of target" once the mouse
      // enters the target going forward. Without this, the user
      // sees the line on the LEFT edge of tab[toIndex] but
      // commits to "drop before tab[toIndex]" which equals
      // "put it back where it came from" — silent no-op.
      // Backward drags (from > toIndex) keep the original
      // half-tab split so users can still drop on either side.
      const from = dragFromIndex.current;
      const effectiveBefore =
        from !== null && from < index ? false : before;
      // Round-120 B1 fix: also write to dropPosRef so onUp
      // (whose deps don't include dropPos) reads the latest
      // commit position from the ref instead of the stale
      // closure-captured React state.
      const newPos = { index, before: effectiveBefore };
      dropPosRef.current = newPos;
      setDropPos(newPos);
    },
    [],
  );

  // HTML5 dragover — Chromium/Firefox fallback (works in
  // vitest, doesn't fire in WKWebView).
  const handleDragOver = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      e.dataTransfer.dropEffect = "move";
      if (dragFromIndex.current === null) return;
      const target = e.currentTarget as HTMLElement;
      const index = Number(target.dataset.tabIndex);
      updateDropPos(e.clientX, index);
    },
    [updateDropPos],
  );

  // Mouse-based drag — attached IMMEDIATELY on mousedown
  // (not gated by isDragging state) so the threshold check
  // can fire the very first mousemove. Round-119 review
  // finding: the previous useEffect-gated approach was a
  // chicken-and-egg — onMove only attached when isDragging
  // was true, but onMove was the thing that flipped
  // isDragging to true. The drag never entered. The fix:
  // attach on mousedown, threshold check on every mousemove,
  // only do drag work after threshold is crossed.
  //
  // WKWebView-compatible: WKWebView fires mousedown /
  // mousemove / mouseup reliably; only the HTML5 dragstart
  // is broken.
  const onMove = useCallback(
    (e: MouseEvent) => {
      // Initial threshold: enter drag mode once the mouse has
      // moved past DRAG_THRESHOLD_PX from mousedown. This
      // disambiguates click vs drag — a small motion during a
      // click shouldn't trigger reorder (round-118 fix #2).
      if (
        dragStartX.current !== null &&
        dragStartY.current !== null &&
        !dragInFlightRef.current
      ) {
        const dx = e.clientX - dragStartX.current;
        const dy = e.clientY - dragStartY.current;
        if (Math.hypot(dx, dy) >= DRAG_THRESHOLD_PX) {
          // Synchronous ref update so the SAME mousemove that
          // crosses the threshold continues the drag work
          // (no 1-frame visual lag). The state update is for
          // the React re-render that flips the dragged-tab
          // CSS class.
          dragInFlightRef.current = true;
          setIsDragging(true);
        }
      }
      if (!dragInFlightRef.current) return;
      // Find which tab the mouse is currently over.
      const el = document.elementFromPoint(e.clientX, e.clientY);
      if (!el) return;
      const tab = el.closest('[role="tab"][data-tab-index]') as HTMLElement | null;
      if (!tab) {
        setDropPos(null);
        return;
      }
      const index = Number(tab.dataset.tabIndex);
      if (dragFromIndex.current === null || index === dragFromIndex.current) {
        // Over the source tab itself — clear the indicator.
        setDropPos(null);
        return;
      }
      updateDropPos(e.clientX, index);
    },
    [updateDropPos],
  );

  const onUp = useCallback(
    (e: MouseEvent) => {
      // Reorder if we're in drag mode AND over a different tab.
      const from = dragFromIndex.current;
      // Round-119 review (follow-up 3, REVISED AGAIN): trust
      // the drag. The earlier "skip if over close button"
      // logic was too aggressive — elementFromPoint returns
      // the topmost element, which is the close button
      // (BUTTON) even when the mouse is in the title area
      // (because the close button is layered above). This
      // caused the common UX bug: user drops near the right
      // edge of a tab and nothing happens.
      //
      // The new approach: trust the drag. If a drag was
      // in progress (dragInFlightRef.current), do the
      // reorder. The close button's onClick will NOT fire
      // in this case because mousedown and mouseup are on
      // different elements (the source tab vs. the close
      // button), so the click event fires on the common
      // ancestor (the tab strip), not on the close button.
      // This means a drag that ends on the close button's
      // area triggers a reorder (the user's actual intent)
      // without also closing the tab.
      if (dragInFlightRef.current && from !== null) {
        const el = document.elementFromPoint(e.clientX, e.clientY);
        if (el) {
          const tab = el.closest(
            '[role="tab"][data-tab-index]',
          ) as HTMLElement | null;
          if (tab) {
            const toIndex = Number(tab.dataset.tabIndex);
            const tabRect = tab.getBoundingClientRect();
            // Recompute before from the mouse position rather
            // than reading the React state (avoids stale-closure
            // issues if the user moved fast).
            const before = e.clientX < tabRect.left + tabRect.width / 2;
            const targetIndex =
              from < toIndex
                ? toIndex
                : before
                  ? toIndex
                  : toIndex + 1;
            if (from !== targetIndex) {
              reorderTabs(from, targetIndex);
            }
          } else {
            // Mouseup over a non-tab element (e.g. the gap
            // between tabs, or the + button). Use the live
            // dropPosRef (mirrored from React state) to decide
            // the target index.
            //
            // Round-120 self-review B1 fix: read from dropPosRef
            // (a ref updated synchronously alongside setDropPos),
            // NOT the closure-captured `dropPos` which was always
            // the initial null on the production WKWebView path
            // (the onUp useCallback deps don't include dropPos).
            // Without this fix, mouse-based drop onto the +
            // button / gap was dead code — handleDrop /
            // handleNewTabDragOver hit the HTML5 path in vitest,
            // but real macOS Tauri uses the mouse path exclusively.
            // (Windows 移植 Phase 3b:WebView2 下同样只走 mouse
            // 路径,本注释的 WKWebView 结论全平台适用。)
            //
            // The forward-drag sticky semantics from updateDropPos
            // carry through: dropPosRef.before is already false for
            // forward drags (set inside updateDropPos), so the
            // + 1 below correctly inserts after the target tab.
            const liveDropPos = dropPosRef.current;
            if (liveDropPos) {
              const targetIndex = liveDropPos.before
                ? liveDropPos.index
                : liveDropPos.index + 1;
              if (targetIndex !== from) {
                reorderTabs(from, targetIndex);
              }
            }
          }
        }
      }
      // Clean up drag state.
      dragFromIndex.current = null;
      dragStartX.current = null;
      dragStartY.current = null;
      // Round-119 review (follow-up 4): only set justDraggedAt
      // when an actual drag happened (dragInFlightRef was
      // true). A plain click on a tab must NOT set
      // justDraggedAt — that would suppress the user's next
      // click within 100ms (e.g., rapid click tab A then
      // tab B). Drag mode is the only case that needs the
      // click-suppression guard (round-118 fix #2).
      const wasDragging = dragInFlightRef.current;
      dragInFlightRef.current = false;
      setIsDragging(false);
      setDropPos(null);
      if (wasDragging) {
        // Suppress the trailing click for 100ms so a small drag
        // motion doesn't accidentally both reorder AND switch
        // the active tab.
        justDraggedAt.current = Date.now();
      }
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
      // Round-119 review: reset the "listeners attached"
      // guard so the next mousedown can attach them again.
      dragListenersAttached.current = false;
    },
    [reorderTabs, onMove],
  );

  // Attach the mousemove/mouseup listeners on mousedown,
  // not via useEffect+isDragging (chicken-and-egg). The
  // listeners check dragInFlightRef and only do drag work
  // after the threshold is crossed.
  //
  // Round-119 review (Tauri integration, IMPORTANT):
  // guard against double-mousedown — if the user mousedowns
  // on Tab A, then mousedowns on Tab B WITHOUT releasing
  // first (e.g., trackpad interprets as a second click),
  // both calls to attachDragListeners run, adding TWO
  // sets of document listeners. When the eventual mouseup
  // fires, BOTH onUp handlers run, each cleaning up
  // their own listeners. The double-cleanup is harmless
  // (removeEventListener is idempotent for the same fn
  // reference), but the duplicate mousemove handlers
  // both fire during the drag, doing redundant work. Worse:
  // the second mousedown RESETS dragInFlightRef.current =
  // false and dragFromIndex.current = B, so a drag that
  // was in progress on Tab A would be silently dropped.
  // The fix: a single ref-level guard ensures listeners
  // are attached at most once per drag cycle.
  const dragListenersAttached = useRef(false);
  const attachDragListeners = useCallback(() => {
    if (dragListenersAttached.current) return;
    dragListenersAttached.current = true;
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
  }, [onMove, onUp]);

  // mousedown on a tab starts a potential drag. We don't
  // immediately enter drag mode — wait until the mouse moves
  // past DRAG_THRESHOLD_PX to disambiguate click vs drag
  // (round-118 fix #2: a small mouse motion during a click
  // shouldn't trigger reorder).
  const handleTabMouseDown = useCallback(
    (e: React.MouseEvent, index: number) => {
      // Only left-button starts a drag. Right-click opens the
      // context menu (browser default), middle-click is reserved
      // for future use.
      if (e.button !== 0) return;
      // Round-119 self-review: if the mousedown originated
      // on the close button (the × inside the tab), DON'T
      // initialize a drag. The user intended to close the tab;
      // any subsequent mouse movement past the 4px threshold
      // (which can happen on a shaky hand or a slow click) would
      // otherwise enter drag mode and the close-button click
      // event would be suppressed (mousedown and mouseup are
      // on different elements), so the user gets a reorder
      // instead of a close. The fix: don't initialize the
      // drag state when the mousedown target is a close button.
      // The close button's onClick handles the close normally.
      if ((e.target as HTMLElement).closest('[data-tab-close], [data-tab-grant]')) {
        return;
      }
      // Round-119 review (round 3): if a drag is already in
      // progress (listeners are attached and dragInFlightRef
      // is true), this is a "second mousedown without
      // releasing" — the user is doing something like a
      // trackpad double-click interpretation. Without this
      // guard, the second mousedown would RESET the drag
      // state (dragFromIndex, dragStartX/Y, dragInFlightRef),
      // silently dropping the in-progress drag. Early-return
      // to preserve the original drag's state. (The
      // attachDragListeners guard prevents duplicate
      // document listeners, but the drag state itself is
      // also overwritten here — both fixes are needed.)
      if (dragListenersAttached.current) {
        return;
      }
      dragFromIndex.current = index;
      dragStartX.current = e.clientX;
      dragStartY.current = e.clientY;
      dragInFlightRef.current = false;
      setIsDragging(false);
      // Attach document-level mousemove/mouseup listeners
      // immediately so the threshold-crossing mousemove is
      // caught. The listeners self-detach in onUp (or on
      // TabStrip unmount via the cleanup useEffect below).
      attachDragListeners();
    },
    [attachDragListeners],
  );

  // Belt-and-suspenders: also clean up listeners if the
  // component unmounts mid-drag. In practice onUp fires
  // before unmount (the user releases the mouse before
  // closing the window), but this prevents a leak if the
  // tab is destroyed by some other path.
  useEffect(() => {
    return () => {
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
    };
  }, [onMove, onUp]);

  // HTML5 drop — Chromium/Firefox fallback. WKWebView
  // doesn't fire this in our setup; the mouse-based flow
  // in the useEffect above handles it. We keep this for
  // vitest (synthetic DragEvents) + any non-WKWebView host.
  const handleDrop = useCallback(
    (e: React.DragEvent, toIndex: number) => {
      e.preventDefault();
      const from = dragFromIndex.current;
      if (from === null) return;
      // Translate visual dropPos into the actual reorderTabs target.
      // Round-120 (v1.1.6 follow-up) — sticky forward logic
      // matches updateDropPos + onUp: forward drags (from < toIndex)
      // commit to "after toIndex" regardless of dropPos.before. This
      // keeps the HTML5 drag fallback consistent with the
      // mouse-based path.
      const before = dropPos?.before ?? true;
      const targetIndex =
        from < toIndex
          ? toIndex
          : before
            ? toIndex
            : toIndex + 1;
      if (from !== targetIndex) {
        reorderTabs(from, targetIndex);
      }
      dragFromIndex.current = null;
      setIsDragging(false);
      setDropPos(null);
    },
    [reorderTabs, dropPos],
  );

  // HTML5 dragend fallback. WKWebView doesn't fire this; the
  // mouse-based flow in the useEffect above handles dragend
  // via the mouseup listener.
  const handleDragEnd = useCallback((_e: React.DragEvent) => {
    dragFromIndex.current = null;
    setIsDragging(false);
    setDropPos(null);
    justDraggedAt.current = Date.now();
  }, []);

  // Round-118 fix #3: drop on the `+` button = insert at the end.
  // Without this, dragging a tab past the last tab and onto the +
  // button is a no-op because the button has no onDrop handler.
  // Round-118 review fix: also call setDropPos so the visual
  // indicator on the `+` button (`.tab-strip-new[data-drop-pos="before"]::before`
  // in TabStrip.css) is reachable. Without this setDropPos call,
  // the data-drop-pos attr stays undefined on the `+` button and
  // the indicator CSS rule is dead code. We treat the `+` button
  // as dropPos index `tabs.length` so the JSX guard at line ~330
  // can match (it would otherwise be unreachable because dropPos
  // is only ever set by tab handlers reading
  // `target.dataset.tabIndex`).
  const handleNewTabDragOver = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      e.dataTransfer.dropEffect = "move";
      if (dragFromIndex.current === null) return;
      // Round-120 B1 fix: mirror to dropPosRef so mouse-based
      // drag onto the + button uses the same data source as
      // the HTML5 path. Without this, dropPosRef.current stays
      // null even though React state has the + button position.
      const newPos = { index: tabs.length, before: true };
      dropPosRef.current = newPos;
      setDropPos(newPos);
    },
    [tabs.length],
  );
  // Round-118 review fix: when the drag leaves the `+` button
  // (e.g. user moves back over a tab), reset dropPos so the
  // + button's indicator doesn't linger. Tab handlers don't need
  // a parallel `handleDragLeave` because the next `handleDragOver`
  // (mouseover a tab) overwrites dropPos to the tab's index.
  const handleNewTabDragLeave = useCallback((e: React.DragEvent) => {
    e.preventDefault();
    setDropPos((prev) => (prev?.index === tabs.length ? null : prev));
  }, [tabs.length]);
  const handleNewTabDrop = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      const from = dragFromIndex.current;
      if (from === null) return;
      // The + button lives after the last tab. If from < tabs.length-1
      // we move it to the end. If from === tabs.length-1 the
      // reorderTabs is a no-op (same index), so just clear state.
      const target = tabs.length - 1;
      if (from !== target) {
        reorderTabs(from, target);
      }
      dragFromIndex.current = null;
      setIsDragging(false);
      setDropPos(null);
    },
    [reorderTabs, tabs.length],
  );

  // handleSelect is wrapped to swallow the click that follows a small
  // drag motion (100ms window after dragend).
  const handleSelect = useCallback(
    (id: string) => {
      if (Date.now() - justDraggedAt.current < 100) return;
      selectTab(id);
    },
    [selectTab],
  );

  // Round-118 a11y: Alt+Cmd+← / Alt+Cmd+→ reorder the active tab
  // with its prev/next neighbor. macOS Finder / Mail / Notes use the
  // same chord ("Move to previous/next" semantics). Windows 移植
  // Phase 3a:Windows 侧 chord 是 Ctrl+Alt+←/→(判定走
  // platform.ts::appAltModifierPressed,macOS 上 ≡ alt+meta,与现状一致)。
  // Only active when
  // focus is inside the tab strip — global hotkey interception would
  // clash with the rest of the app's ⌘/Alt handling. The reorderTabs
  // store action is the same one the drag-drop path uses, so the
  // invariant (activeTabId unchanged after reorder) holds for both.
  //
  // 审查修复 Task 5(性能):handler 内 useStore.getState() fresh-read
  // tabs/activeTabId,deps 收敛为 [] —— 之前 deps 含 tabs,每次 tabs
  // 引用变化(OSC title / cwd 更新)都重挂 window keydown listener。
  // reorderTabs 是 useTerminalTabs 里 useCallback(..., []) 的稳定引用,
  // 不需要进 deps。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!appAltModifierPressed(e)) return;
      // Guard: keydown can come from non-Element targets (document,
      // window) where `closest` doesn't exist. Only proceed if the
      // target is an Element inside the tablist.
      const target = e.target;
      if (!target || typeof (target as Element).closest !== "function") {
        return;
      }
      if (!(target as Element).closest('[role="tablist"]')) {
        return;
      }
      const { tabs, activeTabId } = useStore.getState().terminal;
      const idx = tabs.findIndex((t) => t.id === activeTabId);
      if (idx === -1) return;
      if (e.key === "ArrowLeft" && idx > 0) {
        e.preventDefault();
        reorderTabs(idx, idx - 1);
      } else if (e.key === "ArrowRight" && idx < tabs.length - 1) {
        e.preventDefault();
        reorderTabs(idx, idx + 1);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const handleClose = useCallback(
    (id: string) => {
      const tab = tabs.find((t) => t.id === id);
      if (!tab) return;
      // v33 (2026-08-18): 最后一个 tab 的 × = 关 app(iTerm2 语义:最后
      // 一个 tab 就是窗口)。confirm 措辞是 app 级("退出 kaya"),
      // confirmAndCloseApp 内部 drain + requestAppClose;tab 保留在
      // store,下次启动 restore(同红 X 语义)。UI 关闭入口(⌘W / × /
      // EOF hook)不再有零 tab 僵尸窗口的路径;EOF boot-race fallback
      // (hook 未注册)由 router 内的守卫翻 dead 兜底,同样不删成零 tab。
      if (isLastTab(id)) {
        void confirmAndCloseApp();
        return;
      }
      // Round-90: always confirm — protect against accidental clicks.
      // Wording depends on whether a foreground process is running.
      // confirmCloseTab is async (plugin-dialog ask); fire-and-forget
      // the promise — closeTab itself is async so the void is benign.
      void confirmCloseTab(tab).then((ok) => {
        if (ok) void closeTab(id);
      });
    },
    [tabs, closeTab],
  );

  if (tabs.length === 0) {
    return (
      <div className="tab-strip tab-strip--empty">
        <button
          className="tab-strip-new"
          onClick={handleNewTab}
          title={t("tabs.newTab")}
          data-testid="tab-strip-new-empty"
        >
          + {t("tabs.newTab")}
        </button>
      </div>
    );
  }

  return (
    <div className="tab-strip" role="tablist" aria-label={t("tabs.listLabel")}>
      {tabs.map((tab, i) => (
        <TabButton
          key={tab.id}
          tab={tab}
          index={i}
          isActive={tab.id === activeTabId}
          isDragging={isDragging && dragFromIndex.current === i}
          dropPos={
            isDragging && dropPos?.index === i
              ? dropPos.before
                ? "before"
                : "after"
              : null
          }
          onSelect={handleSelect}
          onClose={handleClose}
          onTabMouseDown={handleTabMouseDown}
          onDragStart={handleDragStart}
          onDragOver={handleDragOver}
          onDrop={handleDrop}
          onDragEnd={handleDragEnd}
          t={t}
        />
      ))}
      <div
        className="tab-strip-new-group"
        // 菜单内点击不应触发上面的全局 mousedown 关闭
        onMouseDown={(e) => e.stopPropagation()}
      >
        <button
          className="tab-strip-new"
          onClick={handleNewTab}
          onDragOver={handleNewTabDragOver}
          onDragLeave={handleNewTabDragLeave}
          onDrop={handleNewTabDrop}
          title={t("tabs.newTab")}
          data-testid="tab-strip-new"
          data-drop-pos={
            isDragging && dropPos?.index === tabs.length
              ? "before"
              : undefined
          }
        >
          +
        </button>
        <button
          className="tab-strip-new-menu"
          id="tab-strip-launch-menu"
          data-testid="tab-strip-new-menu"
          aria-expanded={agentMenuOpen}
          aria-haspopup="menu"
          aria-label={t("terminal:newTabMenu")}
          title={t("terminal:newTabMenu")}
          onClick={toggleAgentMenu}
        >
          ▾
        </button>
        {onOverview && <button className="tab-strip-new-menu" data-testid="tab-strip-overview"
          aria-label={t("terminal:overview.title")} title={t("terminal:overview.title")}
          onClick={() => { setAgentMenuOpen(false); onOverview(); }}>
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" aria-hidden="true">
            <path d="M1.5 1.5h5v5h-5zM9.5 1.5h5v5h-5zM1.5 9.5h5v5h-5zM9.5 9.5h5v5h-5z" />
          </svg>
        </button>}
        {agentMenuOpen && (
          <div className="tab-strip-agent-menu" role="menu">
            {agentsLoading ? <div className="tab-strip-agent-menu-empty" role="status">{t("settings:agents.loading")}</div> :
            installedAgents.length > 0 ? (
              installedAgents.map((a) => (
                <button
                  key={a.id}
                  role="menuitem"
                  data-testid={`tab-strip-launch-${a.id}`}
                  onClick={() => launchAgent(a)}
                >
                  {a.display_name}
                  {!a.installed && <span className="hint"> · {t("settings:agents.notInstalled")}</span>}
                </button>
              ))
            ) : (
              <div
                className="tab-strip-agent-menu-empty"
                data-testid="tab-strip-agent-menu-empty"
              >
                {t("terminal:agentMenuEmpty")}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
