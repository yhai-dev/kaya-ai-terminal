// src/lib/imageBudget.ts
//
// 2026-11-12(Task 7,内存泄漏修复):前端 live 图片 dataURL 预算。
//
// 口径(docs/superpowers/reports/2026-11-11-kaya-mem-leak-sdd/task-7-brief.md
// 「Approved resource design」):
// - 预算 32 MiB,按 dataURL.length 计。dataURL 是 ASCII,字符数 ==
//   UTF-8/dataURL 字节数,O(1) 无二次拷贝。这是确定性的「源字节账目」,
//   不是 RSS/GC 断言(JS 引擎堆表示可能不同,不声称)。
// - 账源保守合计:store Message.images + Composer pending +
//   lastSentImages(in-flight / failed retry 源)。同一来源在 pending →
//   store 交接窗口被两边重复计入是**有意的过度估计**(比漏账安全;
//   交接窗口短,只可能多淘汰旧 payload,不会绕过预算)。
// - 预算闸覆盖所有新增图片引用的入口:Composer 粘贴(enforceImageBudget)、
//   runAgent 把图片写进消息、错误横幅挂 retryImages 快照
//   (enforceImageBudgetForAddition)。
// - 超预算时先淘汰最旧的合格终态消息图片 payload:「合格」= 非 pending
//   (pending 不在 store 里,天然隔离)、非当前 lastSentImages 保护源。
//   保护源按「每个受保护 dataUrl 的最新一份消息内引用」判,同 dataUrl
//   的更早历史副本不一起豁免 —— 否则连续重试只会越积越多却无人可淘汰。
// - 淘汰只摘 dataURL 强引用(dataUrl 置 undefined),保留 imageCount
//   (images.length 不变)与 path / id / mime / bytes 元数据 —— 「发送给
//   agent」路径交接存活;不删消息文本、不动 Rust 会话图片(模型上下文
//   语义不变)、不删 tmp-images 文件(既有磁盘生命周期唯一真相)。
// - 淘汰不足缺口 → 拒绝新粘贴(budget_exceeded),调用方出明确 toast;
//   拒绝是零副作用的(先 plan 后 apply,凑不够不落地任何淘汰)。
// - persist 语义不变:sanitizeMessageForPersist 继续整体剥离 images,
//   只留 imageCount;淘汰不产生任何新持久化字段(persist 版本不 bump)。

import { useStore, type Message, type MessageImage } from "./store";
import { getLastSentImages } from "./lastSentImages";

/** 前端 live 图片 dataURL 预算(32 MiB)。 */
export const LIVE_IMAGE_BUDGET_BYTES = 32 * 1024 * 1024;

let budgetOverride: number | null = null;
/** Composer 当前待发草稿的只读镜像:重试等非粘贴入口也要把它计入全量账目。 */
let pendingImageDraft: readonly { dataUrl: string }[] = [];
/** runAgent 已通过预算、但尚未 pushMessage 的 future message 额度；
 *  异步等待期间其它入口必须看见它,否则会占用这份已承诺的额度。 */
let reservedImageBytes = 0;

/** 测试覆写入口(传 null 复位默认)。 */
export function setImageBudgetForTests(bytes: number | null): void {
  budgetOverride = bytes;
}

/** Composer 写待发图片时同步;不进入持久化或审计。 */
export function setPendingImageDraftForBudget(
  images: readonly { dataUrl: string }[],
): void {
  pendingImageDraft = images;
}

/** 预留一段已通过预算、尚未实际入账的消息图片字节;返回幂等 release。 */
export function reserveImageBudget(bytes: number): () => void {
  if (!Number.isFinite(bytes) || bytes <= 0) return () => {};
  reservedImageBytes += bytes;
  let active = true;
  return () => {
    if (!active) return;
    active = false;
    reservedImageBytes = Math.max(0, reservedImageBytes - bytes);
  };
}

/** 当前生效预算(默认 32 MiB)。 */
export function currentImageBudget(): number {
  return budgetOverride ?? LIVE_IMAGE_BUDGET_BYTES;
}

/** 单条 dataURL 的账目字节数(ASCII 源字节账目)。 */
export function imageDataUrlBytes(dataUrl: string | undefined): number {
  return dataUrl ? dataUrl.length : 0;
}

