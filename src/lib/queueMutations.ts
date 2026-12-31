// src/lib/queueMutations.ts
//
// 跨 Agent ToDoList(2026-09-21 重设计,Task 6):task_queue 工具的
// queue_mutation_requested 事件处理器。真相源在前端 store,Rust 不持有
// 队列状态(ScheduleChangeRequested 先例);create/report 无授权卡 ——
// 校验通过即落;dispatch 的 no_grant 预检放行给引擎,可顺带弹授权卡
// (2026-09-23 发版 review m-2,与 UI 点「派发」同口径)。
// 校验规则:mutation_id 去重 / 当前桌面会话 / create 必填字段 +
// target_pane_id 存在 / dispatch 条目 pending + 派发闸(peek 与引擎
// 同一份判定)/ report 按 verdict 值域分派(2026-10-10 感知底座
// spec §4.3):五值(completed/in_progress/failed/uncertain/unrelated)
// 一律路由引擎 notifyPerceiveVerdict,受理闸按**条目状态**路由(在
// 引擎);旧六值(pass/fail/inconclusive/done/doing)与未知值一样
// fail-closed;evidence ≤500 字符,超限整条忽略。reflect(2026-09-25
// commander spec §6.3):failed 条目 + 白名单 cause + 非空 suggestion 落
// reflection 后通知引擎 notifyReflection(自动重试判定在引擎)。校验
// 失败一律忽略 + warn 级 app_log(不报错给 LLM,防重试风暴)。
// 2026-09-26(实时感知 spec §4.1):create 落库后调引擎
// maybeAdoptAgentTodo 同步尝试接管 —— 目标 pane 此刻在忙则条目立即
// running(不烧 attempts),覆盖「先 terminal_write 发活、后补建条目」
// 的滞后显示;不忙留 pending,busy 边沿(handoffDispatch)再试。

import i18n from "i18next";
import { isTerminalOnlyAgent } from "./antigravity";
import { useStore, findPaneById, type TerminalTab } from "./store";
import {
  getRunningAgent,
  listRunningAgents,
  parseRemotePaneId,
  remotePaneId,
  type RunningAgentInfo,
} from "./runningAgents";
import { listPeerDevices } from "./peerSync";
import { appendAppLog } from "./tauri";
import { toast } from "./toast";
import { getCurrentTurnConversationId } from "./llmEventListener";
import {
  dispatchAgentTodoNow,
  notifyPerceiveVerdict,
  notifyReflection,
  peekDispatchBlockReason,
  maybeAdoptAgentTodo,
} from "./handoffDispatch";
import type { QueueMutationEvt } from "./llmTypes";

// 校验失败的统一观测口:fire-and-forget,日志失败绝不阻断事件处理。
function warnIgnored(reason: string, extra?: Record<string, unknown>): void {
  void appendAppLog("queue", "warn", { event: "mutation_ignored", reason, ...extra }).catch(() => {});
}

// mutation_id 消费:记录已处理 id 防重 —— 同一 mutation 事件重放(重连/
// 镜像扇出)只落一次。容量封顶,先进先出(队列事件短命,500 足够覆盖
// 任何重放窗口)。
const processedMutationIds = new Set<string>();
function seenMutation(id: string): boolean {
  if (processedMutationIds.has(id)) return true;
  processedMutationIds.add(id);
  if (processedMutationIds.size > 500) {
    const oldest = processedMutationIds.values().next().value;
    if (oldest) processedMutationIds.delete(oldest);
  }
  return false;
}

// report 的 verdict/state 是放宽的 string(wire 不枚举,T3):只受理已知
// 值,未知值 fail-closed(忽略 + console.warn + app_log warn)。
// 2026-10-10(感知底座 spec §4.3):六值收敛为五值,受理闸按条目状态
// 路由(引擎 notifyPerceiveVerdict);旧值域(pass/fail/inconclusive/
// done/doing)与未知值一样 fail-closed。
const KNOWN_VERDICTS = new Set(["completed", "in_progress", "failed", "uncertain", "unrelated"]);
// 刻意不含 "done"(2026-10-11 发版 review 确认):done 条目不上 wire
// (queueSnapshotItems 不投影),state 字段本就「只校验不使用」(verdict
// 决定结果)—— report 携带 state:"done" 被 fail-closed 拒绝是正确行为,
// 不要把 done 加进来。
const KNOWN_TODO_STATES = new Set(["pending", "running", "failed"]);

// reflect 的 cause 白名单(2026-09-25 commander spec §6.2/§6.3):与 Rust
// task_queue.rs 的 REFLECT_CAUSES 逐字对齐,改动两侧同步。
const KNOWN_REFLECT_CAUSES = new Set(["task_unclear", "dispatch_issue", "agent_blocked", "env_issue"]);

