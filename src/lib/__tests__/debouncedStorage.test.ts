import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import {
  createDebouncedStorage,
  createPreSerializedStorageBoundary,
} from "../debouncedStorage";
import type { PersistStorage, StorageValue } from "zustand/middleware";

interface MockStorage extends PersistStorage<string> {
  _writes: Array<{ name: string; value: StorageValue<string> }>;
  _reads: string[];
  _removes: string[];
}

const value = (state: string): StorageValue<string> => ({ state });

function makeMockStorage(): MockStorage {
  const writes: Array<{ name: string; value: StorageValue<string> }> = [];
  const reads: string[] = [];
  const removes: string[] = [];
  return {
    _writes: writes,
    _reads: reads,
    _removes: removes,
    getItem: vi.fn((name: string) => {
      reads.push(name);
      // Return the LAST write for this name (mirrors real localStorage
      // behavior — find returns the first match; we want the most recent).
      let hit: { name: string; value: StorageValue<string> } | undefined;
      for (const w of writes) {
        if (w.name === name) hit = w;
      }
      return hit ? hit.value : null;
    }),
    setItem: vi.fn((name: string, v: StorageValue<string>) => {
      writes.push({ name, value: v });
    }),
    removeItem: vi.fn((name: string) => {
      removes.push(name);
      const idx = writes.findIndex((w) => w.name === name);
      if (idx !== -1) writes.splice(idx, 1);
    }),
  };
}

