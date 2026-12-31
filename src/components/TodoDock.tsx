// Chat To Do List 区(2026-09-21 跨 Agent ToDoList 重设计,spec §7;
// 2026-09-22 行样式重构 —— 状态字形 + 悬浮操作栏,纯视觉,行为零变化;
// 2026-10-10 感知底座 Task 7,spec §3.1/§5):composer 上方的跨 Agent
// 待派发专区。数据源只认 store.todoList(AgentTodo 四态
// pending/running/failed/done),绝不出现 tasks 记录条目。todoDockOpen
// 缺省 false —— 默认收起:收起态单行 summary bar(计数为 0 的段省略,
// failed/done 非零也显示),点击展开;展开态头部(标题 + 计数 +
// 「汇总进展」按钮 + 收起钮)+ 活跃条目行(行首状态字形 ○/▶/✕/✓ +
// 标题 + 目标 label,操作收进 hover/focus-within 才显示的悬浮操作栏,照
// .task-panel-item-actions 先例;running 行左缘 accent 竖条 + 感知不明
// 徽标)。行操作:pending「派发 ▶」(dispatchableNow 前置禁用,点击
// void dispatchAgentTodoNow)/ failed per-cause 主行动作(spec §5:
// agent_failed/env_blocked → 重试;sensing_failed → 重新观察 +
// 标记完成;target_gone → 重派 + 标记完成)/ 全态「删除 ✕」
// (removeAgentTodo)。done 折叠区(默认收起)展示 verdictSummary/
// evidence,附「清空已完成」。无输入框 / 筛选 / 编辑 / 归档。
// 2026-10-16(跨机协同 Task 12):远程条目(target.deviceId)带设备标签;
// 链路断连(remoteLink down)时行操作收敛为「标记失败」+「删除」。
// 渲染隔离照 Chat.tsx 惯例:每行 narrow selector,不整列订阅。

import { useEffect, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type AgentTodo } from "../lib/store";
import {
  dispatchAgentTodoNow,
  fireProgressReport,
  queueSensingVersion,
  reobserveAgentTodo,
  sensingStuckCount,
  subscribeQueueSensing,
} from "../lib/handoffDispatch";
import { dispatchableNow, remoteDispatchBlockReason } from "../lib/handoffQueueCore";
import { peerDeviceDisplayName } from "../lib/peerDeviceName";
import { formatMonthDayTime } from "../lib/text";
import {
  getRunningAgent,
  listRunningAgents,
  subscribeRunningAgents,
  runningAgentsVersion,
  type RunningAgentInfo,
} from "../lib/runningAgents";
// 2026-10-16(Task 9):远程条目的「派发」前置判定查设备清单(online ∧
// hello 清单),设备表变化时行跟着刷新(订阅器范式,同 runningAgents)。
import { listPeerDevices, subscribePeerDevices } from "../lib/peerSync";
import type { PeerInfo } from "../lib/peer";
import { CoordinationWorkDock } from "./CoordinationWorkDock";
import { coordinationSchedulingAuthority, subscribeCoordinationAuthority, type SchedulingAuthoritySnapshot } from "../lib/coordination";

/** 目标 label:有 paneId 且实例仍在跑时用实例 ID(Kimi Code #1 形态),
 *  否则回落 agentId(实例已退出 / 未指定 pane)。 */
function targetLabel(todo: AgentTodo): string {
  const paneId = todo.target.paneId;
  if (paneId) {
    const inst = getRunningAgent(paneId);
    if (inst) return inst.instanceId;
  }
  return todo.target.agentId;
}

// 行首状态字形:pending ○(muted)/ running ▶(accent)/ failed ✕(red)。
// icons.tsx 无对应图标,用文字字形,与 TaskPanel 的 ▶/⏸ 先例一致。
// done ✓(2026-10-10 四态)。
const STATE_GLYPH: Record<AgentTodo["state"], string> = {
  pending: "○",
  running: "▶",
  failed: "✕",
  done: "✓",
};