type AuthorizedRemoteAgent = RunningAgentInfo & {
  origin: NonNullable<RunningAgentInfo["origin"]>;
};

export type ResolveQueuePaneResult =
  | { ok: true; kind: "local"; paneId: string }
  | { ok: true; kind: "remote"; paneId: string; deviceId: string }
  | {
      ok: false;
      reason:
        | "create_unknown_pane"
        | "create_device_mismatch"
        | "create_agent_mismatch"
        | "create_ambiguous_pane";
    };

/** 获取当前已授权且在线兼容的远端实例与设备映射（统一 fail-closed 口径）。 */
function getRemoteSnapshot() {
  const peers = listPeerDevices();
  const peerById = new Map(peers.map((d) => [d.device_id, d]));
  const authorizedLiveRemotes = listRunningAgents().filter(
    (a): a is AuthorizedRemoteAgent => {
      if (!a.origin?.deviceId) return false;
      if (isTerminalOnlyAgent(a.agentId)) return false;
      if (a.accessMode !== "observe" && a.accessMode !== "control") return false;
      if (!a.generation) return false;
      const parsed = parseRemotePaneId(a.paneId);
      if (!parsed || parsed.deviceId !== a.origin.deviceId) return false;
      const peer = peerById.get(a.origin.deviceId);
      return Boolean(peer && peer.online && !peer.incompatible_version);
    },
  );
  const hasRemoteLocalDevice =
    peers.some((d) => d.device_id === "local") ||
    authorizedLiveRemotes.some((a) => a.origin.deviceId === "local");
  return { peerById, authorizedLiveRemotes, hasRemoteLocalDevice };
}

/**
 * 解析 task_queue `create` 的目标或观察 pane（支持本机与跨机原生 ID 消歧）。
 *
 * - `remote:<dev>:<native>` 必须格式合法、不与显式 device_id 冲突、且命中在线兼容已授权远端实例；
 * - 原生 ID 跨设备或本机↔远端碰撞且未传 device_id 时一律 fail-closed（绝不静默回退本机）；
 * - 显式 `"local"` 仅在无远端 `"local"` 设备时指代本机 pane。
 */
export function resolveQueuePane(
  rawPaneId: string,
  rawDeviceId: string | undefined,
  {
    tabs,
    requiredAgentId,
  }: {
    tabs: TerminalTab[];
    requiredAgentId?: string;
  },
): ResolveQueuePaneResult {
  const paneId = typeof rawPaneId === "string" ? rawPaneId.trim() : "";
  if (!paneId) {
    return { ok: false, reason: "create_unknown_pane" };
  }
  let deviceId: string | undefined;
  if (rawDeviceId !== undefined) {
    if (typeof rawDeviceId !== "string" || !rawDeviceId.trim()) {
      return { ok: false, reason: "create_device_mismatch" };
    }
    deviceId = rawDeviceId;
  }

  const { authorizedLiveRemotes, hasRemoteLocalDevice } = getRemoteSnapshot();
  const hasLocalPane = (id: string): boolean => {
    if (findPaneById(tabs, id)) return true;
    const localAgent = getRunningAgent(id);
    return Boolean(localAgent && !localAgent.origin);
  };
  const acceptRemoteMatch = (match: AuthorizedRemoteAgent): ResolveQueuePaneResult => {
    if (requiredAgentId && match.agentId !== requiredAgentId) {
      return { ok: false, reason: "create_agent_mismatch" };
    }
    return { ok: true, kind: "remote", paneId: match.paneId, deviceId: match.origin.deviceId };
  };

  if (paneId.startsWith("remote:")) {
    const parsed = parseRemotePaneId(paneId);
    if (!parsed) {
      return { ok: false, reason: "create_unknown_pane" };
    }
    if (deviceId !== undefined && deviceId !== parsed.deviceId) {
      return { ok: false, reason: "create_device_mismatch" };
    }
    const match = authorizedLiveRemotes.find((a) => a.paneId === paneId);
    if (!match) {
      return { ok: false, reason: "create_unknown_pane" };
    }
    return acceptRemoteMatch(match);
  }

  const localMatch = hasLocalPane(paneId);
  const remoteMatches = authorizedLiveRemotes.filter(
    (a) => parseRemotePaneId(a.paneId)?.tabId === paneId,
  );

  if (deviceId !== undefined) {
    if (deviceId === "local" && !hasRemoteLocalDevice) {
      return localMatch
        ? { ok: true, kind: "local", paneId }
        : { ok: false, reason: "create_unknown_pane" };
    }
    const expectedRemoteId = remotePaneId(deviceId, paneId);
    const matching = remoteMatches.filter(
      (a) => a.origin.deviceId === deviceId && a.paneId === expectedRemoteId,
    );
    if (matching.length !== 1) {
      return { ok: false, reason: "create_unknown_pane" };
    }
    return acceptRemoteMatch(matching[0]!);
  }

  const totalMatches = (localMatch ? 1 : 0) + remoteMatches.length;
  if (totalMatches === 0) {
    return { ok: false, reason: "create_unknown_pane" };
  }
  if (totalMatches > 1) {
    return { ok: false, reason: "create_ambiguous_pane" };
  }
  if (localMatch) {
    return { ok: true, kind: "local", paneId };
  }
  return acceptRemoteMatch(remoteMatches[0]!);
}