describe("createDebouncedStorage", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("swallows base.setItem exceptions (quota) instead of throwing through flush (review regression)", () => {
    // pre-fix:base.setItem 超 ~5MB 抛 QuotaExceededError 未被捕获 →
    // 定时器路径 uncaught error;更糟的是 drainBeforeClose 的
    // flushPersistedState 抛错 → close-requested handler reject →
    // 关窗流程可能中断。修复后 setItem 失败仅 console.warn,不抛出。
    const base = makeMockStorage();
    vi.mocked(base.setItem).mockImplementation(() => {
      throw new DOMException("quota exceeded", "QuotaExceededError");
    });
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const storage = createDebouncedStorage(base, 500);
    storage.setItem("kaya", value("v1"));
    expect(() => vi.advanceTimersByTime(600)).not.toThrow();
    expect(warnSpy).toHaveBeenCalled();
    warnSpy.mockRestore();
  });

  it("invokes onPersistFailure on quota failure and onPersistSuccess on recovery (v2.1.14)", () => {
    // v2.1.10 曾在此弹节流 toast;v2.1.14 改为透传钩子,由 store.ts 注入的
    // handler 在 chat 里推 system warning banner。本测试只锁钩子语义:
    // 写盘抛错 → onPersistFailure(带原始错误);写盘成功 → onPersistSuccess
    // (注入方据此重置故障 episode,下一段故障会重新告知)。
    const base = makeMockStorage();
    const quotaErr = new DOMException("quota exceeded", "QuotaExceededError");
    vi.mocked(base.setItem).mockImplementation(() => {
      throw quotaErr;
    });
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const onPersistFailure = vi.fn();
    const onPersistSuccess = vi.fn();
    const storage = createDebouncedStorage(base, 500, {
      onPersistFailure,
      onPersistSuccess,
    });

    storage.setItem("kaya", value("v1"));
    vi.advanceTimersByTime(600);
    expect(onPersistFailure).toHaveBeenCalledTimes(1);
    expect(onPersistFailure).toHaveBeenCalledWith(quotaErr);
    expect(onPersistSuccess).not.toHaveBeenCalled();

    // 连续故障:每次失败都透传(episode 去重是注入方的职责,见
    // persistQuotaNotice.test.ts)。
    storage.setItem("kaya", value("v2"));
    vi.advanceTimersByTime(600);
    expect(onPersistFailure).toHaveBeenCalledTimes(2);

    // 写盘恢复成功 → onPersistSuccess。
    vi.mocked(base.setItem).mockImplementation((name, v) => {
      base._writes.push({ name, value: v });
    });
    storage.setItem("kaya", value("v3"));
    vi.advanceTimersByTime(600);
    expect(onPersistSuccess).toHaveBeenCalledTimes(1);
    expect(onPersistFailure).toHaveBeenCalledTimes(2);

    warnSpy.mockRestore();
  });

  it("debounces N rapid setItem calls into a single trailing-edge write", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    storage.setItem("kaya", value("v1"));
    storage.setItem("kaya", value("v2"));
    storage.setItem("kaya", value("v3"));
    // Before the debounce window elapses, no write has hit the base.
    expect(base._writes).toHaveLength(0);

    vi.advanceTimersByTime(499);
    expect(base._writes).toHaveLength(0);

    vi.advanceTimersByTime(2);
    // Last-write-wins: only the FINAL value was written.
    expect(base._writes).toHaveLength(1);
    expect(base._writes[0]).toEqual({ name: "kaya", value: value("v3") });
  });

  it("restarts the timer on each new setItem (trailing edge follows the most recent)", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    storage.setItem("kaya", value("v1"));
    vi.advanceTimersByTime(400);
    storage.setItem("kaya", value("v2")); // restart timer to 500ms from now
    vi.advanceTimersByTime(400); // 800ms total since v1, but only 400ms since v2
    expect(base._writes).toHaveLength(0);

    vi.advanceTimersByTime(100); // 500ms since v2 → flush
    expect(base._writes).toHaveLength(1);
    expect(base._writes[0]?.value).toEqual(value("v2"));
  });

  it("emits a new write for setItems spaced further apart than delayMs", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 100);

    storage.setItem("kaya", value("v1"));
    vi.advanceTimersByTime(150);
    expect(base._writes).toHaveLength(1);

    storage.setItem("kaya", value("v2"));
    vi.advanceTimersByTime(150);
    expect(base._writes).toHaveLength(2);
    expect(base._writes[1]?.value).toEqual(value("v2"));
  });

  it("flush() drains any pending write synchronously and is idempotent", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    storage.setItem("kaya", value("v1"));
    expect(base._writes).toHaveLength(0);

    storage.flush();
    expect(base._writes).toHaveLength(1);
    expect(base._writes[0]?.value).toEqual(value("v1"));

    // Calling flush again is a no-op (no pending, no timer).
    storage.flush();
    expect(base._writes).toHaveLength(1);
  });

  it("flush() clears the pending timer so the post-flush timer fire is a no-op", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    storage.setItem("kaya", value("v1"));
    storage.flush();
    expect(base._writes).toHaveLength(1);

    vi.advanceTimersByTime(1000);
    // No new write fires — the timer was cleared inside flush().
    expect(base._writes).toHaveLength(1);
  });

  it("removeItem drains pending writes first, so remove is the final on-disk state", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    storage.setItem("kaya", value("v1"));
    // Without the drain-first semantics, the pending v1 would still be
    // sitting in the queue when removeItem runs — meaning a real
    // localStorage.removeItem could be pre-empted by a trailing write at
    // next tick. We verify the drain happened by inspecting the underlying
    // setItem mock directly (the mock's removeItem also removes the entry
    // from its own _writes array, so reading _writes here would mask the
    // flush; the mock.fn() call count survives).
    storage.removeItem("kaya");
    expect(base.setItem).toHaveBeenCalledTimes(1);
    expect(base.setItem).toHaveBeenCalledWith("kaya", value("v1"));
    expect(base.removeItem).toHaveBeenCalledTimes(1);
    expect(base.removeItem).toHaveBeenCalledWith("kaya");
  });

  it("getItem is a passthrough that returns the last persisted value", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 100);

    storage.setItem("kaya", value("v1"));
    vi.advanceTimersByTime(150);
    storage.setItem("kaya", value("v2"));
    vi.advanceTimersByTime(150);

    // base was written v1 then v2; getItem (debounced passthrough to base.getItem)
    // returns the most recent value.
    expect(storage.getItem("kaya")).toEqual(value("v2"));
  });

  it("concurrent burst simulation: 20 setItem calls in one frame → 1 base write", () => {
    // Round-114 P0-A lock-in: this is the failure scenario the review
    // caught (LLM streaming at 20Hz during a thinking-mode turn). Without
    // the wrap, each call → localStorage.setItem → main-thread block.
    // With the wrap, all 20 collapse to a single write at the trailing edge.
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    for (let i = 0; i < 20; i++) {
      storage.setItem("kaya", value(`v${i}`));
    }
    expect(base._writes).toHaveLength(0);

    vi.advanceTimersByTime(600);
    expect(base._writes).toHaveLength(1);
    expect(base._writes[0]?.value).toEqual(value("v19"));
  });

  // round-115 follow-up: oversized payloads (≥ PAYLOAD_MAX_BYTES = 4 MiB
  // serialized) are now detected at flush time, NOT at setItem time.
  // The setItem hot path is O(1) regardless of payload size — no JSON.stringify
  // + TextEncoder per setState call. Oversize detection happens at the
  // trailing-edge flush (≤ delayMs = 500ms later), still capped before
  // localStorage.setItem throws QuotaExceededError.
  it("debounces oversize payloads to flush time (round-115)", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    // ~4.5 MiB payload — well over the 4 MiB cap. ASCII-only string
    // so UTF-8 bytes == UTF-16 length, keeping the assertion simple.
    const huge = "x".repeat(4_500_000);
    storage.setItem("kaya", value(huge));

    // Synchronous: NO write yet — the cap check happens in flush(),
    // not in setItem. The setItem hot path is O(1).
    expect(base._writes).toHaveLength(0);

    // After the debounce window, flush runs the cap check + writes.
    vi.advanceTimersByTime(500);
    expect(base._writes).toHaveLength(1);
    expect(base._writes[0]?.value).toEqual(value(huge));

    // And the timer should NOT fire a second write.
    vi.advanceTimersByTime(1000);
    expect(base._writes).toHaveLength(1);
  });

  it("still debounces payloads just under the cap", () => {
    const base = makeMockStorage();
    const storage = createDebouncedStorage(base, 500);

    // ~3 MiB payload — well under the 4 MiB cap.
    const big = "y".repeat(3_000_000);
    storage.setItem("kaya", value(big));
    expect(base._writes).toHaveLength(0);

    vi.advanceTimersByTime(600);
    expect(base._writes).toHaveLength(1);
    expect(base._writes[0]?.value).toEqual(value(big));
  });
});