function AgentTodoRow({ todo, agents, peerDevices }: { todo: AgentTodo; agents: RunningAgentInfo[]; peerDevices: PeerInfo[] }) {
  const { t } = useTranslation("chat");
  const removeAgentTodo = useStore((s) => s.removeAgentTodo);
  const retryAgentTodo = useStore((s) => s.retryAgentTodo);
  // 派发前置判定与 dispatchableNow 同口径;禁用只是 UI 前置信号
  // (配 dispatchNowNoPane tooltip),状态迁移路径不变。
  const canDispatchNow = todo.state === "pending" && dispatchableNow(todo, agents, peerDevices);
  // 远程条目禁用 tooltip 按真实闸因出文案(2026-10-16,fix round 2
  // Minor 4):设备离线 / 设备无此 agent / 对账窗口 → queue.blocked.*;
  // 此前恒为本地语义 dispatchNowNoPane,远程三个闸因 key 是死文案。
  // 本地条目行为不变(仍 dispatchNowNoPane)。
  const remoteBlock =
    !canDispatchNow && todo.state === "pending" && todo.target.deviceId
      ? remoteDispatchBlockReason(todo, agents, peerDevices)
      : null;
  const dispatchTooltip = canDispatchNow
    ? t("todo.dispatch")
    : remoteBlock
      ? t(`queue.blocked.${remoteBlock}`)
      : t("queue.dispatchNowNoPane");
  // 远程链路断连(2026-10-16,Task 9/12):断连期间行操作只剩「标记失败」
  // (手动判死,spec §4「长期连不上不做自动判死」)+ 全态「删除」——
  // 派发/重试/重观察都依赖对端在线,放行必然失败或双执行。
  // 2026-10-18 发版 review I1(双保险):链路标记只对 in-flight 态(running/
  // pending)有意义 —— 终态条目即便残留 down(旧持久化数据)也不得藏掉
  // 重试/完成等行操作;新代码在转终态时清理,migrate 亦补课。
  const linkDown =
    todo.remoteLink?.linkState === "down" &&
    (todo.state === "running" || todo.state === "pending");
  // 设备标签(Task 12):hello 清单设备名,清单未命中(hello 晚到)回落
  // deviceId。对端可控文本,React 文本节点纯展示。
  const deviceLabel = todo.target.deviceId
    ? peerDeviceDisplayName(
        peerDevices.find((d) => d.device_id === todo.target.deviceId)?.device_name ?? "",
        todo.target.deviceId,
      )
    : "";

  return (
    <div
      className={`todo-dock-row todo-dock-row--${todo.state}`}
      data-state={todo.state}
      data-testid={`todo-row-${todo.id}`}
    >
      <div className="todo-dock-main">
        <span className="todo-dock-glyph" aria-hidden="true">
          {STATE_GLYPH[todo.state]}
        </span>
        <span className="todo-dock-title" title={todo.title}>
          {todo.title}
        </span>
        <span className="todo-dock-target" data-testid={`todo-target-${todo.id}`}>
          {targetLabel(todo)}
        </span>
        {/* 远程条目的设备标签(2026-10-16,Task 12):target.deviceId 有值
            即显示。 */}
        {deviceLabel && (
          <span
            className="todo-dock-device"
            data-testid={`todo-device-${todo.id}`}
            title={t("todo.remoteDeviceTitle", { device: deviceLabel })}
          >
            {deviceLabel}
          </span>
        )}
        <span
          className={`todo-dock-badge todo-badge-${todo.state}`}
          data-testid={`todo-badge-${todo.id}`}
        >
          {t(`queue.state.${todo.state}`)}
        </span>
        {/* running 行「感知不明」徽标(2026-10-10 spec §3.2):首轮感知
            结论为不确定即亮(sensingStuckCount > 0),提示用户人工关注;
            计数达上限/超窗才由引擎收敛 failed(sensing_failed)。 */}
        {todo.state === "running" && sensingStuckCount(todo.id) > 0 && (
          <span className="todo-dock-badge todo-badge-stuck" data-testid={`todo-stuck-${todo.id}`}>
            {t("todo.sensingStuckBadge")}
          </span>
        )}
        {/* 远程链路断连徽标(2026-10-16,Task 9):执行设备离线(bye /
            presence 离线 / 本端断连)或对账未落定时显示「重连中」;
            hello 对账恢复后消失。2026-10-18 发版 review I1:只对 in-flight
            态亮(linkDown 同闸)—— 终态残留 down 不再挂徽标。 */}
        {linkDown && (
          <span className="todo-dock-badge todo-badge-linkdown" data-testid={`todo-linkdown-${todo.id}`}>
            {t("todo.linkDownBadge")}
          </span>
        )}
        {/* 操作收进 hover/focus-within 才显示的悬浮操作栏(图标字形按钮),
            照 .task-panel-item-actions 先例;aria-label 仍走既有 i18n key。 */}
        <div className="todo-dock-actions">
          {/* link down(2026-10-16,Task 12):只剩「标记失败」(+ 全态删除)。
              手动判死走 transitionAgentTodo → failed,不烧 attempts、不经
              引擎闸序;failCause 缺省按 agent_failed 展示(失败行给「重试」,
              链路恢复后用户可重派)。 */}
          {linkDown && (
            <button
              className="ghost-btn todo-dock-markfailed"
              aria-label={t("todo.markFailed")}
              onClick={() =>
                void useStore
                  .getState()
                  .transitionAgentTodo(todo.id, "failed", t("queue.userMarkedFailed"))
              }
              data-testid={`todo-markfailed-${todo.id}`}
            >
              {t("todo.markFailed")}
            </button>
          )}
          {!linkDown && todo.state === "pending" && (
            <button
              className="ghost-btn"
              disabled={!canDispatchNow}
              title={dispatchTooltip}
              aria-label={t("todo.dispatch")}
              onClick={() => void dispatchAgentTodoNow(todo.id)}
              data-testid={`todo-dispatch-${todo.id}`}
            >
              ▶
            </button>
          )}
          {!linkDown && todo.state === "failed" && (
            <>
              {/* per-cause 主行动作(spec §5):agent_failed/env_blocked → 重试;
                  sensing_failed → 重新观察 + 标记完成;target_gone → 重派
                  (retryAgentTodo,目标钉已在退出路径清掉)+ 标记完成;
                  废弃(删除)全态共有。failCause 缺省(旧持久化条目)按
                  agent_failed 处理。 */}
              {(todo.failCause ?? "agent_failed") !== "sensing_failed" && (
                <button
                  className="ghost-btn"
                  aria-label={t("todo.retry")}
                  onClick={() => void retryAgentTodo(todo.id)}
                  data-testid={`todo-retry-${todo.id}`}
                >
                  ↻
                </button>
              )}
              {todo.failCause === "sensing_failed" && (
                <button
                  className="ghost-btn"
                  aria-label={t("todo.reobserve")}
                  onClick={() => void reobserveAgentTodo(todo.id)}
                  data-testid={`todo-reobserve-${todo.id}`}
                >
                  ⟳
                </button>
              )}
              {(todo.failCause === "sensing_failed" || todo.failCause === "target_gone") && (
                <button
                  className="ghost-btn"
                  aria-label={t("todo.markDone")}
                  onClick={() =>
                    void useStore.getState().completeAgentTodo(todo.id, {
                      verdictSummary: t("queue.userMarkedDone"),
                    })
                  }
                  data-testid={`todo-markdone-${todo.id}`}
                >
                  ✓
                </button>
              )}
            </>
          )}
          <button
            className="ghost-btn"
            onClick={() => void removeAgentTodo(todo.id)}
            aria-label={t("todo.delete")}
            data-testid={`todo-delete-${todo.id}`}
          >
            ✕
          </button>
        </div>
      </div>
      {todo.state === "failed" && todo.failReason && (
        <div className="todo-dock-failreason" data-testid={`todo-failreason-${todo.id}`}>
          {t("todo.failReasonLabel")}:{todo.failReason}
        </div>
      )}
      {/* 反思归因(2026-09-25 commander spec §6.3):failed + reflection 时展示;
          cause 走白名单 i18n,未知值原样回落,suggestion 是自由文本。 */}
      {todo.state === "failed" && todo.reflection && (
        <div className="todo-dock-reflection" data-testid={`todo-reflection-${todo.id}`}>
          {t("todo.reflectionLabel")}:
          {t(`todo.reflectCause.${todo.reflection.cause}`, { defaultValue: todo.reflection.cause })}
          {" — "}{todo.reflection.suggestion}
        </div>
      )}
      {/* done 行验收摘要与证据(2026-10-10 spec §3.1):completedAt 走共享
          短格式(text.ts::formatMonthDayTime,与 MessageItem/SettingsAudit
          同口径),evidence 可缺省。 */}
      {todo.state === "done" && (
        <div className="todo-dock-donereason" data-testid={`todo-donereason-${todo.id}`}>
          {todo.completedAt ? `${formatMonthDayTime(todo.completedAt)} · ` : ""}
          {todo.verdictSummary}
          {todo.evidence ? ` — ${t("todo.evidenceLabel")}:${todo.evidence}` : ""}
        </div>
      )}
    </div>
  );
}

