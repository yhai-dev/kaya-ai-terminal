import { describe, it, expect, vi, afterEach } from "vitest";
import { awaitBounded, waitAnimationFrames } from "../boundedWait";

afterEach(() => {
  vi.useRealTimers();
});

describe("awaitBounded", () => {
  it("settles with the value when the promise resolves inside the budget", async () => {
    await expect(awaitBounded(Promise.resolve(7), 1000)).resolves.toEqual({
      settled: true,
      value: 7,
    });
  });

  it("times out with settled:false when the promise never settles", async () => {
    vi.useFakeTimers();
    const pending = awaitBounded(new Promise<number>(() => {}), 50);
    await vi.advanceTimersByTimeAsync(50);
    await expect(pending).resolves.toEqual({ settled: false });
  });

  it("treats a rejection like a timeout (caller degrades either way)", async () => {
    await expect(
      awaitBounded(Promise.reject(new Error("boom")), 1000),
    ).resolves.toEqual({ settled: false });
  });

  it("ignores a late resolution after the budget expired", async () => {
    vi.useFakeTimers();
    let resolveLate!: (v: number) => void;
    const pending = awaitBounded(
      new Promise<number>((resolve) => {
        resolveLate = resolve;
      }),
      50,
    );
    await vi.advanceTimersByTimeAsync(50);
    await expect(pending).resolves.toEqual({ settled: false });
    // 迟到结果不改变已定的结论(也不产生未处理拒绝)。
    resolveLate(1);
    await vi.advanceTimersByTimeAsync(10);
    await expect(pending).resolves.toEqual({ settled: false });
  });
});

describe("waitAnimationFrames", () => {
  it("reports complete when every requested frame arrives", async () => {
    const original = window.requestAnimationFrame;
    const originalCancel = window.cancelAnimationFrame;
    window.requestAnimationFrame = ((cb: FrameRequestCallback) => {
      cb(0);
      return 1;
    }) as typeof window.requestAnimationFrame;
    window.cancelAnimationFrame = (() => {}) as typeof window.cancelAnimationFrame;
    try {
      await expect(waitAnimationFrames(2, 1000)).resolves.toEqual({
        delivered: 2,
        complete: true,
      });
    } finally {
      window.requestAnimationFrame = original;
      window.cancelAnimationFrame = originalCancel;
    }
  });

  it("gives up after the budget when frames are never delivered", async () => {
    vi.useFakeTimers();
    const original = window.requestAnimationFrame;
    const originalCancel = window.cancelAnimationFrame;
    window.requestAnimationFrame = (() => 1) as typeof window.requestAnimationFrame;
    const cancelled: number[] = [];
    window.cancelAnimationFrame = ((handle: number) => {
      cancelled.push(handle);
    }) as typeof window.cancelAnimationFrame;
    try {
      const pending = waitAnimationFrames(2, 50);
      await vi.advanceTimersByTimeAsync(50);
      await expect(pending).resolves.toEqual({ delivered: 0, complete: false });
      // 未送达的帧回调被 cancel —— 迟到的帧不得再触发副作用。
      expect(cancelled.length).toBeGreaterThan(0);
    } finally {
      window.requestAnimationFrame = original;
      window.cancelAnimationFrame = originalCancel;
    }
  });

  it("resolves immediately for a zero-frame request", async () => {
    await expect(waitAnimationFrames(0, 1000)).resolves.toEqual({
      delivered: 0,
      complete: true,
    });
  });
});
