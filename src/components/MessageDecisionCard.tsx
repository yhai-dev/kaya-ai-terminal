import { useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type Message } from "../lib/store";
import { isEntitlementError, entitlementFriendlyText } from "../lib/auth";
import { respondGrantRequest } from "../lib/controlGrants";
import { peerDeviceDisplayName } from "../lib/peerDeviceName";
import { peerDeviceLabel, peerDevicesVersion, subscribePeerDevices } from "../lib/peerSync";
import { respondConfigEditRequest } from "../lib/configEditGrants";
import { ConfigOptimizeCard } from "./ConfigOptimizeCard";
import { respondScheduleChange, scheduleChangeSummary, enableResetTarget } from "../lib/scheduleRequests";
import {
  answerInteraction,
  canAnswerInteraction,
  dismissInteraction,
  interactionUnavailableReason,
} from "../lib/interactionNotices";
import { toast } from "../lib/toast";
import { runMessageDecision } from "../lib/pendingDecisions";
import { getRunningAgent, parseRemotePaneId, runningAgentsVersion, subscribeRunningAgents } from "../lib/runningAgents";

export function isDecisionMessage(message: Message): boolean {
  return !!(message.taskDraft || message.grantRequest || message.configEditRequest
    || message.configOptimizeProposal || message.scheduleRequest || message.interactionNotice);
}

export function MessageDecisionCard({ message }: { message: Message }) {
  if (message.taskDraft) return <TaskDraftCard m={message} />;
  if (message.grantRequest) return <GrantCard m={message} />;
  if (message.configEditRequest) return <ConfigEditCard m={message} />;
  if (message.configOptimizeProposal) return <ConfigOptimizeCard m={message} />;
  if (message.scheduleRequest) return <ScheduleChangeCard m={message} />;
  if (message.interactionNotice) return <InteractionCard m={message} />;
  return null;
}

/**
 * 任务提炼确认卡片 —— assistant message 携带 `taskDraft` 时渲染。
 * pending 态列出待确认任务 + 确认/取消按钮;confirmed / cancelled 态
 * 只显示一行摘要(不可再操作)。确认后 addTasks 把标题写进 store.tasks
 * 任务清单,并把本消息的 taskDraft 翻成 confirmed;取消则翻成 cancelled。
 */
function TaskDraftCard({ m }: { m: Message }) {
  const { t } = useTranslation("chat");
  const addTasks = useStore((s) => s.addTasks);
  const updateMessage = useStore((s) => s.updateMessage);
  const draft = m.taskDraft!;

  const confirm = () => {
    void runMessageDecision(m, () => {
      addTasks(draft.tasks.map((d) => d.title));
      updateMessage(m.id, { taskDraft: { tasks: draft.tasks, status: "confirmed" } });
    });
  };
  const cancel = () => {
    void runMessageDecision(m, () => {
      updateMessage(m.id, { taskDraft: { tasks: draft.tasks, status: "cancelled" } });
    });
  };

  if (draft.status !== "pending") {
    return (
      <div className="task-draft-summary" data-testid="task-draft-summary">
        {draft.status === "confirmed"
          ? t("task.confirmed", { count: draft.tasks.length })
          : t("task.cancelled")}
      </div>
    );
  }

  return (
    <div className="task-draft-card" data-testid="task-draft-card">
      <ul className="task-draft-list">
        {draft.tasks.map((d, i) => (
          <li key={i}>{d.title}</li>
        ))}
      </ul>
      <div className="task-draft-actions">
        <button
          className="primary-btn"
          onClick={confirm}
          data-testid="task-draft-confirm"
        >
          {t("task.confirm")}
        </button>
        <button
          className="ghost-btn"
          onClick={cancel}
          data-testid="task-draft-cancel"
        >
          {t("task.cancel")}
        </button>
      </div>
    </div>
  );
}

