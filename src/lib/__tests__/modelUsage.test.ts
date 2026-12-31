// modelUsage store 测试(2026-10-12 设置页重设计 Task 8):
// BYOK 用量探测缓存 —— TTL 5min / 并发上限 3 / 在途去重;失败语义在返回体
// status/error_kind 里(Rust 命令恒 resolve,不 reject —— 按字段判,不 catch)。

import { beforeEach, describe, expect, it } from "vitest";

// 用 setup 的 invokeMock,不自己 vi.mock("@tauri-apps/api/core"):
// modelLibrary 经 setup 的静态 import 链(llmEventListener → controlGrants /
// configEditGrants → modelStatus → modelLibrary)在 setup 执行时就被预加载,
// 它的 invoke 绑定已冻结在 setup 的 mock factory 上 —— 测试文件自 mock 只能
// 给自己的直接 import 一个新实例,够不到这条传递绑定。
import { invokeMock } from "../../test/setup";
import {
  __resetModelUsageForTests,
  formatAmount,
  relativeTime,
  useModelUsage,
} from "../modelUsage";

const ok = { status: "ok", kind: "balance", balance: 18.3, currency: "CNY" };

// invokeMock 的重置由 setup 的全局 beforeEach 完成(mockReset +
// mockResolvedValue(undefined));这里只清 store 的在途/TTL 态。
beforeEach(() => {
  __resetModelUsageForTests();
});

describe("modelUsage store", () => {
  it("TTL 内不重复探测;force 绕过", async () => {
    invokeMock.mockResolvedValue(ok);
    await useModelUsage.getState().refresh(["m_1"]);
    await useModelUsage.getState().refresh(["m_1"]);
    expect(invokeMock).toHaveBeenCalledTimes(1);
    await useModelUsage.getState().refresh(["m_1"], { force: true });
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("在途去重:同一 entry 并发 refresh 共享一次调用", async () => {
    let release!: (v: unknown) => void;
    invokeMock.mockReturnValue(new Promise((r) => { release = r; }));
    const p1 = useModelUsage.getState().refresh(["m_1"]);
    const p2 = useModelUsage.getState().refresh(["m_1"]);
    release(ok);
    await Promise.all([p1, p2]);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("并发上限 3:5 个 entry 时同时在途不超过 3", async () => {
    let inFlight = 0, maxInFlight = 0;
    invokeMock.mockImplementation(async () => {
      inFlight++; maxInFlight = Math.max(maxInFlight, inFlight);
      await new Promise((r) => setTimeout(r, 10));
      inFlight--;
      return ok;
    });
    await useModelUsage.getState().refresh(["m_1", "m_2", "m_3", "m_4", "m_5"]);
    expect(maxInFlight).toBeLessThanOrEqual(3);
    expect(Object.keys(useModelUsage.getState().usages)).toHaveLength(5);
  });

  it("error 结果落 store 且 TTL 照常(失败不刷 probedAt 的语义:记录 probedAt 供 UI 显示时间)", async () => {
    invokeMock.mockResolvedValue({ status: "error", error_kind: "auth", message: "http 401" });
    await useModelUsage.getState().refresh(["m_1"]);
    const u = useModelUsage.getState().usages["m_1"];
    expect(u.status).toBe("error");
    expect(u.data?.error_kind).toBe("auth");
  });

  it("F4:keychain 读失败的 internal error_kind 透传落 store(与 auth 分列,渲染层不染黄点)", async () => {
    // 2026-10-12 发版 review round-1 F4:Rust 侧 keychain Err 单列
    // error/internal "keychain_read_failed";store 只按字段透传,黄点
    // 覆盖判定(SettingsModels 的 usageAuthFailed)只认 "auth"。
    invokeMock.mockResolvedValue({ status: "error", error_kind: "internal", message: "keychain_read_failed" });
    await useModelUsage.getState().refresh(["m_1"]);
    const u = useModelUsage.getState().usages["m_1"];
    expect(u.status).toBe("error");
    expect(u.data?.error_kind).toBe("internal");
    expect(u.data?.error_kind === "auth").toBe(false);
  });

  it("unsupported 结果落 store", async () => {
    invokeMock.mockResolvedValue({ status: "unsupported" });
    await useModelUsage.getState().refresh(["m_1"]);
    expect(useModelUsage.getState().usages["m_1"].status).toBe("unsupported");
  });

  it("refreshOne 强制重探(绕过 TTL)", async () => {
    invokeMock.mockResolvedValue(ok);
    await useModelUsage.getState().refresh(["m_1"]);
    await useModelUsage.getState().refreshOne("m_1");
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("命令意外 reject(兜底,正常不会发生):落 error/network,不留永久 loading", async () => {
    invokeMock.mockRejectedValue(new Error("ipc down"));
    await useModelUsage.getState().refresh(["m_1"]);
    const u = useModelUsage.getState().usages["m_1"];
    expect(u.status).toBe("error");
    expect(u.data?.error_kind).toBe("network");
  });
});

describe("formatAmount", () => {
  it("带币种:Intl currency 格式化(两位小数)", () => {
    expect(formatAmount(18.3, "CNY", "zh-CN")).toContain("18.30");
  });
  it("币种缺失(moonshot 不返币种):纯数字 toFixed(2)", () => {
    expect(formatAmount(18.3, undefined, "zh-CN")).toBe("18.30");
  });
  it("非法币种代码:回落纯数字,不抛", () => {
    expect(formatAmount(18.3, "NOT_A_CURRENCY", "zh-CN")).toBe("18.30");
  });
});

describe("relativeTime", () => {
  const t = ((key: string, opts?: Record<string, unknown>) =>
    opts?.count !== undefined ? `${key}:${opts.count}` : key) as never;

  it("1 分钟内 → justNow", () => {
    expect(relativeTime(Date.now() - 30_000, t)).toBe("models.usage.justNow");
  });
  it("≥1 分钟 → minutesAgo(count 向下取整)", () => {
    expect(relativeTime(Date.now() - 5 * 60_000 - 500, t)).toBe("models.usage.minutesAgo:5");
  });
  it("未来时间戳(时钟漂移)按 justNow 处理", () => {
    expect(relativeTime(Date.now() + 60_000, t)).toBe("models.usage.justNow");
  });
});
