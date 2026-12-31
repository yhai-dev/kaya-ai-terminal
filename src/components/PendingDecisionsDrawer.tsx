import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { useShallow } from "zustand/react/shallow";
import { answerWaitingDecision, usePendingDecisions } from "../lib/pendingDecisions";
import { agentInteractionUnavailableReason, canAnswerAgentInteraction } from "../lib/agentAccess";
import { isEntitlementError, entitlementFriendlyText } from "../lib/auth";
import { peerDeviceDisplayName } from "../lib/peerDeviceName";
import { peerDevicesVersion, subscribePeerDevices } from "../lib/peerSync";
import { findPaneById, useStore } from "../lib/store";
import type { RunningAgentInfo } from "../lib/runningAgents";
import {
  getGitProjectCacheSnapshot,
  gitProjectCacheVersion,
  requestGitProjectResolve,
  subscribeGitProjectCache,
} from "../lib/gitProjectCache";
import { dirBasename, resolveExplicitProjectName } from "../lib/projectGroups";
import { MessageDecisionCard } from "./MessageDecisionCard";
import "./PendingDecisionsDrawer.css";

const NO_MESSAGES: never[] = [];

function WaitingDecision({ agent }: { agent: RunningAgentInfo }) {
  const { t } = useTranslation("chat");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  // 本机 pane 的 PTY 可能在首帧之后才拿到 session(boot / 重连期间为空串),
  // 也可能被换代换成另一个 session。因此首帧记下当时的会话,点击时再读当前
  // 会话:首帧为空就补绑,已绑定且已变化则按失效提示,不静默丢弃用户的应答。
  const boundSession = useRef<string | undefined>(
    findPaneById(useStore.getState().terminal.tabs, agent.paneId)?.pane.sessionId);
  const answer = async (key: string) => {
    if (!agent.origin) {
      const current = findPaneById(useStore.getState().terminal.tabs, agent.paneId)?.pane.sessionId;
      if (!current || (boundSession.current && boundSession.current !== current)) {
        setError(t("agentAccess.staleInteraction"));
        return;
      }
      boundSession.current ||= current;
    }
    setBusy(true);
    setError("");
    try {
      await answerWaitingDecision(agent, key, boundSession.current);
    } catch (failure) {
      const msg = failure instanceof Error ? failure.message : String(failure);
      setError(isEntitlementError(failure) ? entitlementFriendlyText(msg) : msg);
    } finally {
      setBusy(false);
    }
  };
  const state = useStore.getState();
  const pane = findPaneById(state.terminal.tabs, agent.paneId)?.pane;
  const cwd = agent.origin ? agent.cwd : pane?.cwd;
  const note = agent.origin ? agent.project : pane?.project;
  const projectName = resolveExplicitProjectName(
    agent,
    cwd,
    state.workspaceProjects ?? [],
    getGitProjectCacheSnapshot(),
  );
  const contextText = (() => {
    if (projectName) {
      const detail = note && note !== projectName ? note : cwd ? dirBasename(cwd) : "";
      return detail && detail !== projectName ? `${projectName} · ${detail}` : projectName;
    }
    return agent.project || agent.cwd || pane?.project || pane?.cwd;
  })();
  const deviceBadge = agent.origin
    ? peerDeviceDisplayName(agent.origin.deviceName, agent.origin.deviceId)
    : null;
  const unavailableReason = agentInteractionUnavailableReason(agent);
  return <section className="pending-item" tabIndex={0} data-pending-item data-pending-pane={agent.paneId}
    data-testid={`pending-waiting-${agent.paneId}`}>
    <div className="pending-item-heading">
      <strong>{agent.instanceId}</strong>
      {deviceBadge && <span data-testid={`pending-device-${agent.paneId}`}>{deviceBadge}</span>}
    </div>
    <div className="pending-item-context">{contextText}</div>
    <p>{agent.excerpt}</p>
    <div className="pending-item-actions">
      {canAnswerAgentInteraction(agent) && agent.options.map((option) => (
        <button type="button" className="ghost-btn" key={option.key} disabled={busy}
          data-decision-key={option.key} onClick={() => void answer(option.key)}>
          {option.key} {option.label}
        </button>
      ))}
    </div>
    {unavailableReason && (
      <p className="hint" data-testid={`pending-unavailable-${agent.paneId}`}>{unavailableReason}</p>
    )}
    {error && <p role="alert">{error}</p>}
  </section>;
}