const PEER_GRANT_ERROR_MAP: Record<string, string> = {
  access_denied: "peer_agent_denied",
  out_of_scope: "peer_agent_denied",
  stale_instance: "peer_agent_stale",
  busy: "peer_agent_busy",
  bad_request: "peer_agent_bad_request",
  internal: "peer_agent_failed",
  peer_agent_offline: "peer_agent_offline",
  peer_agent_cancelled: "peer_agent_cancelled",
  peer_agent_invalid_reply: "peer_agent_invalid_reply",
  peer_agent_waiting_ticket_invalid: "peer_agent_waiting_ticket_invalid",
  peer_agent_unsupported: "peer_agent_unsupported",
  peer_agent_bad_request: "peer_agent_bad_request",
  peer_agent_denied: "peer_agent_denied",
  peer_agent_stale: "peer_agent_stale",
  peer_agent_busy: "peer_agent_busy",
  peer_agent_timeout: "peer_agent_timeout",
  peer_agent_failed: "peer_agent_failed",
};

function formatGrantError(
  error: unknown,
  isRemote: boolean,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const raw = error instanceof Error ? error.message : String(error);
  if (isEntitlementError(error)) {
    return entitlementFriendlyText(raw);
  }
  const normalized = raw.trim();
  const mappedKey = PEER_GRANT_ERROR_MAP[normalized];
  if (mappedKey) {
    return t(`chat:agentAccess.errors.${mappedKey}`);
  }
  if (isRemote) {
    return t("chat:agentAccess.errors.peer_agent_failed");
  }
  return raw;
}

/**
 * 授权请求卡片(C 工作流)—— assistant message 携带 `grantRequest` 时渲染。
 * pending 态出 [允许]/[拒绝],点击走 respondGrantRequest(controlGrants.ts)翻终态;
 * 终态只显示一行摘要。
 *
 * 远程节点授权卡始终展示来源/目标设备名徽标，不提供「今后不再询问」提权选项。
 */
