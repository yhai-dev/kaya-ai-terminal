import { describe, expect, it, beforeEach, vi } from "vitest";
import { listenMock } from "../../test/setup";
import {
  ensureAgentTaskListener,
  agentTasksSnapshot,
  __resetAgentTaskStateForTests,
} from "../agentTaskState";

describe("agentTaskState.ensureAgentTaskListener", () => {
  beforeEach(() => {
    __resetAgentTaskStateForTests();
  });

  it("幂等:二次调用不重复注册", async () => {
    await ensureAgentTaskListener();
    await ensureAgentTaskListener();
    expect(listenMock).toHaveBeenCalledTimes(3);
  });

  it("2026-10-12 F2:首次 listen 失败后第二次调用能恢复(不缓存 rejected promise)", async () => {
    // 首次注册失败(如事件桥未就绪)—— 三个 listen 都被调,其中一个 reject
    listenMock.mockRejectedValueOnce(new Error("event bridge not ready"));
    await expect(ensureAgentTaskListener()).rejects.toThrow("event bridge not ready");
    expect(listenMock).toHaveBeenCalledTimes(3);
    // 失败不缓存:第二次调用重新注册并成功
    await ensureAgentTaskListener();
    expect(listenMock).toHaveBeenCalledTimes(6); // 3 失败批次 + 3 成功批次
    await ensureAgentTaskListener();
    // 成功后恢复幂等
    expect(listenMock).toHaveBeenCalledTimes(6);
  });

  it("removes successful listeners from a failed registration before retrying", async () => {
    let finishUnlisten!: () => void;
    const unlistenDelayed = vi.fn(() => new Promise<void>((resolve) => { finishUnlisten = resolve; }));
    const unlistenReady = vi.fn();
    let finishDelayed!: (unlisten: () => void) => void;
    listenMock.mockRejectedValueOnce(new Error("first registration failed"));
    listenMock.mockImplementationOnce(() => new Promise((resolve) => { finishDelayed = resolve; }));
    listenMock.mockResolvedValueOnce(unlistenReady);

    const first = ensureAgentTaskListener();
    const failure = expect(first).rejects.toThrow("first registration failed");
    expect(ensureAgentTaskListener()).toBe(first);
    finishDelayed(unlistenDelayed);
    await vi.waitFor(() => expect(unlistenReady).toHaveBeenCalledOnce());
    expect(ensureAgentTaskListener()).toBe(first);
    const retiredHandler = listenMock.mock.calls.find(([event]) => event === "agents-update")?.[1];
    retiredHandler?.({ payload: { kind: "done", agent_id: "codex", operation_id: "retired-update", success: true } });
    expect(agentTasksSnapshot().codex).toBeUndefined();
    finishUnlisten();
    await failure;
    expect(unlistenDelayed).toHaveBeenCalledOnce();
    expect(unlistenReady).toHaveBeenCalledOnce();

    await ensureAgentTaskListener();
    expect(listenMock).toHaveBeenCalledTimes(6);
  });

  it("ignores a late log from an already completed installation after a newer task finishes", async () => {
    await ensureAgentTaskListener();
    const handle = listenMock.mock.calls.find(([event]) => event === "agents-install")?.[1];
    const complete = (operationId: string) => handle?.({ payload: {
      kind: "done", agent_id: "codex", operation_id: operationId, success: true,
    } });
    complete("older");
    complete("newer");
    handle?.({ payload: { kind: "log", agent_id: "codex", operation_id: "older", line: "late" } });
    expect(agentTasksSnapshot().codex).toMatchObject({ operationId: "newer", running: false });
  });
});