export function PendingDecisionsDrawer({ open, onClose, onViewMessage, focusPaneId }: {
  open: boolean;
  onClose(): void;
  onViewMessage(messageId: string): void;
  focusPaneId?: string;
}) {
  const { t } = useTranslation("chat");
  const decisions = usePendingDecisions();
  useSyncExternalStore(subscribePeerDevices, peerDevicesVersion);
  useSyncExternalStore(subscribeGitProjectCache, gitProjectCacheVersion);
  useStore((s) => s.workspaceProjects);
  // 待决消息通常 0~2 条:先按 id 建集合,零待决时直接短路,避免逐 token
  // 用 decisions.some(...) 全量重扫 messages(O(n×d))。
  const pendingMessageIds = useMemo(() => new Set(decisions.flatMap((decision) =>
    decision.kind === "message" ? [decision.messageId] : [])), [decisions]);
  const messages = useStore(useShallow((state) => pendingMessageIds.size === 0
    ? NO_MESSAGES
    : state.messages.filter((message) => pendingMessageIds.has(message.id))));
  const dialog = useRef<HTMLElement>(null);
  const close = useRef(onClose);
  close.current = onClose;
  // 侧栏收起时打开待处理抽屉，按缓存缺失触发本机 waiting agent 的只读 Git 探测。
  useEffect(() => {
    if (!open) return;
    const tabs = useStore.getState().terminal.tabs;
    const cwds: string[] = [];
    for (const decision of decisions) {
      if (decision.kind !== "waiting" || decision.agent.origin) continue;
      const cwd = findPaneById(tabs, decision.agent.paneId)?.pane.cwd?.trim();
      if (cwd) cwds.push(cwd);
    }
    if (cwds.length > 0) void requestGitProjectResolve(cwds);
  }, [open, decisions]);
  useEffect(() => {
    if (!open) return;
    const previous = document.activeElement as HTMLElement | null;
    const panel = dialog.current;
    const focusItem = focusPaneId ? Array.from(dialog.current?.querySelectorAll<HTMLElement>("[data-pending-pane]") ?? [])
      .find((element) => element.dataset.pendingPane === focusPaneId) : null;
    (focusItem ?? dialog.current)?.focus();
    focusItem?.scrollIntoView?.({ block: "nearest" });
    const keyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (document.querySelector(".confirm-dialog-overlay, .app-main-menu, dialog[open]")) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopImmediatePropagation();
        close.current();
      }
    };
    window.addEventListener("keydown", keyDown, true);
    return () => {
      window.removeEventListener("keydown", keyDown, true);
      // 顶栏导航已取得焦点时，不用旧抽屉的恢复目标覆盖它。
      const active = document.activeElement;
      if ((active === document.body || (active && panel?.contains(active)))
        && previous?.isConnected && !previous.closest("[inert]")) previous.focus();
    };
  }, [open, focusPaneId]);
  if (!open) return null;
  return createPortal(<div className="pending-drawer-overlay" onMouseDown={(event) => {
    if (event.target === event.currentTarget) onClose();
  }}>
    <aside ref={dialog} className="pending-drawer" role="dialog" tabIndex={-1}
      data-navigation-overlay data-testid="pending-decisions-drawer"
      aria-labelledby="pending-drawer-title" onKeyDown={(event) => {
        if (event.nativeEvent.isComposing || event.keyCode === 229
          || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey
          || !/^[1-9]$/.test(event.key)) return;
        const target = event.target as HTMLElement;
        if (target.closest('input, textarea, select, [contenteditable="true"]')) return;
        const item = target.closest("[data-pending-item]");
        const button = item?.querySelector<HTMLButtonElement>(`button[data-decision-key="${event.key}"]:not(:disabled)`);
        if (!button) return;
        event.preventDefault();
        event.stopPropagation();
        button.click();
      }}>
      <header className="pending-drawer-header">
        <h2 id="pending-drawer-title">{t("pendingDecisions.title")} <span>{decisions.length}</span></h2>
        <button type="button" className="icon-btn" aria-label={t("pendingDecisions.close")}
          title={t("pendingDecisions.close")} onClick={onClose}>&times;</button>
      </header>
      <div className="pending-drawer-list">
        {decisions.length === 0 && <p className="hint">{t("pendingDecisions.empty")}</p>}
        {decisions.map((decision) => {
          if (decision.kind === "waiting") return <WaitingDecision key={`waiting:${decision.agent.paneId}:${decision.agent.seq}:${decision.agent.waitingRevision}`}
            agent={decision.agent} />;
          const message = messages.find((candidate) => candidate.id === decision.messageId);
          return message ? <section key={`message:${message.id}`} className="pending-item" tabIndex={0}
            data-pending-item data-pending-pane={decision.paneId} data-testid={`pending-message-${message.id}`}>
            <MessageDecisionCard message={message} />
            <button type="button" className="ghost-btn pending-view-message" data-testid="pending-view-message"
              onClick={() => onViewMessage(message.id)}>{t("pendingDecisions.viewMessage")}</button>
          </section> : null;
        })}
      </div>
    </aside>
  </div>, document.body);
}
