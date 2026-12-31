// 2026-10-10(任务队列感知底座,spec §6):host 回合闸序公共原语 ——
// 冷却 / apiKey / auth(settled → 登录 → 付费)/ busy 五道闸的单一实现,
// 收敛 agentActivation.fireStatusReport / scheduleRequests.fireHostTurn /
// schedules.firePrecheck 的第三处复制。busy 语义由调用方选:手动点击
// (toast)与自动触发(drop)分开;边沿触发的「入队等空」defer 由调用方
// 自建(见 handoffDispatch.fireProgressReport 的 reportDeferred)。
import i18n from "i18next";
import { useStore } from "./store";
import { useAuth, snapshotHasPaidAccess } from "./auth";
import { hasUsableChatCredential } from "./modelStatus";
import { toast } from "./toast";

export type HostTurnGateReason = "no_key" | "auth_unsettled" | "no_auth" | "no_paid";

/** auth 三闸（纯读快照，无副作用；同步，schedules.firePrecheck 可直接用）。
 *  桌面 Chat 统一执行「仅订阅或 7 天试用」两态门禁：无论内置模型还是自备模型，
 *  无有效订阅/试用均返回 `"no_paid"`，与 Rust `check_chat_gates` 口径一致。 */
export function checkAuthGate(): Exclude<HostTurnGateReason, "no_key"> | null {
  const { snapshot, settled } = useAuth.getState();
  // 快照未落定(可能 boot refresh 在飞,不代表未登录)—— 推迟判定。
  if (!settled) return "auth_unsettled";
  if (!snapshot) return "no_auth";
  if (!snapshotHasPaidAccess(snapshot)) {
    return "no_paid";
  }
  return null;
}

export type HostTurnOutcome =
  | "started" | "failed" | "busy" | "cooldown" | HostTurnGateReason;

export interface HostTurnArgs {
  userText: string;
  displayText: string;
  mustReply?: boolean;
  interactionNotice?: { tab_id: string; kind: string };
  /** 2026-10-22(配置优化内联进设置页):设置页「分析配置」发起的回合
   *  携带发起 agent id —— 本回合全部消息(user 指令 / LLM 文本 / 工具块)
   *  打 `hiddenInChat` 标记不上屏,建议卡由设置页卡内渲染。 */
  inlineOptimizeAgent?: string;
  /** 同一次设置页分析尝试的前端身份;旧提案 / 收尾不得落入新尝试。 */
  inlineOptimizeAttemptId?: string;
}

// 冷却记账(对齐 fireStatusReport 的 per-pane 10s 语义):key 由调用方给
// (paneId 或其它粒度),全闸通过、回合真的要发了才记账 —— 闸失败不烧窗口。
const lastFiredAt = new Map<string, number>();

export function __resetHostTurnForTests(): void {
  lastFiredAt.clear();
}

export async function fireHostTurnGuarded(
  args: HostTurnArgs,
  opts: {
    cooldownKey?: string;
    cooldownMs?: number;
    busyPolicy?: "toast" | "drop";
    busyToastKey?: string;
  } = {},
): Promise<HostTurnOutcome> {
  if (opts.cooldownKey && opts.cooldownMs) {
    const last = lastFiredAt.get(opts.cooldownKey);
    if (last !== undefined && Date.now() - last < opts.cooldownMs) return "cooldown";
  }
  // 动态 import(同 fireStatusReport 先例:避免静态环,也避免
  // vi.mock("../llm") 被模块级静态依赖绕过)。
  const m = await import("./llm");
  const st = useStore.getState();
  const llm = st.llm;
  // 凭据闸(Phase 3 Task 4):缺凭据(非内置 / 非本地 / 无 apiKey / 非
  // OAuth)时回合只会换回「请配置 apiKey」的报错。OAuth 条目放行 —— token
  // 由 Rust 侧在发送期解析,前端不做存在性检查。
  if (!hasUsableChatCredential(llm)) {
    return "no_key";
  }
  const authGate = checkAuthGate();
  if (authGate) return authGate;
  if (st.llmStreaming) {
    if (opts.busyPolicy === "toast") {
      toast.info(i18n.t(opts.busyToastKey ?? "chat:codingMode.hostManualReportBusy"));
    }
    return "busy";
  }
  if (opts.cooldownKey) lastFiredAt.set(opts.cooldownKey, Date.now());
  return m.runAgent({
    userText: args.userText,
    displayText: args.displayText,
    messageKind: "host",
    mustReply: args.mustReply,
    interactionNotice: args.interactionNotice,
    inlineOptimizeAgent: args.inlineOptimizeAgent,
    inlineOptimizeAttemptId: args.inlineOptimizeAttemptId,
    agentTargetOverride: null,
  });
}