export interface LiveImageSources {
  messages: Message[];
  pending: readonly { dataUrl: string }[];
  lastSent: readonly { dataUrl: string }[] | null;
}

/** 保守合计 live dataURL 字节(store + pending + lastSent;
 *  交接窗口的重复计入是有意的过度估计)。 */
export function accountLiveImageBytes(src: LiveImageSources): number {
  let total = 0;
  for (const m of src.messages) {
    for (const img of m.images ?? []) total += imageDataUrlBytes(img.dataUrl);
    // 错误 banner 的重试快照同样持有 dataURL 强引用:只记 m.images 会让
    // 「源消息已淘汰 + 横幅快照仍在」的实际保留量绕过预算。
    for (const img of m.retryImages ?? []) total += imageDataUrlBytes(img.dataUrl);
  }
  for (const p of src.pending) total += p.dataUrl.length;
  for (const l of src.lastSent ?? []) total += l.dataUrl.length;
  return total;
}

/** 淘汰计划:逐消息的新 images 数组(dataUrl 已摘,payload 元数据保留)。 */
export interface ImageEviction {
  messageId: string;
  images?: MessageImage[];
  /**
   * 整条重试快照淘汰(置空数组):部分淘汰会留下「有快照但 dataUrl 已摘」的
   * 坏图;淘汰后 `retryHadImages` 仍为 true,RetryAction 按既有「图片已丢失」
   * 提示拒绝重试,绝不借用别回合的图片。
   */
  retryImages?: Message["retryImages"];
}

export interface ImageEvictionPlan {
  evictions: ImageEviction[];
  freedBytes: number;
}

/** 每个受保护 dataUrl 只取最新的一份消息内引用作为保护源,按「消息下标+数组+图下标」定位。
 *  不能用对象身份:重试链会复用同一个 retryImages 数组和图片对象,同对象
 *  会同时命中所有历史横幅,历史副本反而无法回收。 */
function newestProtectedImageSlots(
  messages: Message[],
  lastSent: readonly { dataUrl: string }[] | null,
): Set<string> {
  const wanted = new Set<string>();
  for (const l of lastSent ?? []) {
    if (l.dataUrl) wanted.add(l.dataUrl);
  }
  const protectedSlots = new Set<string>();
  if (wanted.size === 0) return protectedSlots;
  for (let i = messages.length - 1; i >= 0 && wanted.size > 0; i--) {
    const m = messages[i]!;
    for (let j = 0; j < (m.retryImages ?? []).length; j++) {
      const img = m.retryImages![j]!;
      if (img.dataUrl && wanted.has(img.dataUrl)) {
        protectedSlots.add(`${i}:r:${j}`);
        wanted.delete(img.dataUrl);
      }
    }
    for (let j = 0; j < (m.images ?? []).length; j++) {
      const img = m.images![j]!;
      if (img.dataUrl && wanted.has(img.dataUrl)) {
        protectedSlots.add(`${i}:i:${j}`);
        wanted.delete(img.dataUrl);
      }
    }
  }
  return protectedSlots;
}

/** 计算淘汰计划(纯函数,不落地):
 *  - oldestFirst 按消息数组顺序(旧 → 新);
 *  - 每个受保护 dataUrl 仅最新一份消息内引用受保护(同 dataUrl 的
 *    历史副本仍可淘汰),受保护图片本身按图粒度跳过;
 *  - 按图粒度累计 freedBytes,达到 deficit 即停(不多淘汰);
 *  - 不足缺口返回 freedBytes < deficit,调用方决定拒绝。 */