function GrantCard({ m }: { m: Message }) {
  const { t } = useTranslation(["chat", "common"]);
  const gr = m.grantRequest!;
  const [busy, setBusy] = useState(false);
  const origin =
    typeof gr.origin === "object" && gr.origin !== null ? gr.origin : null;
  const remoteDeviceId = origin?.deviceId ?? gr.device_id;
  // 订阅设备缓存:hello 晚到时来源标注从裸 deviceId 自动升级成设备名。
  const liveLabel = useSyncExternalStore(subscribePeerDevices, () =>
    remoteDeviceId ? peerDeviceLabel(remoteDeviceId) : "",
  );
  const resolvedDeviceName = remoteDeviceId
    ? liveLabel && liveLabel !== remoteDeviceId
      ? liveLabel
      : peerDeviceDisplayName(gr.device_name ?? origin?.deviceName ?? "", remoteDeviceId)
    : "";
  const isRemote = !!remoteDeviceId;
  const originLabel = isRemote
    ? t(
        origin?.direction === "local_exec"
          ? "chat:grantRequest.fromDevice"
          : "chat:grantRequest.toDevice",
        { device: resolvedDeviceName },
      )
    : null;

  if (gr.status !== "pending") {
    return (
      <div className="grant-summary" data-testid="grant-summary" data-status={gr.status}>
        {originLabel && (
          <div className="grant-card-origin" data-testid="grant-card-origin">
            {originLabel}
          </div>
        )}
        {t(`chat:grantRequest.${gr.status}`, { agent: gr.agent_id, tab: gr.tab_label })}
      </div>
    );
  }

  const respond = async (allow: boolean) => {
    setBusy(true);
    try {
      await runMessageDecision(m, () => respondGrantRequest(m.id, allow));
    } catch (e) {
      toast.error(formatGrantError(e, isRemote, t));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grant-card" data-testid="grant-card">
      {originLabel && (
        <div className="grant-card-origin" data-testid="grant-card-origin">
          {originLabel}
        </div>
      )}
      <div className="grant-card-text">
        {t("common:controlGrant.message", { agent: gr.agent_id, tab: gr.tab_label })}
      </div>
      {gr.preview && (
        <div className="grant-card-preview" data-testid="grant-card-preview">
          <code>{gr.preview}</code>
        </div>
      )}
      <div className="grant-card-actions">
        <button
          className="primary-btn"
          disabled={busy}
          onClick={() => void respond(true)}
          data-testid="grant-allow"
        >
          {t("chat:grantRequest.allow")}
        </button>
        <button
          className="ghost-btn"
          disabled={busy}
          onClick={() => void respond(false)}
          data-testid="grant-deny"
        >
          {t("chat:grantRequest.deny")}
        </button>
      </div>
    </div>
  );
}

/**
 * agent_config edit 授权卡片(P2-F1)—— assistant message 携带
 * `configEditRequest` 时渲染。与 GrantCard 同范式(同 CSS 类、同
 * pending→终态状态机),但文案指向「哪个 agent 的哪个配置文件将被
 * 修改、合并哪些顶层键」,授权绑定会话(新聊天会重新询问)。
 */
function ConfigEditCard({ m }: { m: Message }) {
  const { t } = useTranslation("chat");
  const cr = m.configEditRequest!;
  const [busy, setBusy] = useState(false);

  if (cr.status !== "pending") {
    return (
      <div className="grant-summary" data-testid="config-edit-summary" data-status={cr.status}>
        {t(`configEditRequest.${cr.status}`, { agent: cr.agent_id, path: cr.path })}
      </div>
    );
  }

  const respond = async (allow: boolean) => {
    setBusy(true);
    try {
      await runMessageDecision(m, () => respondConfigEditRequest(m.id, allow));
    } catch (e) {
      // 同 GrantCard:IPC 失败 toast,卡片留在 pending 让用户重试。
      toast.error(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grant-card" data-testid="config-edit-card">
      <div className="grant-card-text">
        {t("configEditRequest.message", {
          agent: cr.agent_id,
          path: cr.path,
          keys: cr.keys.join(", "),
        })}
      </div>
      <div className="grant-card-actions">
        <button
          className="primary-btn"
          disabled={busy}
          onClick={() => void respond(true)}
          data-testid="config-edit-allow"
        >
          {t("configEditRequest.allow")}
        </button>
        <button
          className="ghost-btn"
          disabled={busy}
          onClick={() => void respond(false)}
          data-testid="config-edit-deny"
        >
          {t("configEditRequest.deny")}
        </button>
      </div>
    </div>
  );
}


/**
 * 定时任务变更授权卡片(v41,2026-09-02 schedule_manage)—— assistant
 * message 携带 `scheduleRequest` 时渲染。与 ConfigEditCard 同范式(同
 * CSS 类、同 pending→终态状态机);结构性差异:批准后 handler 直接调
 * store action(schedules 真相源在前端),无 IPC 回写。
 */
function ScheduleChangeCard({ m }: { m: Message }) {
  const { t } = useTranslation("chat");
  const sr = m.scheduleRequest!;
  const [busy, setBusy] = useState(false);
  // 2026-09-03 review R2 Minor:pending 卡(用户决策点)对「启用跑满任务」
  // 必须显示计数重置提示,与 respond 路径共用 enableResetTarget 同一把尺
  // (读 live store;终态行是事后回显,host 回合已带说明,不加重置提示)。
  const reset =
    sr.status === "pending" && sr.action === "set_enabled" && sr.enabled === true
      ? enableResetTarget(sr.scheduleId)
      : null;
  const summary = reset
    ? t("scheduleRequest.summaryEnableReset", { label: reset.label, max: reset.max })
    : sr.status === "pending"
      ? // pending 卡保持 live 计算(用户可能在挂起期间改任务,R2 哲学)
        scheduleChangeSummary(sr)
      : // 2026-09-07(F-1):终态行优先渲染决策时快照 —— 批准 remove 后任务
        // 已删,live 重算只剩裸 UUID;旧持久化卡片无快照字段,回落 live
        // 重算(同修复前行为)。
        (sr.summarySnapshot ?? scheduleChangeSummary(sr));

  if (sr.status !== "pending") {
    return (
      <div className="grant-summary" data-testid="schedule-change-summary" data-status={sr.status}>
        {t(`scheduleRequest.${sr.status}`, { summary })}
      </div>
    );
  }

  const respond = async (allow: boolean) => {
    setBusy(true);
    try {
      await runMessageDecision(m, () => respondScheduleChange(m.id, allow));
    } catch (e) {
      // 同 GrantCard:失败 toast,卡片留在 pending 让用户重试。
      toast.error(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grant-card" data-testid="schedule-change-card">
      <div className="grant-card-text">
        {t("scheduleRequest.message", { summary })}
      </div>
      <div className="grant-card-actions">
        <button
          className="primary-btn"
          disabled={busy}
          onClick={() => void respond(true)}
          data-testid="schedule-change-allow"
        >
          {t("scheduleRequest.allow")}
        </button>
        <button
          className="ghost-btn"
          disabled={busy}
          onClick={() => void respond(false)}
          data-testid="schedule-change-deny"
        >
          {t("scheduleRequest.deny")}
        </button>
      </div>
    </div>
  );
}

/** 只有身份仍有效的通知才显示应答按钮；远程确认卡始终显示设备名并在不可用时说明原因。 */
function InteractionCard({ m }: { m: Message }) {
  const { t } = useTranslation("chat");
  const notice = m.interactionNotice!;
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  useSyncExternalStore(subscribePeerDevices, peerDevicesVersion);
  const [busy, setBusy] = useState(false);

  const remoteParsed = parseRemotePaneId(notice.tab_id);
  const running = getRunningAgent(notice.tab_id);
  const remoteDeviceId = running?.origin?.deviceId ?? remoteParsed?.deviceId;
  const rawDeviceName =
    running?.origin?.deviceName ??
    notice.deviceName ??
    (remoteDeviceId ? peerDeviceLabel(remoteDeviceId) : "");
  const deviceLabel = remoteDeviceId
    ? peerDeviceDisplayName(rawDeviceName, remoteDeviceId)
    : notice.deviceName?.trim() || "";
  const unavailableReason = interactionUnavailableReason(notice);

  const answer = async (key: string) => {
    setBusy(true);
    try {
      await answerInteraction(m.id, key, notice);
    } finally {
      setBusy(false);
    }
  };

  if (notice.status !== "pending") {
    return (
      <div className="interaction-summary" data-testid="interaction-summary" data-status={notice.status}>
        {deviceLabel && (
          <div className="grant-card-origin" data-testid="interaction-card-origin">
            {t("interactionNotice.deviceBadge", { device: deviceLabel })}
          </div>
        )}
        {t(`interactionNotice.${notice.status}`, {
          agent: notice.agent_id,
          tab: notice.tab_label,
          label: notice.answer_label,
        })}
      </div>
    );
  }

  return (
    <div className="interaction-card" data-testid="interaction-card">
      {deviceLabel && (
        <div className="grant-card-origin" data-testid="interaction-card-origin">
          {t("interactionNotice.deviceBadge", { device: deviceLabel })}
        </div>
      )}
      <div className="interaction-card-text">
        {t("interactionNotice.waiting", { agent: notice.agent_id, tab: notice.tab_label, excerpt: notice.excerpt })}
      </div>
      {unavailableReason && (
        <p className="hint" data-testid="interaction-unavailable-reason">
          {unavailableReason}
        </p>
      )}
      <div className="interaction-card-actions">
        {canAnswerInteraction(notice) && notice.options?.map((option) => (
          <button key={option.key} className="ghost-btn" data-decision-key={option.key}
            disabled={busy} onClick={() => void answer(option.key)}>
            {option.key} {option.label}
          </button>
        ))}
        <button className="ghost-btn" onClick={() => dismissInteraction(m.id)} data-testid="interaction-dismiss">
          {t("interactionNotice.dismiss")}
        </button>
      </div>
    </div>
  );
}
