import { create } from "zustand";
import { modelUsageProbe, type ModelUsageProbeResult } from "./modelLibrary";

/**
 * BYOK 用量探测缓存(2026-10-12 设置页重设计 spec §5.4)。
 * 会话级不持久化(金额是瞬态);TTL 5min;在途去重;批量刷新并发上限 3。
 * Rust `model_usage_probe` 恒 resolve(失败语义编码在返回体 status /
 * error_kind),这里按字段判;reject 只是 IPC 层的兜底防御(落 error/network,
 * 不留永久 loading)。
 */
export const MODEL_USAGE_TTL_MS = 5 * 60 * 1000;
const CONCURRENCY = 3;

export interface UsageState {
  status: "idle" | "loading" | "ok" | "unsupported" | "error";
  data?: ModelUsageProbeResult;
  probedAt: number;
}

interface ModelUsageStore {
  usages: Record<string, UsageState>;
  refresh: (providerIds: string[], opts?: { force?: boolean }) => Promise<void>;
  refreshOne: (providerId: string) => Promise<void>;
}

const inFlight = new Map<string, Promise<void>>();

async function probeOne(providerId: string, set: (fn: (s: ModelUsageStore) => Partial<ModelUsageStore>) => void) {
  set((s) => ({ usages: { ...s.usages, [providerId]: { ...s.usages[providerId], status: "loading", probedAt: s.usages[providerId]?.probedAt ?? 0 } } }));
  let data: ModelUsageProbeResult;
  try {
    const raw = await modelUsageProbe(providerId);
    // 防御:旧版后端 / 测试 mock 可能 resolve undefined —— 按响应格式失败落状态。
    data = raw && typeof raw.status === "string" ? raw : { status: "error", error_kind: "parse" };
  } catch {
    // 正常不会发生(命令恒 resolve);IPC 层兜底,按网络类失败落状态。
    data = { status: "error", error_kind: "network" };
  }
  set((s) => ({
    usages: {
      ...s.usages,
      [providerId]: {
        status: data.status === "ok" ? "ok" : data.status === "unsupported" ? "unsupported" : "error",
        data,
        probedAt: Date.now(),
      },
    },
  }));
}

export const useModelUsage = create<ModelUsageStore>((set, get) => ({
  usages: {},
  refresh: async (providerIds, opts) => {
    const now = Date.now();
    const due = providerIds.filter((id) => {
      const u = get().usages[id];
      if (opts?.force) return true;
      return !u || u.status === "idle" || now - u.probedAt >= MODEL_USAGE_TTL_MS;
    });
    // 简单 worker pool:并发上限 CONCURRENCY
    const queue = [...due];
    const workers = Array.from({ length: Math.min(CONCURRENCY, queue.length) }, async () => {
      for (let id = queue.shift(); id; id = queue.shift()) {
        let p = inFlight.get(id);
        if (!p) {
          p = probeOne(id, set).catch(() => undefined).finally(() => inFlight.delete(id));
          inFlight.set(id, p);
        }
        await p;
      }
    });
    await Promise.all(workers);
  },
  refreshOne: async (providerId) => {
    await get().refresh([providerId], { force: true });
  },
}));

export function __resetModelUsageForTests(): void {
  useModelUsage.setState({ usages: {} });
  inFlight.clear();
}

/**
 * 金额格式化:带币种走 Intl currency;币种缺失(moonshot 不返币种)或非法
 * 币种代码(Intl RangeError)回落纯数字 toFixed(2)。
 */
export function formatAmount(amount: number, currency?: string, locale = "zh-CN"): string {
  if (currency) {
    try {
      return new Intl.NumberFormat(locale, { style: "currency", currency }).format(amount);
    } catch {
      /* 非法币种代码 → 回落纯数字 */
    }
  }
  return amount.toFixed(2);
}

/**
 * 相对时间(毫秒时间戳):<1 分钟 → justNow,否则 minutesAgo(count)。
 * key 表只有这两档(spec §5.4 i18n 键表), TTL 5min 的展示场景够用。
 * t 的计数参数经 i18next 复数机制解析(en 走 minutesAgo_one/_other)。
 */
export function relativeTime(
  probedAt: number,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const minutes = Math.floor((Date.now() - probedAt) / 60_000);
  if (minutes < 1) return t("models.usage.justNow");
  return t("models.usage.minutesAgo", { count: minutes });
}
