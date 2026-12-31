// src/lib/webglRendererLifecycle.ts
//
// T5(mem-leak, 2026-11-12): 隐藏 WebGL renderer 的预算与回收。
//
// 背景(task-5-measurement):每个 tab 的 WebglAddon 各持一个 WebGL
// context;隐藏 tab 的 renderer/context/纹理此前永不回收,10 tab 约
// +100MB 级(WebContent ≈6.5MB/tab + GPU RSS ≈3.5MB/tab,小窗口下限
// 口径)。本模块给「隐藏但仍持有 renderer 的 pane」加预算:
//
//   - RECYCLE_GRACE_MS(10s):pane 隐藏后 renderer 保留 10s —— tab 快速
//     来回切换期间 show 零成本(零 dispose/reattach)。show 取消挂起的
//     回收。
//   - HOT_HIDDEN_RENDERER_BUDGET(2):任意时刻「隐藏且持有 renderer」的
//     总数 ≤ 2。再隐藏第 3 个时按最近可见 LRU 立即回收最旧的,不等它的
//     grace 到期。可见 pane(含 active tab 内全部分屏,以及 chat-focused
//     之外的所有可见 pane)从不进入候选集,永不被驱逐。
//   - grace 到期:该 pane 的 renderer 即被回收(稳态下隐藏 renderer 数
//     归零,预算只在 grace 窗口内约束并发隐藏数)。
//
// 所有权链(与 webglAtlasMaintenance 对齐):
//   - Terminal.tsx 拥有 WebglAddon 实例、atlas 维护注册
//     (registerWebglTerminal 返回的注销函数)与 context-loss 监听;
//   - 本模块只持有 registry、grace 计时器与 LRU 序,通过
//     entry.disposeRenderer 回调驱动回收,绝不直接碰 addon/GL;
//   - 回收 = 注销 atlas 维护 → cancel grace → 公开 WebglAddon.dispose()
//     (xterm 自动回落 DOM renderer);恢复可见 = Terminal 走既有激活
//     路径重建 addon 并 term.refresh(0, rows-1)。不用私有 addon/GL
//     API,不用 WEBGL_lose_context。xterm 实例 / PTY / parser 输出消费
//     完全不受本模块影响(隐藏期间输出照旧写入 buffer,DOM renderer 绘制)。
//
// 注意:可见性判定在 Terminal.tsx(isThisTabActive && viewMode !==
// "chat-focused"),本模块只消费通知,不理解 UI 语义。

/** 隐藏 renderer 保留时长:10s grace。 */
export const RECYCLE_GRACE_MS = 10_000;

/** 任意时刻「隐藏且持有 renderer」的并发上限。 */
export const HOT_HIDDEN_RENDERER_BUDGET = 2;

/** 回收原因:固定短串,零内容(只进诊断日志)。 */
export type HiddenRendererRecycleReason = "grace-expired" | "hidden-budget";

export interface HiddenRendererEntry {
  /**
   * 生命周期模块决定回收时调用(恰好一次语义,内部幂等)。
   * Terminal 实现:注销 atlas 维护注册 → 公开 WebglAddon.dispose()。
   * `reason` 由本模块精确告知(**不做时间差推断**):grace 到期 →
   * `"grace-expired"`;超出隐藏预算被 LRU 立即驱逐 → `"hidden-budget"`。
   * 抛错会被吞掉并留痕,不得破坏 registry 计数。
   */
  disposeRenderer: (reason: HiddenRendererRecycleReason) => void;
}

interface TrackedEntry {
  key: string;
  disposeRenderer: (reason: HiddenRendererRecycleReason) => void;
  /** 当前是否隐藏(最近一次通知的方向)。 */
  hidden: boolean;
  /** 已被回收(不再持有 GPU 资源),等待重新可见时重建。 */
  recycled: boolean;
  /** 挂起的 grace 计时器(null = 无)。 */
  graceTimer: number | null;
  /** LRU 序:每次可见性翻转递增,大 = 最近可见。不用墙钟时间,兼容 fake timers。 */
  lastVisibleSeq: number;
}

const entries = new Map<string, TrackedEntry>();

let visibleSeqCounter = 0;

/** 挂起的预算强制计时器(null = 无)。 */
let budgetTimer: number | null = null;

function cancelGrace(entry: TrackedEntry): void {
  if (entry.graceTimer !== null) {
    window.clearTimeout(entry.graceTimer);
    entry.graceTimer = null;
  }
}

function hotHiddenCount(): number {
  let n = 0;
  for (const e of entries.values()) {
    if (e.hidden && !e.recycled) n += 1;
  }
  return n;
}

