import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

vi.mock("../tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../tauri")>();
  return { ...orig, usageReportBeats: vi.fn().mockResolvedValue(undefined) };
});

import { initAnalytics, flushAnalyticsOnExit } from "../analytics";
import { usageReportBeats } from "../tauri";
import { useStore } from "../store";
import { useAuth } from "../auth";

const mockedReport = vi.mocked(usageReportBeats);

const SNAPSHOT = {
  user_id: "usr_t", provider: "wechat", nickname: null, email: null,
  plan: "trial", status: "active", has_access: true,
  trial_started_at: null, trial_expires_at: null, subscription_expires_at: null,
  verified_at: "2026-09-04T00:00:00Z",
} as never;

describe("analytics 心跳引擎", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    useStore.setState({ analyticsEnabled: true });
    useAuth.setState({ snapshot: SNAPSHOT, settled: true });
    mockedReport.mockClear();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("boot 立即发 boot beat(active_seconds=0),随后每 5min 一拍", async () => {
    const stop = initAnalytics();
    await vi.advanceTimersByTimeAsync(0);
    expect(mockedReport).toHaveBeenCalledTimes(1);
    expect(mockedReport.mock.calls[0][0][0].active_seconds).toBe(0);
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(mockedReport).toHaveBeenCalledTimes(2);
    expect(mockedReport.mock.calls[1][0][0].active_seconds).toBe(300);
    stop();
  });

  it("flush 失败保留缓冲,下拍批量补发", async () => {
    mockedReport.mockRejectedValueOnce(new Error("net down"));
    const stop = initAnalytics();
    await vi.advanceTimersByTimeAsync(0); // boot beat 失败进缓冲
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(mockedReport).toHaveBeenCalledTimes(2);
    expect(mockedReport.mock.calls[1][0].length).toBe(2); // boot + tick 一起补发
    stop();
  });

  it("开关关 → 不启动;运行中关掉 → 停 tick 清缓冲", async () => {
    useStore.setState({ analyticsEnabled: false });
    const stop = initAnalytics();
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(mockedReport).not.toHaveBeenCalled();
    // 打开开关 → 启动并发 boot beat
    useStore.setState({ analyticsEnabled: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(mockedReport).toHaveBeenCalledTimes(1);
    // 再关掉 → 不再发
    useStore.setState({ analyticsEnabled: false });
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(mockedReport).toHaveBeenCalledTimes(1);
    stop();
  });

  it("未登录(snapshot=null)不上报;登出停止", async () => {
    useAuth.setState({ snapshot: null, settled: true });
    const stop = initAnalytics();
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(mockedReport).not.toHaveBeenCalled();
    stop();
  });

  it("init 幂等 + stop 后可重新 init", async () => {
    const s1 = initAnalytics();
    const s2 = initAnalytics(); // no-op
    await vi.advanceTimersByTimeAsync(0);
    expect(mockedReport).toHaveBeenCalledTimes(1);
    s1();
    s2();
    const s3 = initAnalytics();
    await vi.advanceTimersByTimeAsync(0);
    expect(mockedReport).toHaveBeenCalledTimes(2);
    s3();
  });

  it("flushAnalyticsOnExit 把残余缓冲发掉", async () => {
    mockedReport.mockRejectedValueOnce(new Error("net down"));
    const stop = initAnalytics();
    await vi.advanceTimersByTimeAsync(0); // boot beat 滞留
    await flushAnalyticsOnExit();
    expect(mockedReport).toHaveBeenCalledTimes(2);
    stop();
  });

  it("flushAnalyticsOnExit 等待在途 flush,等待期间新入队的拍由最后一轮带走", async () => {
    // review round-2 修复点的核心场景:退出瞬间正有一拍在发。
    // 挂起首拍,期间 tick 入队新拍(void flush 必须复用在途 promise、
    // 不重发),在途完成后最终 flush 把残余带走。
    let resolveInFlight!: () => void;
    mockedReport.mockImplementationOnce(
      () =>
        new Promise<void>((res) => {
          resolveInFlight = res;
        }),
    );
    const stop = initAnalytics();
    await vi.advanceTimersByTimeAsync(0); // boot beat 发出,in-flight 挂起
    expect(mockedReport).toHaveBeenCalledTimes(1);

    const exitPromise = flushAnalyticsOnExit();
    await vi.advanceTimersByTimeAsync(5 * 60_000); // tick 入队一拍
    expect(mockedReport).toHaveBeenCalledTimes(1); // 在途期间不重发

    let exited = false;
    void exitPromise.then(() => {
      exited = true;
    });
    await Promise.resolve();
    expect(exited).toBe(false); // 在途未完成前不返回

    resolveInFlight();
    await exitPromise;
    expect(mockedReport).toHaveBeenCalledTimes(2); // 最后一轮带走 tick 拍
    expect(mockedReport.mock.calls[1][0].length).toBe(1);
    stop();
  });
});
