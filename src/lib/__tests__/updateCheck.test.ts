// src/lib/updateCheck.ts 的契约测试。
// invoke / toast 等 Tauri mock 见 src/test/setup.ts(invokeMock 每测试重置)。
import { describe, it, expect, beforeEach } from "vitest";
import {
  checkAppUpdate,
  failedCheckTimestamp,
  shouldAutoCheck,
  UPDATE_CHECK_FAILED_INTERVAL_MS,
  UPDATE_CHECK_INTERVAL_MS,
} from "../updateCheck";
import { invokeMock } from "../../test/setup";

const SAMPLE = {
  current_version: "1.2.3",
  latest_version: "1.2.4",
  release_url: "https://www.yunhouai.com/download/kaya-1.2.4-universal.dmg",
  has_update: true,
  channel: "stable" as const,
  current_stage: "stable" as const,
  latest_stage: "stable" as const,
  waiting_for_channel: false,
};

beforeEach(() => {
  invokeMock.mockReset();
});

describe("checkAppUpdate", () => {
  it("invokes check_app_update with explicit channel arg", async () => {
    invokeMock.mockResolvedValueOnce({
      ...SAMPLE,
      latest_version: "3.4.0-rc.1",
      channel: "beta",
      latest_stage: "rc",
    });
    const r = await checkAppUpdate("beta");
    expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
      channel: "beta",
    });
    expect(r.channel).toBe("beta");
    expect(r.latest_stage).toBe("rc");
  });

  it("propagates IPC errors to the caller (调用方决定静默/提示)", async () => {
    invokeMock.mockRejectedValueOnce(new Error("network down"));
    await expect(checkAppUpdate("stable")).rejects.toThrow("network down");
  });
});

describe("shouldAutoCheck (24h 节流)", () => {
  const NOW = 1_800_000_000_000;
  it("从未检查(null)→ true", () => {
    expect(shouldAutoCheck(null, NOW)).toBe(true);
  });
  it("距上次检查 < 24h → false", () => {
    expect(shouldAutoCheck(NOW - UPDATE_CHECK_INTERVAL_MS + 1000, NOW)).toBe(
      false,
    );
  });
  it("恰好 / 超过 24h → true", () => {
    expect(shouldAutoCheck(NOW - UPDATE_CHECK_INTERVAL_MS, NOW)).toBe(true);
  });
  it("系统时钟回拨(now < lastCheckAt)→ 不放行", () => {
    // review R1(2026-08-31):时钟回拨后 now - lastCheckAt 为负,
    // 永远达不到 24h 阈值 —— 不放行,等时钟追上 lastCheckAt + 24h。
    expect(shouldAutoCheck(NOW, NOW - 1000)).toBe(false);
    expect(shouldAutoCheck(NOW, NOW - UPDATE_CHECK_INTERVAL_MS)).toBe(false);
    // 时钟追平 lastCheckAt 也不放行(差值为 0 < 24h)
    expect(shouldAutoCheck(NOW, NOW)).toBe(false);
  });
});

// review W3(2026-08-31):失败路径短节流 —— 网络抖动不再把下次自动检查
// 推到 24h 之后。failedCheckTimestamp 回拨时间戳,等价于 1h 后放行。
describe("failedCheckTimestamp (失败后 1h 短节流)", () => {
  const NOW = 1_800_000_000_000;
  it("回拨后:1h 内不再检查,1h 后放行", () => {
    const ts = failedCheckTimestamp(NOW);
    // 失败刚发生 → 不检查
    expect(shouldAutoCheck(ts, NOW)).toBe(false);
    // 失败 59 分钟后 → 仍不检查
    expect(shouldAutoCheck(ts, NOW + UPDATE_CHECK_FAILED_INTERVAL_MS - 1000)).toBe(false);
    // 失败 1h 后 → 放行
    expect(shouldAutoCheck(ts, NOW + UPDATE_CHECK_FAILED_INTERVAL_MS)).toBe(true);
    // 不会等到 24h
    expect(shouldAutoCheck(ts, NOW + UPDATE_CHECK_INTERVAL_MS - 1000)).toBe(true);
  });
  it("成功路径不受影响:刚写的时间戳 24h 内不放行", () => {
    expect(shouldAutoCheck(NOW, NOW + UPDATE_CHECK_INTERVAL_MS - 1000)).toBe(false);
    expect(shouldAutoCheck(NOW, NOW + UPDATE_CHECK_INTERVAL_MS)).toBe(true);
  });
});
