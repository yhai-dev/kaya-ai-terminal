// 持久化前 sanitize:strip reasoning / outputFull, 截过大 output。
//
// 设计决策(见 docs/superpowers/specs/2026-06-17-chat-session-persistence-design.md
// §3.1):
// - reasoning 不存:CLAUDE.md 明文 + audit JSONL 是真正落盘的地方
// - outputFull 不存:ephemeral "展开" copy,丢了用户可重跑命令
// - retryText 不存(v2.3.3 review R2,隐私口径):它是未 scrub 的用户
//   原文暂存,retry 按钮 reload 后本就不渲染(lastSentText 是运行时
//   字段,reload 为 null),持久化纯属把明文原文写进 localStorage ——
//   strip 后内存态不受影响,当前会话内重试照常
// - output > 30KB 截到 30KB 标 outputTruncated:true
//   30KB 配合 LLM 128K context + localStorage 5MB 容量
//   (≈170 tool call per session,普通 session 不会爆)

import type { Message } from "./store";
import { truncateToUtf8Bytes } from "./userInputGuard";

export const OUTPUT_TRUNCATE_BYTES = 30 * 1024;

// 单条消息 sanitize(2026-09-19 从 sanitizeForPersist 抽出,供逐条缓存
// 复用)。语义与原 map 回调逐字一致:strip reasoning / retryText /
// outputFull,output 超 30KB 按 UTF-8 字节截断。
// 2026-10-02 粘贴图片:images 一并 strip(内存 only —— base64 dataUrl
// 每张可达数 MB,落 localStorage 会瞬间打爆 5MB 配额;R6 语义 = 会话
// 结束图片不保留),只留 imageCount 数字供 rehydrate 占位渲染。
function sanitizeMessageForPersist(m: Message): Message {
  const { images, ...rest } = m;
  return {
    ...rest,
    // reload 后 retryText/retryImages 已 strip，保留 action 只会留下
    // 「重试」入口的残影；动作随快照一并清掉，绝不回退全局 lastSentText。
    ...(m.action === "retry" ? { action: undefined } : {}),
    // 有图(内存态)→ imageCount = 实图张数;无图 → 保留已有 imageCount
    // (rehydrate 后再次 persist 的路径,rest 已带该键);两者都无 →
    // 不加 imageCount 键(无图旧消息天然缺省)。
    ...(images?.length ? { imageCount: images.length } : {}),
    reasoning: undefined,
    retryText: undefined,
    // 图片快照同样是内存 only(base64 大图);retryHadImages(无内容)保留,
    // reload 后据此拒绝重试。
    retryImages: undefined,
    toolCalls: rest.toolCalls?.map((tc) => {
      const { outputFull, ...rest } = tc;
      // 复审修复(2026-08-16):守卫必须按 UTF-8 字节数判定,不能看
      // `output.length`(UTF-16 code unit)。旧守卫对 CJK/emoji 输出
      // 失效 —— 25,000 code units 的 CJK(≈75KB)不触发 30KB 守卫,
      // 原样落盘,「30KB ≈ 170 tool call/session」的 5MB 容量数学
      // 被绕过。truncateToUtf8Bytes 内部已按字节量长度量,未超限时
      // 是 no-op(原样返回 + wasTruncated=false),直接无条件调用。
      if (rest.output) {
        const t = truncateToUtf8Bytes(rest.output, OUTPUT_TRUNCATE_BYTES);
        if (t.wasTruncated) {
          return {
            ...rest,
            output: t.text,
            outputTruncated: true,
          };
        }
      }
      return rest;
    }),
    // kind is persisted as-is — banner messages survive reload so the
    // user still sees the "已达工具调用上限" notice after a refresh.
    // Stripping it would silently revert the banner back to plain text,
    // which is the exact UX regression P2 was added to prevent.
  };
}

export function sanitizeForPersist(messages: Message[]): Message[] {
  return messages.map(sanitizeMessageForPersist);
}

