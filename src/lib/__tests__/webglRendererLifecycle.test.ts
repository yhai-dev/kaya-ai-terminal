// T5(mem-leak):隐藏 renderer 预算与回收 —— webglRendererLifecycle 模块单测。
//
// 契约(src/lib/webglRendererLifecycle.ts):
//   - RECYCLE_GRACE_MS 内 hidden pane 保留 renderer;show 取消回收,零 dispose。
//   - grace 到期 → 该 pane 被回收(disposeRenderer 恰好一次,幂等)。
//   - 任意时刻「隐藏且持有 renderer」(hot hidden)总数 ≤ HOT_HIDDEN_RENDERER_BUDGET;
//     超出时按最近可见 LRU 立即回收,不等 grace。
//   - detach 取消挂起 grace;disposeRenderer 抛错不得破坏注册表计数。
//
// 这里用 fake timers + 记录型 disposeRenderer,不涉组件/xterm。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import {
  RECYCLE_GRACE_MS,
  HOT_HIDDEN_RENDERER_BUDGET,
  attachRenderer,
  notifyRendererHidden,
  notifyRendererVisible,
  detachRenderer,
  getHiddenRendererStats,
  __resetRendererLifecycleForTests,
} from "../webglRendererLifecycle";

interface FakeEntry {
  key: string;
  disposes: number;
  reasons: string[];
  dispose: (reason: "grace-expired" | "hidden-budget") => void;
}

function makeEntry(key: string): FakeEntry {
  const e: FakeEntry = {
    key,
    disposes: 0,
    reasons: [],
    dispose: (reason) => {
      e.disposes += 1;
      e.reasons.push(reason);
    },
  };
  return e;
}

function attach(key: string): FakeEntry {
  const e = makeEntry(key);
  attachRenderer(key, { disposeRenderer: e.dispose });
  return e;
}

beforeEach(() => {
  vi.useFakeTimers();
  __resetRendererLifecycleForTests();
});

afterEach(() => {
  __resetRendererLifecycleForTests();
  vi.useRealTimers();
});