export async function handleQueueMutation(evt: QueueMutationEvt): Promise<void> {
  if (seenMutation(evt.mutation_id)) {
    warnIgnored("duplicate_mutation", { mutationId: evt.mutation_id });
    return;
  }
  // 只受理桌面当前会话(防 IM/remote 会话的同名事件落桌面队列)
  if (evt.conversation_id !== getCurrentTurnConversationId()) {
    warnIgnored("foreign_conversation", { conversationId: evt.conversation_id });
    return;
  }
  const st = useStore.getState();
  if (evt.action === "create") {
    if (!evt.title?.trim() || !evt.brief?.trim() || !evt.target_agent_id?.trim()) {
      warnIgnored("create_missing_fields");
      return;
    }
    if (isTerminalOnlyAgent(evt.target_agent_id)) {
      warnIgnored("terminal_only");
      return;
    }
    if (
      evt.watch_device_id !== undefined &&
      (typeof evt.watch_pane_id !== "string" || !evt.watch_pane_id.trim())
    ) {
      warnIgnored("create_invalid_watch_device", {
        watchDeviceId: evt.watch_device_id,
        watchPaneId: evt.watch_pane_id,
      });
      return;
    }

    let target: { agentId: string; paneId?: string; deviceId?: string };
    if (evt.target_pane_id !== undefined) {
      const targetRes = resolveQueuePane(evt.target_pane_id, evt.target_device_id, {
        tabs: st.terminal.tabs,
        requiredAgentId: evt.target_agent_id,
      });
      if (!targetRes.ok) {
        warnIgnored(targetRes.reason, {
          paneId: evt.target_pane_id,
          deviceId: evt.target_device_id,
          agentId: evt.target_agent_id,
        });
        return;
      }
      target = {
        agentId: evt.target_agent_id,
        paneId: targetRes.paneId,
        ...(targetRes.kind === "remote" ? { deviceId: targetRes.deviceId } : {}),
      };
    } else if (evt.target_device_id !== undefined) {
      if (typeof evt.target_device_id !== "string" || !evt.target_device_id.trim()) {
        warnIgnored("create_unknown_device", { deviceId: evt.target_device_id });
        return;
      }
      const { peerById, authorizedLiveRemotes, hasRemoteLocalDevice } = getRemoteSnapshot();
      if (evt.target_device_id === "local" && !hasRemoteLocalDevice) {
        target = { agentId: evt.target_agent_id };
      } else {
        const peer = peerById.get(evt.target_device_id);
        const hasLiveAgent =
          Boolean(peer && peer.online && !peer.incompatible_version) &&
          authorizedLiveRemotes.some(
            (a) => a.origin.deviceId === evt.target_device_id && a.agentId === evt.target_agent_id,
          );
        if (!hasLiveAgent) {
          warnIgnored("create_unknown_device", {
            deviceId: evt.target_device_id,
            agentId: evt.target_agent_id,
          });
          return;
        }
        target = { agentId: evt.target_agent_id, deviceId: evt.target_device_id };
      }
    } else {
      target = { agentId: evt.target_agent_id };
    }

    let watchPaneId: string | undefined;
    if (evt.watch_pane_id !== undefined) {
      const watchRes = resolveQueuePane(evt.watch_pane_id, evt.watch_device_id, {
        tabs: st.terminal.tabs,
      });
      if (!watchRes.ok) {
        warnIgnored(
          watchRes.reason === "create_unknown_pane" ? "create_unknown_watch_pane" : watchRes.reason,
          { paneId: evt.watch_pane_id, deviceId: evt.watch_device_id },
        );
        return;
      }
      watchPaneId = watchRes.paneId;
    }

    const newId = await st.addAgentTodo({
      title: evt.title,
      brief: evt.brief,
      target,
      // wire 的 source_pane_id 优先;缺省回退当前绑定 pane(旧行为)。
      ...(evt.source_pane_id ?? st.agentTarget?.tabId
        ? { sourcePaneId: evt.source_pane_id ?? st.agentTarget!.tabId }
        : {}),
      ...(evt.context ? { context: evt.context } : {}),
      ...(evt.precondition ? { precondition: evt.precondition } : {}),
      ...(watchPaneId ? { watchPaneId } : {}),
    });
    // 接管(2026-09-26,spec 2026-09-26-todo-adopt-realtime §4.1):目标此刻
    // 在忙则立即认领为 running(零延迟覆盖「先 terminal_write 发活、后
    // 补建条目」—— 任务已在执行,不该显示「排队中」);不忙则留 pending,
    // 等 busy 边沿(handoffDispatch)再试。忙闲判定与兜底解析在引擎。
    if (newId) {
      const item = useStore.getState().todoList.find((t) => t.id === newId);
      if (item) await maybeAdoptAgentTodo(item);
    }
    return;
  }
  if (evt.action === "dispatch") {
    const item = st.todoList.find((t) => t.id === evt.item_id);
    // 条目不存在/非 pending:静默忽略 + warn(引擎侧同情形会 toast,
    // mutation 路径不打扰用户)。
    if (!item) {
      warnIgnored("dispatch_unknown_item", { itemId: evt.item_id });
      return;
    }
    if (item.state !== "pending") {
      warnIgnored("dispatch_not_pending", { itemId: item.id, state: item.state });
      return;
    }
    // 预检与引擎共用 resolveDispatchGate(peekDispatchBlockReason),被闸
    // toast queue.blocked.* + warn;全过才 fire-and-forget 派发。
    const reason = peekDispatchBlockReason(item.id);
    // no_grant 不拦(2026-09-23 发版 review m-2):放行给引擎走顺带授权
    // (弹授权卡 + 登记,批准后自动重派),与 UI 点「派发」同口径 ——
    // 否则 LLM 确认回合内的 dispatch 在未授权时只 toast,spec §6.2 的
    // 闸语义只覆盖一个入口。
    if (reason && reason !== "no_grant") {
      toast.warning(i18n.t(`chat:queue.blocked.${reason}`));
      warnIgnored("dispatch_blocked", { itemId: item.id, reason });
      return;
    }
    void dispatchAgentTodoNow(item.id);
    return;
  }
  // reflect(2026-09-25 commander spec §6.3,Task 5):验收失败后的归因
  // 回写 —— 仅 failed 条目可写(setAgentTodoReflection 同口径),cause 走
  // 白名单(与 Rust REFLECT_CAUSES 对齐),suggestion 必填非空(trim)。
  if (evt.action === "reflect") {
    const item = st.todoList.find((t) => t.id === evt.item_id);
    if (!item) {
      warnIgnored("reflect_unknown_item", { itemId: evt.item_id });
      return;
    }
    if (item.state !== "failed") {
      warnIgnored("reflect_not_failed", { itemId: item.id, state: item.state });
      return;
    }
    if (!evt.cause || !KNOWN_REFLECT_CAUSES.has(evt.cause) || !evt.suggestion?.trim()) {
      warnIgnored("reflect_invalid_args", { itemId: item.id, cause: evt.cause });
      return;
    }
    await st.setAgentTodoReflection(item.id, { cause: evt.cause, suggestion: evt.suggestion.trim(), ts: Date.now() });
    // 自动重试判定在引擎(受理闸:只认本条目 reflect 回合在途的结论)。
    await notifyReflection(item.id, evt.cause);
    return;
  }
  // report:结论的唯一落点是引擎(T5 交接条款 + 2026-10-10 感知底座
  // spec §4.3)—— 五值 verdict 一律路由 notifyPerceiveVerdict,受理闸
  // 按条目状态路由(在引擎),迟到 report 由引擎忽略,本模块不自行写
  // state。
  const item = st.todoList.find((t) => t.id === evt.item_id);
  if (!item) {
    warnIgnored("report_unknown_item", { itemId: evt.item_id });
    return;
  }
  if (evt.state && !KNOWN_TODO_STATES.has(evt.state)) {
    console.warn(`[queue] report ignored: unknown state "${evt.state}"`);
    warnIgnored("report_unknown_state", { itemId: item.id, state: evt.state });
    return;
  }
  if (!evt.verdict || !KNOWN_VERDICTS.has(evt.verdict)) {
    console.warn(`[queue] report ignored: unknown verdict "${evt.verdict ?? ""}"`);
    warnIgnored("report_unknown_verdict", { itemId: item.id, verdict: evt.verdict });
    return;
  }
  // evidence(2026-10-10 spec §4.3):≤500 字符,超限整条 fail-closed
  // 忽略(防 LLM 把整屏证据灌进 wire)。
  if (evt.evidence !== undefined && [...evt.evidence].length > 500) {
    warnIgnored("report_evidence_too_long", { itemId: item.id });
    return;
  }
  await notifyPerceiveVerdict(
    item.id,
    evt.verdict as "completed" | "in_progress" | "failed" | "uncertain" | "unrelated",
    evt.verdict_summary,
    evt.evidence,
  );
}