// ─── 逐条消息 sanitize 缓存(2026-09-19 内存/性能修复)────────────────────
//
// 背景:zustand persist 每次 setState 同步跑 partialize → sanitize。旧
// 实现(store.ts 的 sanitizeForPersistCached)只有「数组引用未变」一档
// 整体缓存;LLM 流式 20Hz 下每个 delta 都产生新数组引用 → 全部 ≤1000 条
// 消息重新 spread + 每个 toolCall.output 重新按 UTF-8 字节量长度,巨量
// 垃圾。
//
// 缓存正确性依赖的不变量(与旧整体缓存相同):store 里 messages 恒为不可变
// 更新(所有写入都是 map/spread 产出新对象),所以「message 对象引用相同
// ⇒ 内容相同 ⇒ sanitize 结果相同」。命中即复用上次的产出对象;只有引用
// 变化的那条(流式中的最后一条)重新 sanitize。
//
// 内存口径:WeakMap 以**原 message 对象**为 key,只在 message 仍被引用
// (在 store / 上一代整体缓存里)时存活,消息被丢弃后条目随 GC 消失;
// 整体缓存只钉住最近一代输入/输出数组(与旧实现相同的单层钉住,更早的
// 世代由 WeakMap 覆盖、不再被模块级变量持有)。
const messageSanitizeCache = new WeakMap<Message, Message>();
let lastSanitizeInput: Message[] | null = null;
let lastSanitizeOutput: Message[] | null = null;

export function sanitizeForPersistCached(messages: Message[]): Message[] {
  // 整体快速路径:数组引用未变(tab title / fontSize 等无关 setState)
  // 直接复用上次结果,零分配。
  if (lastSanitizeOutput !== null && messages === lastSanitizeInput) {
    return lastSanitizeOutput;
  }
  const sanitized = messages.map((m) => {
    const hit = messageSanitizeCache.get(m);
    if (hit !== undefined) return hit;
    const out = sanitizeMessageForPersist(m);
    messageSanitizeCache.set(m, out);
    return out;
  });
  lastSanitizeInput = messages;
  lastSanitizeOutput = sanitized;
  return sanitized;
}

/** C 工作流(2026-08-16):rehydrate 时把 pending 授权卡片翻 expired。
 *  授权本就内存 only(app 重启即失效,control_grants.rs),持久化消息里
 *  残留的 pending 卡片若仍可点,会让用户以为自己能授权一个已死的请求。
 *  P2-F1(2026-08-17):configEditRequest 同一规则(config_edit_grants.rs
 *  同样内存 only)。
 *  v41(2026-09-02):scheduleRequest 同一规则 —— 卡片虽直接落前端 store,
 *  但 pending 语义是「等待用户此刻决策」;重启后 LLM 需要时会重新发起,
 *  残留 pending 卡照翻 expired。 */
export function expirePendingGrantRequests(messages: Message[]): Message[] {
  return messages.map((m) => {
    let out = m;
    if (out.grantRequest?.status === "pending") {
      out = { ...out, grantRequest: { ...out.grantRequest, status: "expired" as const } };
    }
    if (out.configEditRequest?.status === "pending") {
      out = { ...out, configEditRequest: { ...out.configEditRequest, status: "expired" as const } };
    }
    if (out.scheduleRequest?.status === "pending") {
      out = { ...out, scheduleRequest: { ...out.scheduleRequest, status: "expired" as const } };
    }
    // 2026-10-21(通用 Agent 配置优化):configOptimizeProposal 同一规则 ——
    // 授权是内存态的一次性授权(proposal 哈希绑定、用后即焚、重启即清),
    // 重启后残留的 pending 卡不可能再兑现,照翻 expired。
    if (out.configOptimizeProposal?.status === "pending") {
      out = {
        ...out,
        configOptimizeProposal: { ...out.configOptimizeProposal, status: "expired" as const },
      };
    }
    // 已应用但进程重启过 → 撤销不可用:「落盘回执」(proposal_id → 路径 +
    // 备份哈希)是**进程内**状态,重启即清 —— 撤销按钮置灰,别让用户点
    // 一个注定失败的按钮。
    if (
      (out.configOptimizeProposal?.status === "applied" ||
        out.configOptimizeProposal?.status === "apply_failed" ||
        // apply_error(2026-10-24):apply 命令失败 → 本次没有写入 → 撤销
        // 本来就不可用;重启后同样置灰,别让用户点一个注定失败的按钮。
        out.configOptimizeProposal?.status === "apply_error") &&
      out.configOptimizeProposal.undoAvailable !== false
    ) {
      out = {
        ...out,
        configOptimizeProposal: {
          ...out.configOptimizeProposal,
          undoAvailable: false,
        },
      };
    }
    return out;
  });
}

/** B 工作流(2026-08-16):rehydrate 时把未了结的等待通知翻 resolved。
 *  「等待确认」是进程内瞬时状态,重启后 watcher 会重新评估;
 *  残留的 pending 卡片若仍显示按钮会误导。 */
export function resolvePendingInteractionNotices(messages: Message[]): Message[] {
  return messages.map((m) =>
    m.interactionNotice && m.interactionNotice.status !== "resolved"
      ? { ...m, interactionNotice: { ...m.interactionNotice, status: "resolved" as const } }
      : m,
  );
}