export function planImageEvictions(
  messages: Message[],
  lastSent: readonly { dataUrl: string }[] | null,
  deficit: number,
): ImageEvictionPlan {
  const protectedSlots = newestProtectedImageSlots(messages, lastSent);
  const evictions: ImageEviction[] = [];
  let freedBytes = 0;
  for (let mi = 0; mi < messages.length; mi++) {
    if (freedBytes >= deficit) break;
    const m = messages[mi]!;
    const images = m.images;
    const retryImages = m.retryImages ?? [];
    if ((!images || images.length === 0) && retryImages.length === 0) continue;
    const next: MessageImage[] = [];
    let changed = false;
    for (let ii = 0; ii < (images ?? []).length; ii++) {
      const img = images![ii]!;
      if (protectedSlots.has(`${mi}:i:${ii}`)) {
        next.push(img);
        continue;
      }
      if (freedBytes < deficit && img.dataUrl) {
        freedBytes += img.dataUrl.length;
        next.push({ ...img, dataUrl: undefined });
        changed = true;
      } else {
        next.push(img);
      }
    }
    // 重试快照整条淘汰;含最新受保护引用的快照不动(在途 / 待重试源)。
    let nextRetryImages = retryImages;
    if (
      freedBytes < deficit &&
      retryImages.length > 0 &&
      !retryImages.some((_, ri) => protectedSlots.has(`${mi}:r:${ri}`))
    ) {
      freedBytes += retryImages.reduce(
        (sum, img) => sum + imageDataUrlBytes(img.dataUrl),
        0,
      );
      nextRetryImages = [];
      changed = true;
    }
    if (changed) {
      evictions.push({
        messageId: m.id,
        ...(images ? { images: next } : {}),
        ...(nextRetryImages !== retryImages ? { retryImages: nextRetryImages } : {}),
      });
    }
  }
  return { evictions, freedBytes };
}

export type ImageBudgetVerdict =
  | { ok: true; freedBytes: number }
  | { ok: false; reason: "budget_exceeded" };

function applyImageEvictionPlan(plan: ImageEvictionPlan): void {
  const { updateMessage } = useStore.getState();
  for (const e of plan.evictions) {
    updateMessage(e.messageId, {
      ...(e.images ? { images: e.images } : {}),
      ...(e.retryImages ? { retryImages: e.retryImages } : {}),
    });
  }
}

function enforceImageBudgetBytes(
  incomingBytes: number,
  pending: readonly { dataUrl: string }[],
  lastSent: readonly { dataUrl: string }[] | null = getLastSentImages(),
): ImageBudgetVerdict {
  const budget = currentImageBudget();
  const messages = useStore.getState().messages;
  const current = accountLiveImageBytes({ messages, pending, lastSent }) + reservedImageBytes;
  const deficit = current + incomingBytes - budget;
  if (deficit <= 0) return { ok: true, freedBytes: 0 };

  const plan = planImageEvictions(messages, lastSent, deficit);
  if (plan.freedBytes < deficit) {
    return { ok: false, reason: "budget_exceeded" };
  }
  applyImageEvictionPlan(plan);
  return { ok: true, freedBytes: plan.freedBytes };
}

/** 粘贴入口的预算闸(Composer 接线):
 *  - 账内 → { ok: true, freedBytes: 0 },零副作用;
 *  - 越界 → 先 plan 后 apply:凑得够则淘汰最旧合格 payload 返回
 *    { ok: true, freedBytes };凑不够返回 budget_exceeded 且**不落地**
 *    任何淘汰(零副作用拒绝)。
 *  pending(Composer 草稿)计入账、永不被淘汰;lastSentImages 保护源按
 *  每个 dataUrl 的最新一份消息内引用判定。 */
export function enforceImageBudget(
  incoming: { dataUrl: string },
  pending: readonly { dataUrl: string }[],
): ImageBudgetVerdict {
  return enforceImageBudgetBytes(incoming.dataUrl.length, pending);
}

/** 非粘贴的图片引用新增入口(发送写消息、重试、错误横幅挂 retryImages):
 *  把即将进入 store 的整组图片按「已计入账目」做同口径 plan-then-apply。
 *  凑不够缺口返回 budget_exceeded 且零副作用,调用方不落这笔新增引用。 */
export function enforceImageBudgetForAddition(
  images: readonly { dataUrl: string }[],
  lastSent: readonly { dataUrl: string }[] | null = getLastSentImages(),
): ImageBudgetVerdict {
  const draft = pendingImageDraft;
  // 即使 Composer submit 的 images 与草稿是同一数组，交接窗口里草稿尚未
  // 清空、lastSent 已写入、新消息即将写入，三份引用同时存在:必须全计，
  // 不能按对象身份去重。
  const pending = [...draft, ...images];
  return enforceImageBudgetBytes(0, pending, lastSent);
}
