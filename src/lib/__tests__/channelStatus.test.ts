import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { useStore } from "../store";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));
import { invoke } from "@tauri-apps/api/core";
import { startChannelStatusPolling } from "../channelStatus";

const mockInvoke = vi.mocked(invoke);

describe("channelStatus 全局轮询", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    useStore.getState().setChannelStatus(null);
    mockInvoke.mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("安装即拉一次并写入 store;后续 15s 轮询", async () => {
    mockInvoke.mockResolvedValue({
      running: true, kind: "feishu", last_error: null, mirror_target: true,
    });
    const stop = startChannelStatusPolling();
    await vi.advanceTimersByTimeAsync(0);
    expect(useStore.getState().channelStatus?.running).toBe(true);
    expect(useStore.getState().channelStatus?.mirror_target).toBe(true);
    mockInvoke.mockResolvedValue({
      running: false, kind: null, last_error: null, mirror_target: false,
    });
    await vi.advanceTimersByTimeAsync(15_000);
    expect(useStore.getState().channelStatus?.running).toBe(false);
    stop();
  });

  it("invoke 失败保留上一次缓存", async () => {
    mockInvoke.mockResolvedValueOnce({
      running: true, kind: "feishu", last_error: null, mirror_target: true,
    });
    const stop = startChannelStatusPolling();
    await vi.advanceTimersByTimeAsync(0);
    mockInvoke.mockRejectedValueOnce(new Error("ipc down"));
    await vi.advanceTimersByTimeAsync(15_000);
    expect(useStore.getState().channelStatus?.running).toBe(true); // 旧值保留
    stop();
  });

  it("重复安装幂等(单例),stop 后不再轮询", async () => {
    mockInvoke.mockResolvedValue({
      running: false, kind: null, last_error: null, mirror_target: false,
    });
    const s1 = startChannelStatusPolling();
    const s2 = startChannelStatusPolling();
    expect(s1).toBe(s2); // 同一停止函数 = 未重复安装
    await vi.advanceTimersByTimeAsync(0);
    const calls = mockInvoke.mock.calls.length;
    await vi.advanceTimersByTimeAsync(45_000);
    expect(mockInvoke.mock.calls.length).toBe(calls + 3);
    s1();
    await vi.advanceTimersByTimeAsync(30_000);
    expect(mockInvoke.mock.calls.length).toBe(calls + 3); // 停了
  });
});