describe("webglRendererLifecycle — grace 与回收", () => {
  it("grace 内 show 取消回收:零 dispose", () => {
    const a = attach("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS - 1);
    notifyRendererVisible("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS * 2);
    expect(a.disposes).toBe(0);
    expect(getHiddenRendererStats().hotHidden).toBe(0);
  });

  it("grace 到期恰好回收一次(即使它是唯一隐藏 pane)", () => {
    const a = attach("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS);
    expect(a.disposes).toBe(1);
    vi.advanceTimersByTime(RECYCLE_GRACE_MS * 3);
    expect(a.disposes).toBe(1); // 幂等,不会重复 dispose
    expect(getHiddenRendererStats().hotHidden).toBe(0);
  });

  it("回收后再次 show→hide 重开一轮 grace", () => {
    const a = attach("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS);
    expect(a.disposes).toBe(1);
    notifyRendererVisible("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS - 1);
    expect(a.disposes).toBe(1);
    vi.advanceTimersByTime(1);
    expect(a.disposes).toBe(2);
  });
});

describe("webglRendererLifecycle — 热预算与 LRU", () => {
  it("第 3 个 hidden 立即按 LRU 回收最久未见的,不等 grace", () => {
    const a = attach("a");
    const b = attach("b");
    const c = attach("c");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(1000);
    notifyRendererHidden("b");
    vi.advanceTimersByTime(1000);
    expect(a.disposes).toBe(0);
    expect(b.disposes).toBe(0);
    notifyRendererHidden("c");
    vi.advanceTimersByTime(1); // 0ms 预算 settle(同 commit 的 show/hide 先落定)
    // 超出预算:LRU = a(最早 hidden),立即回收
    expect(a.disposes).toBe(1);
    expect(b.disposes).toBe(0);
    expect(c.disposes).toBe(0);
    expect(getHiddenRendererStats().hotHidden).toBe(HOT_HIDDEN_RENDERER_BUDGET);
    // a 已回收,不再重复;其余 grace 到期各自回收一次
    vi.advanceTimersByTime(RECYCLE_GRACE_MS);
    expect(a.disposes).toBe(1);
    expect(b.disposes).toBe(1);
    expect(c.disposes).toBe(1);
  });

  it("show 重排 LRU:重新可见再隐藏的 pane 成为 MRU,不被陈旧驱逐", () => {
    const a = attach("a");
    const b = attach("b");
    const c = attach("c");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(1000);
    notifyRendererHidden("b");
    vi.advanceTimersByTime(1000);
    // a 短暂可见后重新隐藏 → a 拿到最新 LRU 序,b 变为最旧
    notifyRendererVisible("a");
    notifyRendererHidden("a");
    notifyRendererHidden("c");
    vi.advanceTimersByTime(1);
    expect(b.disposes).toBe(1); // 驱逐的是 b,不是刚活跃的 a
    expect(a.disposes).toBe(0);
    expect(c.disposes).toBe(0);
  });

  it("重复 hidden 通知不刷新 grace(只有真实 show→hide 才重开)", () => {
    const a = attach("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS - 1000);
    notifyRendererHidden("a"); // 重复:不得把 grace 再延 10s
    vi.advanceTimersByTime(1000);
    expect(a.disposes).toBe(1); // 若 grace 被刷新,此时应为 0
  });

  it("从未 hidden 的 pane 不受预算驱逐影响", () => {
    const a = attach("a");
    const v = attach("v");
    notifyRendererHidden("a");
    notifyRendererHidden("x-unknown"); // 未知 key 不炸
    for (let i = 0; i < 5; i++) {
      const k = `h${i}`;
      attach(k);
      notifyRendererHidden(k);
    }
    vi.advanceTimersByTime(1);
    expect(v.disposes).toBe(0); // 可见 pane 永不驱逐
    expect(a.disposes).toBe(1); // 最早的 hidden 被预算驱逐
  });
});

describe("webglRendererLifecycle — detach 与健壮性", () => {
  it("detach 取消挂起 grace:之后到点不得再 dispose", () => {
    const a = attach("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS / 2);
    detachRenderer("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS * 2);
    expect(a.disposes).toBe(0);
    expect(getHiddenRendererStats().tracked).toBe(0);
  });

  it("detach 幂等;重复 detach 不炸", () => {
    const a = attach("a");
    notifyRendererHidden("a");
    detachRenderer("a");
    detachRenderer("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS * 2);
    expect(a.disposes).toBe(0);
  });

  it("disposeRenderer 抛错不破坏注册表:其余条目照常回收,计数不腐", () => {
    const bad = makeEntry("bad");
    bad.dispose = () => {
      bad.disposes += 1;
      throw new Error("dispose exploded");
    };
    attachRenderer("bad", { disposeRenderer: bad.dispose });
    const a = attach("a");
    const b = attach("b");
    notifyRendererHidden("bad");
    notifyRendererHidden("a");
    notifyRendererHidden("b"); // 预算驱逐 LRU = bad,dispose 抛错
    vi.advanceTimersByTime(1);
    expect(bad.disposes).toBe(1);
    expect(getHiddenRendererStats().hotHidden).toBe(2);
    vi.advanceTimersByTime(RECYCLE_GRACE_MS);
    expect(a.disposes).toBe(1);
    expect(b.disposes).toBe(1);
    // bad 已标记回收,不会反复尝试
    expect(bad.disposes).toBe(1);
    expect(getHiddenRendererStats().hotHidden).toBe(0);
  });

  it("同一 key 重复 attach 先摘旧条目(不叠 grace)", () => {
    const a1 = attach("a");
    notifyRendererHidden("a");
    vi.advanceTimersByTime(1000);
    const a2 = attach("a"); // 替换
    vi.advanceTimersByTime(RECYCLE_GRACE_MS); // 旧 grace 应已随 detach 取消
    expect(a1.disposes).toBe(0); // 旧条目不再被驱动(其 dispose 属旧 addon)
    notifyRendererHidden("a");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS);
    expect(a2.disposes).toBe(1);
  });
});

describe("webglRendererLifecycle — 回收 reason(grace 到期 vs 预算驱逐)", () => {
  it("grace 到期传 \"grace-expired\";预算驱逐传 \"hidden-budget\"", () => {
    // 隐藏预算 2:先让 a/b 隐藏并保持热(grace 内),再隐藏 c 触发预算
    // 驱逐 LRU = a → "hidden-budget";随后 b/c 的 grace 到期 → "grace-expired"。
    const a = attach("a");
    const b = attach("b");
    const c = attach("c");
    notifyRendererHidden("a");
    notifyRendererHidden("b");
    vi.advanceTimersByTime(1); // 预算 settle:hot=2 ≤ 预算,零驱逐
    expect(a.disposes + b.disposes + c.disposes).toBe(0);
    notifyRendererHidden("c");
    vi.advanceTimersByTime(1); // 预算 enforce:hot=3 → 驱逐最旧 a
    expect(a.reasons).toEqual(["hidden-budget"]);
    expect(b.disposes).toBe(0);
    expect(c.disposes).toBe(0);
    vi.advanceTimersByTime(RECYCLE_GRACE_MS);
    expect(b.reasons).toEqual(["grace-expired"]);
    expect(c.reasons).toEqual(["grace-expired"]);
    // reason 是固定短串:不因 pane 身份或时间差异变化
    for (const e of [a, b, c]) {
      expect(e.reasons.every((r) => r === "grace-expired" || r === "hidden-budget")).toBe(true);
    }
  });

  it("可见 pane 永不被回收,因此永远不产生 reason", () => {
    const v = attach("v");
    vi.advanceTimersByTime(RECYCLE_GRACE_MS * 5);
    expect(v.reasons).toEqual([]);
  });
});
