// round-114 (P0-A perf fix): wrap zustand's `PersistStorage` so `setItem`
// is trailing-edge debounced. Without this, LLM streaming fires
// `appendToMessage` / `appendReasoning` at ~20Hz, each triggering a
// synchronous `localStorage.setItem` call (~360KB serialized state)
// that blocks the main thread for the duration.
//
// Background (verified by reading `node_modules/zustand/esm/middleware.mjs`
// lines 366-373):
//   const setItem = () => storage.setItem(options.name, { state, version });
//   api.setState = (state, replace) => {
//     savedSetState(state, replace);
//     return setItem();   // ← no debounce, sync per set()
//   };
//
// Trade-off: coalesces N rapid set() calls into 1 write at the trailing edge.
// A user-typed fast keypress flurry that ends with a set() within `delayMs`
// of the previous one survives fully (the last write wins, which is what
// persistence wants anyway). App close while a write is pending loses the
// trailing write, but production callers should call `flushPersistedState()`
// during app-quit hooks (App.tsx close intercept) to drain.

import type {
  PersistStorage,
  StateStorage,
  StorageValue,
} from "zustand/middleware";
import { createJSONStorage } from "zustand/middleware";

export interface DebouncedPersistStorage<S, R = unknown>
  extends PersistStorage<S, R> {
  /** Drain any pending write synchronously. Call from app-quit hooks. */
  flush(): void;
  /** 同步落盘并返回写入是否明确成功；requirePending 为 true 时无待刷写负载同样返回 false。 */
  flushDurable(opts?: { requirePending?: boolean }): boolean;
}

function isThenable(value: unknown): value is PromiseLike<unknown> {
  return (
    (typeof value === "object" || typeof value === "function") &&
    value !== null &&
    typeof (value as { then?: unknown }).then === "function"
  );
}

/**
 * v2.1.14:持久化成败回调。本模块保持通用、不直接感知 UI——
 * 配额写爆的用户告知方式(chat banner / toast)由注入方决定。
 * onPersistFailure 在 flush 写盘抛错(典型:QuotaExceededError)时调用;
 * onPersistSuccess 在写盘成功时调用(注入方据此重置「故障 episode」状态)。
 */
export interface DebouncedStorageHooks {
  onPersistFailure?: (err: unknown) => void;
  onPersistSuccess?: () => void;
}

// round-114 REV-8: cap the pending payload size so an unbounded
// write (corrupt state, runaway message array, etc.) cannot OOM
// the main thread by sitting in the closure-captured `pending`
// buffer until the debounce fires. The 4 MiB ceiling is below
// the localStorage ~5 MiB practical limit (browsers silently
// drop writes past 5 MiB with a QuotaExceededError) and well
// under the Rust `WRITE_HISTORY_MAX_BYTES = 10 MiB` cap on
// history IPC payloads (different layer — this is the TS
// localStorage write-behind cache, not the IPC payload).
//
// On overflow we SYNCHRONOUSLY flush instead of queueing — a
// big write that's about to hit disk anyway doesn't benefit
// from coalescing with smaller writes, and keeping it in the
// closure longer just amplifies memory pressure.
const PAYLOAD_MAX_BYTES = 4 * 1024 * 1024;

// ---- Task 9(persist 重复序列化优化)----
//
// 修复前,一次真实 flush 产生两份全量序列化:flush 内 estimatePayloadBytes
// 做 JSON.stringify + TextEncoder.encode(算 4MiB cap),随后 zustand
// createJSONStorage 的 setItem 对同一个 {state, version} 对象再
// JSON.stringify 一次才真正写盘 —— LLM 流式期间每 500ms 窗口浪费一份
// ~360KB 的 UTF-16 字符串分配。
//
// 修复:flush 只序列化一次,把刚算出的 JSON 字符串放进下面这个**一次性
// 交接 slot**(按对象引用精确匹配),由配套的对象级边界
// createPreSerializedStorageBoundary 在 setItem 里取走直接写字符串层。
// slot 在 finally 里兜底清空:取走即清 + flush 结束即清,既不会把旧字节
// 复用到后续编辑过的对象上(引用不匹配也不会命中),也不让
// 「原对象 + 序列化副本」的内存双份持有活过本次 flush 生命周期。
let preSerializedHandoff: { value: unknown; serialized: string } | null = null;