function recycleEntry(entry: TrackedEntry, reason: HiddenRendererRecycleReason): void {
  if (entry.recycled) return;
  entry.recycled = true;
  cancelGrace(entry);
  try {
    entry.disposeRenderer(reason);
  } catch {
    /* dispose 异常不得破坏注册表;条目已标记回收,不会反复尝试 */
  }
}

/**
 * 预算强制:隐藏热 renderer 超预算时,按最近可见 LRU 立即回收
 * (不等 grace)。只取 hidden && !recycled 的条目,可见 pane 永不入围。
 */
function enforceBudget(): void {
  for (;;) {
    if (hotHiddenCount() <= HOT_HIDDEN_RENDERER_BUDGET) return;
    let victim: TrackedEntry | null = null;
    for (const e of entries.values()) {
      if (!e.hidden || e.recycled) continue;
      if (!victim || e.lastVisibleSeq < victim.lastVisibleSeq) victim = e;
    }
    if (!victim) return;
    recycleEntry(victim, "hidden-budget");
  }
}

/**
 * 0ms 后强制预算。为什么不一隐藏就同步驱逐:一次 React commit 里
 * 「旧 pane hide + 新 pane show」按组件序先 hide 后 show(切 tab 就是
 * 这种同帧组合),同步驱逐会把 settle 后其实可见的 pane 误判为超预算,
 * 造成每切一次 tab 就 dispose+reattach 一次的无意义抖动。推迟一个
 * macrotask 让同一 commit 的通知先 settle,再按最终状态驱逐 —— 对
 * 调用方仍是「立即」(0ms ≪ 10s grace,且先于下一次用户交互)。
 */
function scheduleBudgetEnforce(): void {
  if (budgetTimer !== null) return;
  budgetTimer = window.setTimeout(() => {
    budgetTimer = null;
    enforceBudget();
  }, 0);
}

/**
 * 注册一个持有 WebGL renderer 的 pane(默认视为可见)。
 * 重复 attach 同一 key 先摘旧条目(不叠 grace)。
 */
export function attachRenderer(key: string, entry: HiddenRendererEntry): void {
  detachRenderer(key);
  entries.set(key, {
    key,
    disposeRenderer: entry.disposeRenderer,
    hidden: false,
    recycled: false,
    graceTimer: null,
    lastVisibleSeq: ++visibleSeqCounter,
  });
}

/** pane 变为可见:取消挂起的回收(grace 内 show 零成本),刷新 LRU 序。 */
export function notifyRendererVisible(key: string): void {
  const e = entries.get(key);
  if (!e) return;
  e.hidden = false;
  e.recycled = false;
  e.lastVisibleSeq = ++visibleSeqCounter;
  cancelGrace(e);
}

/**
 * pane 变为隐藏:开 10s grace;超预算立即按 LRU 驱逐最旧的热 renderer。
 * 重复 hidden 通知是幂等 no-op(不刷新 grace —— 只有真实 show→hide
 * 才重开 grace,防止抖动路径意外续命)。
 */
export function notifyRendererHidden(key: string): void {
  const e = entries.get(key);
  if (!e || e.hidden) return;
  e.hidden = true;
  e.lastVisibleSeq = ++visibleSeqCounter;
  e.graceTimer = window.setTimeout(() => {
    e.graceTimer = null;
    recycleEntry(e, "grace-expired");
  }, RECYCLE_GRACE_MS);
  scheduleBudgetEnforce();
}

/** pane 卸载/关闭:取消挂起 grace,摘除 registry(恰好一次,幂等)。 */
export function detachRenderer(key: string): void {
  const e = entries.get(key);
  if (!e) return;
  cancelGrace(e);
  entries.delete(key);
}

/** 诊断/日志用:当前注册与热隐藏计数(零内容,仅数量)。 */
export function getHiddenRendererStats(): {
  tracked: number;
  hotHidden: number;
} {
  return { tracked: entries.size, hotHidden: hotHiddenCount() };
}

/** 测试用:registry 条目数。 */
export function __getTrackedCountForTests(): number {
  return entries.size;
}

/** 测试用:当前「隐藏且持有 renderer」数。 */
export function __getHotHiddenCountForTests(): number {
  return hotHiddenCount();
}

/** 测试用:取消全部计时器并清空 registry。 */
export function __resetRendererLifecycleForTests(): void {
  for (const e of entries.values()) cancelGrace(e);
  entries.clear();
  if (budgetTimer !== null) {
    window.clearTimeout(budgetTimer);
    budgetTimer = null;
  }
}