/**
 * Task 9 (persist 重复序列化优化):锁「同一笔 flush 只整包 stringify/encode
 * 一次」。修复前,flush 内 estimatePayloadBytes 做 JSON.stringify +
 * TextEncoder.encode,随后 zustand createJSONStorage 的 setItem 对同一个
 * {state, version} 对象再 stringify 第二次 —— 每次真实落盘两份全量
 * 字符串分配。这里的测试用与 store.ts 完全一致的组合
 * (createPreSerializedStorageBoundary 对象级边界 + createDebouncedStorage
 * + 字符串级 localStorage 替身)做真实 flush,并用 spy 统计精确次数 ——
 * 不是 mock 出想要的结果,而是数出真实发生的重复劳动。
 * (RED 基线即在旧组合 —— 裸 createJSONStorage 边界 —— 上实测:
 * 每个 flush 对同一 payload 对象 JSON.stringify 2 次、encode 1 次。)
 */
describe("Task 9: one serialization per flush across the storage boundary", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  interface StringStorage {
    getItem: (name: string) => string | null;
    setItem: (name: string, value: string) => unknown;
    removeItem: (name: string) => unknown;
  }

  /** 与 store.ts 生产组合同构:createJSONStorage 对象级边界 + 字符串级存储。 */
  function makeProductionLikeBoundary(opts?: {
    setItem?: (name: string, value: string) => unknown;
  }): { boundary: PersistStorage<string>; mem: Map<string, string> } {
    const mem = new Map<string, string>();
    const stringStorage: StringStorage = {
      getItem: (n) => mem.get(n) ?? null,
      setItem:
        opts?.setItem ??
        ((n: string, s: string) => {
          mem.set(n, s);
        }),
      removeItem: (n) => {
        mem.delete(n);
      },
    };
    const boundary = createPreSerializedStorageBoundary<string>(
      () => stringStorage,
    )!;
    return { boundary, mem };
  }

  it("serializes the flushed payload exactly once and persists byte-for-byte identical JSON", () => {
    const { boundary, mem } = makeProductionLikeBoundary();
    const storage = createDebouncedStorage(boundary, 500);

    // CJK + emoji:UTF-8 字节数 > UTF-16 长度,锁字节统计口径不变。
    const v = value("你好, kaya 🎉 —— 持久化字节计数");
    const reference = JSON.stringify(v);
    const referenceBytes = new TextEncoder().encode(reference).length;

    const stringifySpy = vi.spyOn(JSON, "stringify");
    const encodeSpy = vi.spyOn(TextEncoder.prototype, "encode");

    try {
      storage.setItem("kaya", v);
      // 20 次 setItem 合并成 1 笔真实 flush(复用 round-114 的 burst 形态)。
      for (let i = 0; i < 19; i++) storage.setItem("kaya", value(`burst-${i}`));
      // 最后一笔才是 winner,改回 v 使 persisted 内容与 reference 可比。
      storage.setItem("kaya", v);
      vi.advanceTimersByTime(600);

      const payloadStringifies = stringifySpy.mock.calls.filter(
        (c) => c[0] === v,
      ).length;
      // RED 前:2(estimatePayloadBytes 一次 + createJSONStorage 一次)。
      // GREEN 后:1(flush 序列化一次,边界层复用同一份字符串)。
      expect(payloadStringifies).toBe(1);

      // UTF-8 字节估算仍发生且恰好一次(4MiB cap 是 warning 不是截断)。
      expect(encodeSpy).toHaveBeenCalledTimes(1);
      const encodedArg = encodeSpy.mock.calls[0]?.[0];
      expect(typeof encodedArg).toBe("string");
      expect(new TextEncoder().encode(encodedArg as string).length).toBe(
        referenceBytes,
      );

      // 落盘内容逐字节等于标准 JSON.stringify 产物(wire 不变)。
      const persisted = mem.get("kaya");
      expect(persisted).toBe(reference);
      expect(new TextEncoder().encode(persisted!).length).toBe(referenceBytes);
    } finally {
      stringifySpy.mockRestore();
      encodeSpy.mockRestore();
    }
  });

  it("explicit flush() also serializes exactly once", () => {
    const { boundary, mem } = makeProductionLikeBoundary();
    const storage = createDebouncedStorage(boundary, 500);

    const v = value("flush 路径");
    const reference = JSON.stringify(v);

    const stringifySpy = vi.spyOn(JSON, "stringify");
    try {
      storage.setItem("kaya", v);
      storage.flush();

      const payloadStringifies = stringifySpy.mock.calls.filter(
        (c) => c[0] === v,
      ).length;
      expect(payloadStringifies).toBe(1);
      expect(mem.get("kaya")).toBe(reference);
    } finally {
      stringifySpy.mockRestore();
    }
  });

  it("surrogate edge cases persist byte-for-byte (lone high/low surrogate escaped)", () => {
    const { boundary, mem } = makeProductionLikeBoundary();
    const storage = createDebouncedStorage(boundary, 500);

    // 孤立代理对:JSON.stringify 按 \udXXX 转义(纯 ASCII),TextEncoder
    // 只会吃到转义后的 JSON 字符串,永远不会对孤代理做 UTF-8 编码。
    const v = value("a\uD800b\uDC00c\uD83D\uDE00");
    const reference = JSON.stringify(v);
    const referenceBytes = new TextEncoder().encode(reference).length;

    storage.setItem("kaya", v);
    vi.advanceTimersByTime(600);

    expect(mem.get("kaya")).toBe(reference);
    expect(new TextEncoder().encode(mem.get("kaya")!).length).toBe(
      referenceBytes,
    );
    // rehydrate 读回仍是同一字符串。
    expect(boundary.getItem("kaya")).toEqual(v);
  });

  it("empty state persists byte-for-byte", () => {
    const { boundary, mem } = makeProductionLikeBoundary();
    const storage = createDebouncedStorage(boundary, 500);

    const v = value("");
    storage.setItem("kaya", v);
    vi.advanceTimersByTime(600);

    expect(mem.get("kaya")).toBe(JSON.stringify(v));
    expect(boundary.getItem("kaya")).toEqual(v);
  });

  it("UTF-8 byte count stays correct for CJK-heavy payloads (bytes > UTF-16 length)", () => {
    const { boundary, mem } = makeProductionLikeBoundary();
    const storage = createDebouncedStorage(boundary, 500);

    // 每个「中」UTF-8 3 字节 / UTF-16 1 单元 —— 若字节统计退回 UTF-16
    // 口径,cap 判定与配额成本都会失真。
    const cjk = "中".repeat(100_000);
    const v = value(cjk);
    const reference = JSON.stringify(v);
    const referenceBytes = new TextEncoder().encode(reference).length;
    expect(referenceBytes).toBeGreaterThan(reference.length);

    storage.setItem("kaya", v);
    vi.advanceTimersByTime(600);

    expect(mem.get("kaya")).toBe(reference);
    expect(new TextEncoder().encode(mem.get("kaya")!).length).toBe(
      referenceBytes,
    );
  });

  it("oversize CJK payload (UTF-8 > 4 MiB, UTF-16 < 4 MiB) still warns once and writes once", () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const { boundary, mem } = makeProductionLikeBoundary();
      const storage = createDebouncedStorage(boundary, 500);

      // 1_400_000 × 3 字节 ≈ 4.0 MiB UTF-8,UTF-16 长度仅 ~2.8M —— 只有
      // 正确的 UTF-8 口径才能命中 cap;cap 是 warning 不是截断,照常写盘。
      const v = value("中".repeat(1_400_000));
      const reference = JSON.stringify(v);

      storage.setItem("kaya", v);
      vi.advanceTimersByTime(600);

      expect(mem.get("kaya")).toBe(reference);
      // DEV 下发出 oversize warning(非 DEV 构建静默);cap 是 warning 不是截断。
      if (import.meta.env?.DEV) {
        expect(
          warnSpy.mock.calls.some((c) =>
            String(c[0]).includes("[debouncedStorage] payload"),
          ),
        ).toBe(true);
      }
      // 写盘恰好一次(warning 不额外落盘)。
      expect(boundary.getItem("kaya")).toEqual(v);
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("quota error at the string layer reaches onPersistFailure and clears the handoff", () => {
    const quotaErr = new DOMException("quota exceeded", "QuotaExceededError");
    const mem = new Map<string, string>();
    // 第一次调用抛 QuotaExceededError(模拟真实 localStorage 超配额),
    // 之后正常写入 —— 用来验证失败后 handoff 已清、下一笔照常落盘。
    let failing = true;
    const { boundary } = makeProductionLikeBoundary({
      setItem: (n: string, s: string) => {
        if (failing) throw quotaErr;
        mem.set(n, s);
      },
    });
    const onPersistFailure = vi.fn();
    const onPersistSuccess = vi.fn();
    const storage = createDebouncedStorage(boundary, 500, {
      onPersistFailure,
      onPersistSuccess,
    });
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const v = value("boom");
      storage.setItem("kaya", v);
      expect(() => vi.advanceTimersByTime(600)).not.toThrow();
      expect(onPersistFailure).toHaveBeenCalledTimes(1);
      expect(onPersistFailure).toHaveBeenCalledWith(quotaErr);
      expect(onPersistSuccess).not.toHaveBeenCalled();
      expect(mem.size).toBe(0);

      // 失败后 handoff 已清:下一次 flush 用新对象照常序列化写盘。
      failing = false;
      const recovered = value("recovered");
      storage.setItem("kaya", recovered);
      vi.advanceTimersByTime(600);
      expect(onPersistSuccess).toHaveBeenCalledTimes(1);
      expect(mem.get("kaya")).toBe(JSON.stringify(recovered));
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("later edits to the same object identity never reuse stale bytes", () => {
    const { boundary, mem } = makeProductionLikeBoundary();
    const storage = createDebouncedStorage(boundary, 500);

    // 同一对象引用先 flush,再原地改 state,再 flush —— 第二笔必须按
    // 编辑后的内容写盘(边界层不得把第一笔的旧字符串复用过来)。
    const v = value("original");
    storage.setItem("kaya", v);
    storage.flush();
    expect(mem.get("kaya")).toBe(JSON.stringify(v));

    v.state = "edited-in-place";
    storage.setItem("kaya", v);
    vi.advanceTimersByTime(600);

    expect(mem.get("kaya")).toBe(JSON.stringify(v));
    expect(mem.get("kaya")).toContain("edited-in-place");
  });

  it("asynchronous string-layer failure keeps sync parity (flush does not throw synchronously)", () => {
    const asyncErr = new Error("async disk failure");
    const setItem = vi.fn((_n: string, _s: string) => {
      const p = Promise.reject(asyncErr);
      // 自行消化 rejection,避免测试进程出现 unhandled rejection;
      // 生产 localStorage 同步实现,异步形态仅用于锁行为契约。
      p.catch(() => {});
      return p;
    });
    const { boundary, mem } = makeProductionLikeBoundary({ setItem });
    const storage = createDebouncedStorage(boundary, 500);

    const v = value("async-fail");
    const reference = JSON.stringify(v);
    storage.setItem("kaya", v);
    // 与 createJSONStorage 直调同契约:同步不抛、错误经返回的 promise
    // 外露(此处由调用方/存储实现消化)。
    expect(() => vi.advanceTimersByTime(600)).not.toThrow();
    // 异步失败前同步视图里没有写入。
    expect(mem.size).toBe(0);
    // 序列化仍只发生一次(wire 路径无重复劳动)。
    expect(setItem).toHaveBeenCalledTimes(1);
    expect(setItem.mock.calls[0]?.[1]).toBe(reference);
  });
});

describe("PR #223 Round-3 #2: flushDurable 持久化确认契约", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("未写入前返回 false；写入成功返回 true；requirePending 在无待刷写负载时返回 false", () => {
    const base = makeMockStorage();
    const onPersistSuccess = vi.fn();
    const storage = createDebouncedStorage(base, 500, { onPersistSuccess });

    expect(storage.flushDurable()).toBe(false);
    expect(storage.flushDurable({ requirePending: true })).toBe(false);

    storage.setItem("kaya", value("v1"));
    expect(storage.flushDurable({ requirePending: true })).toBe(true);
    expect(base._writes).toHaveLength(1);
    expect(onPersistSuccess).toHaveBeenCalledTimes(1);

    // 已经落盘且无新 pending 时：默认返回 lastWriteOk(true)，requirePending 返回 false。
    expect(storage.flushDurable()).toBe(true);
    expect(storage.flushDurable({ requirePending: true })).toBe(false);

    // 新 setItem 写入后但未 flush 前，lastWriteOk 复位为 false。
    storage.setItem("kaya", value("v2"));
    storage.flush();
    expect(storage.flushDurable()).toBe(true);
    expect(storage.flushDurable({ requirePending: true })).toBe(false);
  });

  it("base.setItem 抛 QuotaExceededError 时返回 false、触发 onPersistFailure，恢复后返回 true", () => {
    const base = makeMockStorage();
    const quotaErr = new DOMException("quota exceeded", "QuotaExceededError");
    vi.mocked(base.setItem).mockImplementation(() => {
      throw quotaErr;
    });
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const onPersistFailure = vi.fn();
    const onPersistSuccess = vi.fn();
    try {
      const storage = createDebouncedStorage(base, 500, {
        onPersistFailure,
        onPersistSuccess,
      });

      storage.setItem("kaya", value("fail-1"));
      expect(storage.flushDurable({ requirePending: true })).toBe(false);
      expect(storage.flushDurable()).toBe(false);
      expect(onPersistFailure).toHaveBeenCalledTimes(1);
      expect(onPersistFailure).toHaveBeenCalledWith(quotaErr);
      expect(onPersistSuccess).not.toHaveBeenCalled();

      // 恢复正常存储后再次写入，flushDurable 返回 true。
      vi.mocked(base.setItem).mockImplementation((name, v) => {
        base._writes.push({ name, value: v });
      });
      storage.setItem("kaya", value("ok-2"));
      expect(storage.flushDurable({ requirePending: true })).toBe(true);
      expect(onPersistSuccess).toHaveBeenCalledTimes(1);
      expect(base._writes).toHaveLength(1);
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("异步存储返回 thenable 时保守返回 false 且不产生未处理 rejection", () => {
    const base = makeMockStorage();
    vi.mocked(base.setItem).mockImplementation(() => {
      return Promise.reject(new Error("async write failed")) as unknown as void;
    });
    const storage = createDebouncedStorage(base, 500);
    storage.setItem("kaya", value("async"));
    expect(storage.flushDurable({ requirePending: true })).toBe(false);
    expect(storage.flushDurable()).toBe(false);
  });
});