/**
 * 供对象级边界层取用与 `value` 同引用的一次性预序列化结果。
 * 命中即清(一次性);未命中返回 null,调用方须走常规序列化。
 */
export function takePreSerialized(value: unknown): string | null {
  const handoff = preSerializedHandoff;
  if (handoff && handoff.value === value) {
    preSerializedHandoff = null;
    return handoff.serialized;
  }
  return null;
}

/**
 * Task 9:createJSONStorage 的对象级等价边界,带「预序列化直写」能力。
 *
 * 标准 createJSONStorage 的 setItem 是
 * `storage.setItem(name, JSON.stringify(newValue))` —— 永远自己 stringify。
 * 与 createDebouncedStorage 配对时,flush 已经为了 4MiB cap 算过同一份
 * JSON,这里通过 takePreSerialized 按对象引用取走复用,一次 flush 只
 * 序列化一次;未命中(直接调用方、handoff 已清、跨 flush)时回落到
 * 标准 createJSONStorage 行为,wire 语义逐字节不变。
 *
 * getItem / removeItem / setItem 的签名与返回值契约与 createJSONStorage
 * 完全一致(同步存储返回 undefined,异步存储原样透出 thenable)。
 */
export function createPreSerializedStorageBoundary<S, R = unknown>(
  getStringStorage: () => StateStorage<R>,
): PersistStorage<S, unknown> | undefined {
  let stringStorage: StateStorage<R> | undefined;
  const json = createJSONStorage<S, R>(() => {
    stringStorage = getStringStorage();
    return stringStorage;
  });
  // 与 createJSONStorage 同契约:getStorage() 抛错时返回 undefined,
  // 由调用方决定回退(见 store.ts 的 no-op fallback)。
  if (!json) return undefined;
  return {
    getItem: json.getItem.bind(json),
    removeItem: json.removeItem.bind(json),
    setItem: ((name: string, value: StorageValue<S>) => {
      const pre = takePreSerialized(value);
      if (pre !== null && stringStorage) {
        return stringStorage.setItem(name, pre);
      }
      return json.setItem(name, value);
    }) as PersistStorage<S, unknown>["setItem"],
  };
}

