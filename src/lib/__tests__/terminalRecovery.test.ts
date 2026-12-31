import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as tauriModule from "../tauri";
import {
  __setHistoryPrepareTimeoutForTests,
  beginHistoryPreparation,
} from "../terminalRecovery";

let prepareMock: ReturnType<typeof vi.spyOn>;
let discardMock: ReturnType<typeof vi.spyOn>;

describe("beginHistoryPreparation", () => {
  beforeEach(() => {
    __setHistoryPrepareTimeoutForTests(20);
    prepareMock = vi.spyOn(tauriModule, "prepareScrollbackReplay");
    discardMock = vi.spyOn(tauriModule, "discardScrollbackReplay").mockResolvedValue(undefined);
  });

  afterEach(() => {
    __setHistoryPrepareTimeoutForTests();
    vi.restoreAllMocks();
  });

  it("exposes the prepared replay id and preserves truncation as degraded", async () => {
    prepareMock.mockResolvedValue({ replay_id: "replay-1", truncated: true });
    const prep = beginHistoryPreparation("pane-1");
    await prep.whenSettled;
    expect(prep.settled).toBe(true);
    expect(prep.result).toEqual({ replayId: "replay-1", degraded: true });
    expect(prepareMock).toHaveBeenCalledWith("pane-1");
    expect(discardMock).not.toHaveBeenCalled();
  });

  it("degrades to live-only when preparation fails", async () => {
    prepareMock.mockRejectedValue(new Error("prepare failed"));
    const prep = beginHistoryPreparation("pane-1");
    await prep.whenSettled;
    expect(prep.result).toEqual({ replayId: null, degraded: true });
  });

  it("no history file is not a degradation (same shape as pre-fix)", async () => {
    prepareMock.mockResolvedValue({ replay_id: null, truncated: false });
    const prep = beginHistoryPreparation("pane-1");
    await prep.whenSettled;
    expect(prep.result).toEqual({ replayId: null, degraded: false });
  });

  it("discards a replay id that arrives after the caller abandoned it", async () => {
    let resolvePrepare!: (value: { replay_id: string; truncated: boolean }) => void;
    prepareMock.mockReturnValue(new Promise((resolve) => {
      resolvePrepare = resolve;
    }));

    const prep = beginHistoryPreparation("pane-1");
    prep.abandon();
    resolvePrepare({ replay_id: "late", truncated: false });
    await prep.whenSettled;

    // 迟到 lease 必须被丢弃:不得交给调用方,也不得留在 Rust 侧。
    expect(prep.result).toEqual({ replayId: null, degraded: true });
    await expect.poll(() => discardMock.mock.calls.length).toBe(1);
    expect(discardMock).toHaveBeenCalledWith("late");
  });

  it("still reports the timeout result when late cleanup fails", async () => {
    let resolvePrepare!: (value: { replay_id: string; truncated: boolean }) => void;
    prepareMock.mockReturnValue(new Promise((resolve) => {
      resolvePrepare = resolve;
    }));
    discardMock.mockRejectedValue(new Error("discard failed"));

    const prep = beginHistoryPreparation("pane-1");
    prep.abandon();
    resolvePrepare({ replay_id: "late", truncated: false });
    await prep.whenSettled;

    expect(prep.result).toEqual({ replayId: null, degraded: true });
    await expect.poll(() => discardMock.mock.calls.length).toBe(1);
  });

  it("discards a replay id that arrives after the module's own defense", async () => {
    let resolvePrepare!: (value: { replay_id: string; truncated: boolean }) => void;
    prepareMock.mockReturnValue(new Promise((resolve) => {
      resolvePrepare = resolve;
    }));

    const prep = beginHistoryPreparation("pane-1");
    // 模块兜底(20ms)先到 → 之后到达的 lease 一律丢弃。
    await new Promise((r) => setTimeout(r, 40));
    resolvePrepare({ replay_id: "late-2", truncated: false });
    await prep.whenSettled;

    expect(prep.result).toEqual({ replayId: null, degraded: true });
    await expect.poll(() => discardMock.mock.calls.length).toBe(1);
    expect(discardMock).toHaveBeenCalledWith("late-2");
  });
});