export function TodoDock() {
  const { t } = useTranslation("chat");
  const [authority, setAuthority] = useState<SchedulingAuthoritySnapshot | null>(null);
  useEffect(() => {
    let mounted = true;
    const receive = (value: SchedulingAuthoritySnapshot) => {
      if (mounted && value) setAuthority((current) => current && current.writer_epoch > value.writer_epoch ? current : value);
    };
    const unsubscribe = subscribeCoordinationAuthority(receive);
    void coordinationSchedulingAuthority().catch(() => { /* 后续权威回读经同一有序订阅恢复。 */ });
    return () => { mounted = false; unsubscribe(); };
  }, []);
  if (authority?.authority === "coordination") {
    return <>
      <CoordinationWorkDock />
      <LegacyTodoDock remoteOnly />
    </>;
  }
  if (authority?.authority === "migrating") return <p role="status">{t("work.migrating")}</p>;
  return <LegacyTodoDock />;
}

function LegacyTodoDock({ remoteOnly = false }: { remoteOnly?: boolean }) {
  const { t } = useTranslation("chat");
  const allTodos = useStore((s) => s.todoList);
  const todoList = remoteOnly ? allTodos.filter((todo) => Boolean(todo.target.deviceId)) : allTodos;
  const open = useStore((s) => s.todoDockOpen ?? false);
  const setOpen = useStore((s) => s.setTodoDockOpen);
  // 感知不明徽标数据源(handoffDispatch 内存 Map,非 React 状态)——
  // 与 runningAgents 同款 useSyncExternalStore 范式。
  useSyncExternalStore(subscribeQueueSensing, queueSensingVersion);
  // 派发禁用态与目标 label 依赖运行中实例清单 —— runningAgents 是模块级
  // Map(非 React 状态),照 TaskPanel 的 useSyncExternalStore 范式订阅
  // 版本号,实例出现/退出时行跟着刷新。
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  const agents = listRunningAgents();
  // 远程设备清单(Task 9):dispatchableNow 的远程前置判定数据源。
  const [peerDevices, setPeerDevices] = useState<PeerInfo[]>(() => listPeerDevices());
  useEffect(() => subscribePeerDevices(() => setPeerDevices(listPeerDevices())), []);
  // done 折叠区(2026-10-10,spec §3.1):会话级开合,默认收起。
  const [doneOpen, setDoneOpen] = useState(false);
  if (todoList.length === 0) return null;

  const active = todoList.filter((todo) => todo.state !== "done");
  const doneItems = todoList.filter((todo) => todo.state === "done");

  if (!open) {
    // summary 计数:为 0 的段省略(separator 在段内,模板只留占位)。
    const countOf = (state: AgentTodo["state"]) =>
      todoList.filter((todo) => todo.state === state).length;
    const seg = (n: number, key: string) => (n > 0 ? ` · ${n} ${t(key)}` : "");
    return (
      <button
        className="todo-dock-summary"
        onClick={() => setOpen(true)}
        aria-label={t("todo.expand")}
        data-testid="todo-dock-summary"
      >
        {t("todo.summaryCollapsed", {
          pending: seg(countOf("pending"), "queue.state.pending"),
          running: seg(countOf("running"), "queue.state.running"),
          failed: seg(countOf("failed"), "queue.state.failed"),
          done: seg(countOf("done"), "queue.state.done"),
        })}
      </button>
    );
  }

  return (
    <div className="todo-dock" data-testid="todo-dock">
      <div className="todo-dock-header">
        <span className="todo-dock-heading">
          {/* 计数只算 active(pending/running/failed;2026-10-10 round 3
              review M-4)—— done 由底部折叠区自显计数,不再并入头部。 */}
          {t("todo.sectionTitle")} · {active.length}
        </span>
        {/* 汇总进展(spec §6 触发①):手动入口,busy toast 由引擎发。 */}
        <button
          className="ghost-btn"
          onClick={() => {
            // .catch(round 11):占位前段的极端 reject 不冒 unhandled 噪音。
            void fireProgressReport("manual")
              .catch((e) => console.error("[queue] progress report failed", e));
          }}
          aria-label={t("todo.reportProgress")}
          data-testid="todo-report-progress"
        >
          {t("todo.reportProgress")}
        </button>
        <button
          className="ghost-btn todo-dock-collapse"
          onClick={() => setOpen(false)}
          aria-label={t("todo.collapse")}
          data-testid="todo-dock-collapse"
        >
          ▾
        </button>
      </div>
      {active.map((todo) => (
        <AgentTodoRow key={todo.id} todo={todo} agents={agents} peerDevices={peerDevices} />
      ))}
      {doneItems.length > 0 && (
        <div className="todo-dock-done" data-testid="todo-done-section">
          <div className="todo-dock-done-header">
            <button
              className="ghost-btn"
              onClick={() => setDoneOpen(!doneOpen)}
              aria-label={t("todo.doneSection")}
              data-testid="todo-done-toggle"
            >
              {t("todo.doneSection")} · {doneItems.length} {doneOpen ? "▾" : "▸"}
            </button>
            <button
              className="ghost-btn"
              onClick={() => void useStore.getState().clearDoneAgentTodos()}
              aria-label={t("todo.clearDone")}
              data-testid="todo-clear-done"
            >
              {t("todo.clearDone")}
            </button>
          </div>
          {doneOpen &&
            doneItems.map((todo) => (
              <AgentTodoRow key={todo.id} todo={todo} agents={agents} peerDevices={peerDevices} />
            ))}
        </div>
      )}
    </div>
  );
}