export function createDebouncedStorage<S, R = unknown>(
  base: PersistStorage<S, R>,
  delayMs: number,
  hooks?: DebouncedStorageHooks,
): DebouncedPersistStorage<S, R> {
  // Last-write-wins: store only the most recent payload; newer calls
  // overwrite the pending write. Storage cost is O(1) regardless of N
  // batched set() calls.
  let pending: { name: string; value: StorageValue<S> } | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let lastWriteOk = false;

  const flushInternal = (opts?: { requirePending?: boolean }): boolean => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    if (!pending) {
      return opts?.requirePending ? false : lastWriteOk;
    }
    const { name, value } = pending;
    pending = null;
    // round-115 REV-8 follow-up: cap check moved from setItem
    // (where it ran per-call: JSON.stringify + TextEncoder on
    // every typing burst) to flush (where it runs ONCE per
    // coalesced batch). The setItem hot path is now O(1): a
    // single object assignment plus a setTimeout reset. The
    // oversize-payload case still flushes immediately via the
    // setTimeout at delayMs (≤ 500ms in production); we trade
    // ≤ 500ms of closure hold time for eliminating ~7MB/s of
    // throwaway Uint8Array allocations on the React main thread
    // during LLM streaming (zustand fires setState at ~20Hz with
    // a ~360KB payload — the cap branch was unreachable in
    // production anyway).
    //
    // Task 9:序列化一次,字节估算与真正写盘共用同一份 JSON 字符串。
    // 修复前 estimatePayloadBytes stringify+encode 一次,随后 base
    // (createJSONStorage) 对同一个对象再 stringify 第二次;修复后
    // serialized 经一次性 handoff 交给 createPreSerializedStorageBoundary
    // 直写字符串层,一次 flush 只有一份全量字符串分配。
    let serialized: string;
    try {
      serialized = JSON.stringify(value);
      const payloadBytes = new TextEncoder().encode(serialized).length;
      if (payloadBytes > PAYLOAD_MAX_BYTES) {
        // Oversized — flag it for observability, then write anyway.
        // localStorage's QuotaExceededError is the real guard; this
        // cap exists to surface runaway state in dev logs before the
        // browser silently drops the write.
        if (import.meta.env?.DEV) {
          console.warn(
            `[debouncedStorage] payload ${(serialized.length / 1024 / 1024).toFixed(1)} MiB > cap ${(PAYLOAD_MAX_BYTES / 1024 / 1024).toFixed(1)} MiB — sync flush`,
          );
        }
      }
    } catch (err) {
      lastWriteOk = false;
      console.warn("[debouncedStorage] serialize failed:", err);
      hooks?.onPersistFailure?.(err);
      return false;
    }
    // review 修复:setItem 包 try/catch。localStorage 超 ~5MB 时抛
    // QuotaExceededError —— pre-fix 未捕获:定时器路径成为 uncaught
    // error;更实际的是 `drainBeforeClose` 内的 flushPersistedState
    // 抛错 → close-requested handler reject → 窗口关闭流程可能中断。
    // 持久化是尽力而为:失败仅告警,绝不能阻塞关窗。
    preSerializedHandoff = { value, serialized };
    try {
      const writeResult = base.setItem(name, value);
      if (isThenable(writeResult)) {
        // 异步存储无法在同步窗口确认落盘：保守记失败并消化 rejection，避免假阳性。
        lastWriteOk = false;
        void Promise.resolve(writeResult).catch(() => {});
        return false;
      }
      lastWriteOk = true;
      hooks?.onPersistSuccess?.();
      return true;
    } catch (err) {
      lastWriteOk = false;
      console.warn("[debouncedStorage] setItem failed (quota?):", err);
      // v2.1.10 起这里弹过节流 toast;v2.1.14 改为透传钩子——store.ts
      // 注入的 handler 会在 chat 里推 system warning banner(一段连续
      // 故障只推一条,写成功恢复后重置),比 toast 显眼且不刷屏。
      hooks?.onPersistFailure?.(err);
      return false;
    } finally {
      // 兜底清 slot:base 未消费(非配套边界/抛错)时也不残留,
      // 双份持有不超过本次 flush 生命周期。
      preSerializedHandoff = null;
    }
  };

  const flush = () => {
    void flushInternal();
  };

  const flushDurable = (opts?: { requirePending?: boolean }): boolean =>
    flushInternal(opts);

  return {
    getItem: base.getItem.bind(base),
    setItem: ((name: string, value: StorageValue<S>) => {
      // O(1) hot path: single object assignment + (timer reset if
      // already scheduled). The size check happens once per coalesced
      // batch inside `flush`, NOT per setItem call (round-115 fix —
      // previously this ran JSON.stringify + TextEncoder.encode on
      // every typing burst at ~20Hz during LLM streaming).
      pending = { name, value };
      lastWriteOk = false;
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(flush, delayMs);
    }) as PersistStorage<S, R>["setItem"],
    removeItem: ((name: string) => {
      // A `removeItem` (used by `persist.clearStorage()`) should not be
      // pre-empted by a stale pending write. Drain first so the removal
      // is the final state on disk.
      flush();
      lastWriteOk = false;
      return base.removeItem(name);
    }) as PersistStorage<S, R>["removeItem"],
    flush,
    flushDurable,
  };
}
