// 运行中 Agent 实例级运行时配置 —— 前端待生效队列(2026-10-29,
// spec docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md §5)。
//
// 覆盖口径:
// - busy / waiting → 零写入(只排队);idle → 恰好一次执行;
// - 同字段 latest-wins、不同字段合并;
// - 执行完成只结算它那一版 revision,执行期间的新版不被旧结果清掉;
// - agent 退出 / 同 pane 前台身份变化 → 旧意图作废;
// - 后端报 not_idle / waiting 保持 pending(不转 error、不紧密重试);
// - cancel 只取消未执行的 revision。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { useStore } from "../store";
import { resumeAutomaticContinuation, type ObservationInstance } from "../agentObservation";
import { invokeMock } from "../../test/setup";
import {
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../runningAgents";
import {
  agentRuntimeConfigVersion,
  cancelAgentRuntimeConfig,
  getAgentRuntimeConfigState,
  installAgentRuntimeConfigExecutor,
  retryAgentRuntimeConfig,
  saveAgentRuntimeConfig,
  subscribeAgentRuntimeConfig,
  __resetAgentRuntimeConfigForTests,
  type RuntimeConfigApplyResult,
} from "../agentRuntimeConfig";

/** runningAgents 的条目需要对应 pane 存在于 store,否则 upsert 被守卫挡下。 */
const seedPanes = (...ids: string[]) =>
  useStore.getState().setTerminalTabs(
    ids.map((id) => ({
      id: `tab_${id}`,
      layout: { kind: "leaf" as const, paneId: id },
      panes: {
        [id]: {
          id,
          sessionId: "",
          title: id,
          cwd: "~",
          hasForeground: false,
          status: "alive" as const,
          createdAt: 1,
        },
      },
      activePaneId: id,
      createdAt: 1,
    })),
  );

type SeedAgent = {
  paneId: string;
  agentId?: string;
  state: "waiting" | "idle" | "running";
};

/** 播报一次运行中 agent 的状态变化(runningAgents 的 watcher 事件通道)。 */
const seedAgent = ({ paneId, agentId = "kimi-code", state }: SeedAgent) => {
  applyInteractionEvent({
    kind: state === "waiting" ? "waiting" : state === "idle" ? "idle" : "busy",
    tab_id: paneId,
    agent_id: agentId,
    excerpt: "",
    options: [],
  });
};

const flushPromises = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

const deferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

beforeEach(() => {
  // 顺序要紧:先重置 runningAgents(它会清空自己的订阅集),再重置本模块
  // (重新装订 runningAgents 订阅)。
  __resetRunningAgentsForTests();
  __resetAgentRuntimeConfigForTests();
  seedPanes("p1", "p2");
});

describe("agentRuntimeConfig 待生效队列", () => {
  it("busy 时零写入，idle 后执行一次；执行中的新 revision 不被旧结果清掉", async () => {
    const firstCompletion = deferred<RuntimeConfigApplyResult>();
    const drainCompletion = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => firstCompletion.promise)
      .mockImplementationOnce(() => drainCompletion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(executor).not.toHaveBeenCalled();
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
    // executor 只拿当前 revision 的 changes 快照。
    expect(executor).toHaveBeenCalledWith("p1", "kimi-code", { model: "kaya/a" });
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("applying");

    // 执行期间的新保存按字段合并到下一版意图,不与在途执行交叉写入。
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" });
    expect(executor).toHaveBeenCalledTimes(1);
    // 在途执行期间的保存属于下一版意图:相位仍是「执行中」,不得降回 pending。
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("applying");

    firstCompletion.resolve({ applied: ["model"], failed: [] });
    await flushPromises();

    // 旧完成只结算它那一版:model 已确认生效,从待生效集合移除;
    // 执行期间新增的 permission 保留为下一版,并在 agent 仍空闲时立即排空执行。
    const state = getAgentRuntimeConfigState("p1");
    expect(state?.changes).toEqual({ permission: "plan" });
    expect(state?.phase).toBe("applying");
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p1", "kimi-code", {
      permission: "plan",
    });

    drainCompletion.resolve({ applied: ["permission"], failed: [] });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("waiting 保持 pending、零写入;等到 idle 才执行", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "waiting" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(executor).not.toHaveBeenCalled();
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
  });

  it("后端报 not_idle 时保持 pending、不转 error,也不紧密重试", async () => {
    const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    expect(state?.changes).toEqual({ model: "kaya/a" });

    // 再次收到 idle 报告不得立刻重试(没有新的 idle 边沿)。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
  });

  it("resize/亚轮询后保存的 not_idle:等不到 idle 边沿时有界超时兜底完成", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi
        .fn()
        .mockRejectedValueOnce("agent_runtime_not_idle")
        .mockResolvedValueOnce({ applied: ["model"], failed: [] });
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      // 保存时前端仍是 idle(真实 run:resize 后 watcher 的 idle 证明尚未重签)。
      saveAgentRuntimeConfig(
        "p1",
        "kimi-code",
        { model: "kaya/a" },
        { expectedGeneration: "1:0" },
      );
      await flushPromises();

      expect(executor).toHaveBeenCalledTimes(1);
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");

      // 之后没有任何 runningAgents 事件(没有新的 idle 边沿):
      // 有界超时兜底在 12s 后重跑完整闸并结算。
      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(2);
      expect(executor).toHaveBeenLastCalledWith(
        "p1",
        "kimi-code",
        { model: "kaya/a" },
        "1:0",
      );
      expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
    } finally {
      vi.useRealTimers();
    }
  });

  it("blocked 超时兜底有界:两次后停止,不无界重试", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);

      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(2);
      await vi.advanceTimersByTimeAsync(45_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(3);

      // 用尽后不再自动尝试(保留待生效 + 手动 retry)。
      await vi.advanceTimersByTimeAsync(600_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(3);
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
    } finally {
      vi.useRealTimers();
    }
  });

  it("非 blocked 的失败不安排超时兜底", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_verify_failed");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("error");
      await vi.advanceTimersByTimeAsync(600_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("作废记录时先清掉 blocked 超时兜底，不留无主定时器", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      // 基线含 store 的 debounce 持久化定时器(与本用例无关),只看增量。
      const baseline = vi.getTimerCount();
      saveAgentRuntimeConfig(
        "p1",
        "kimi-code",
        { model: "kaya/a" },
        { expectedGeneration: "100:0" },
      );
      await flushPromises();
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
      expect(vi.getTimerCount()).toBe(baseline + 1); // blocked → 12s 兜底已排程

      // 换代保存(agent 忙,新记录不执行):旧记录整条作废时,它那把兜底
      // 定时器必须先清掉 —— 否则会留下一个只读到已删记录的孤儿定时器。
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
      saveAgentRuntimeConfig(
        "p1",
        "kimi-code",
        { model: "kaya/b" },
        { expectedGeneration: "200:0" },
      );
      expect(getAgentRuntimeConfigState("p1")?.expectedGeneration).toBe("200:0");
      expect(vi.getTimerCount()).toBe(baseline);

      // 同一条纪律也适用于「前台身份已换」的重建分支。
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      await flushPromises();
      expect(vi.getTimerCount()).toBe(baseline + 1);
      saveAgentRuntimeConfig("p1", "codex", { thinking: "high" });
      expect(vi.getTimerCount()).toBe(baseline);
    } finally {
      vi.useRealTimers();
    }
  });

  it("兜底不越过 idle 闸:非 idle 时不重发,等真正 idle 边沿", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);

      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);

      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      expect(executor).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("后端报 waiting 时同样保持 pending", async () => {
    const executor = vi.fn().mockRejectedValue("agent_runtime_waiting");
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { thinking: "high" });
    await flushPromises();

    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
    expect(getAgentRuntimeConfigState("p1")?.error).toBeUndefined();
  });

  it("agent 退出后旧意图作废,不再写入", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(getAgentRuntimeConfigState("p1")).toBeDefined();

    applyInteractionEvent({
      kind: "agent_exited",
      tab_id: "p1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();

    // 之后再来的 idle 报告也不得触发任何写入。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).not.toHaveBeenCalled();
  });

  it("同 pane 前台身份变化后旧意图作废(不得写入新实例)", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });

    seedAgent({ paneId: "p1", agentId: "claude-code", state: "idle" });
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
    expect(executor).not.toHaveBeenCalled();
  });

  it("cancel 只取消未执行的 revision:pending 直接清除", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    cancelAgentRuntimeConfig("p1");

    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).not.toHaveBeenCalled();
  });

  it("cancel 不取消在途执行的 revision:在途执行照常结算", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    // 已经 idle → 保存即执行。
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(executor).toHaveBeenCalledTimes(1);
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("applying");

    cancelAgentRuntimeConfig("p1");
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("applying");

    completion.resolve({ applied: ["model"], failed: [] });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("同字段 latest-wins、不同字段合并", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/b" });
    saveAgentRuntimeConfig("p1", "kimi-code", { thinking: "high" });

    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({
      model: "kaya/b",
      thinking: "high",
    });

    // 合并后的意图一次性交给 executor。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
    expect(executor).toHaveBeenCalledWith("p1", "kimi-code", {
      model: "kaya/b",
      thinking: "high",
    });
  });

  it("未安装 executor 时只排队、零写入", () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });

    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({ model: "kaya/a" });
  });

  it("失败进入 error 相位并保留错误码,retry 可重新执行", async () => {
    const executor = vi
      .fn()
      .mockRejectedValueOnce("agent_runtime_verify_failed")
      .mockResolvedValueOnce({ applied: ["model"], failed: [] });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    await flushPromises();

    const failed = getAgentRuntimeConfigState("p1");
    expect(failed?.phase).toBe("error");
    expect(failed?.error).toBe("agent_runtime_verify_failed");
    expect(failed?.changes).toEqual({ model: "kaya/a" });

    retryAgentRuntimeConfig("p1");
    expect(executor).toHaveBeenCalledTimes(2);
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("部分字段失败只保留未成功的字段,已生效字段不再重复提交", async () => {
    const executor = vi.fn().mockResolvedValue({
      applied: ["model"],
      failed: [{ field: "permission", code: "agent_runtime_verify_failed" }],
    });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a", permission: "plan" });
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("error");
    expect(state?.error).toBe("agent_runtime_verify_failed");
    expect(state?.changes).toEqual({ permission: "plan" });
  });

  // Task 6M fix round 2 根因钉(controller run 9f14505e7887):thinking 执行
  // 失败后,其待生效意图按设计保留在队列里(error 相位 = 用户「重试」的
  // 落点);此时另一个字段的保存经 mergeChanges 会把残留意图带进新
  // dispatch —— 实测 permission 场景发出了 {thinking, permission},
  // permission 没有独立执行。这是**生产语义**(同字段覆盖、不同字段
  // 合并,见上面「同字段 latest-wins」),不是缺陷;验收场景必须在提交
  // 前经生产弹窗的「取消待生效」清掉上一失败字段的残留,后续独立字段
  // 才只携带本场景字段。此用例把泄漏形态钉死,防止生产语义被悄悄改动
  // 后场景侧失去隔离对象。
  it("失败字段的待生效意图保留在队列,下一次保存会把它 merge 进 dispatch(根因钉)", async () => {
    const executor = vi.fn().mockResolvedValue({
      applied: [] as string[],
      failed: [{ field: "thinking", code: "agent_runtime_verify_failed" }],
    });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "opencode", state: "idle" });
    saveAgentRuntimeConfig("p1", "opencode", { thinking: "xhigh" });
    await flushPromises();

    const failed = getAgentRuntimeConfigState("p1");
    expect(failed?.phase).toBe("error");
    expect(failed?.error).toBe("agent_runtime_verify_failed");
    expect(failed?.changes).toEqual({ thinking: "xhigh" });

    saveAgentRuntimeConfig("p1", "opencode", { permission: "plan" });
    await flushPromises();

    expect(executor).toHaveBeenCalledTimes(2);
    // 第二次 dispatch 携带了上一失败字段的残留 intent —— 泄漏形态钉死。
    expect(executor.mock.calls[1][2]).toEqual({
      thinking: "xhigh",
      permission: "plan",
    });
  });

  it("订阅器在状态变化时通知,退订后不再通知", () => {
    let n = 0;
    const off = subscribeAgentRuntimeConfig(() => n++);
    const version = agentRuntimeConfigVersion();

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });

    expect(n).toBeGreaterThan(0);
    expect(agentRuntimeConfigVersion()).toBeGreaterThan(version);

    off();
    const after = n;
    cancelAgentRuntimeConfig("p1");
    expect(n).toBe(after);
  });

  it("远程 agent 只读:不建立待生效队列、不写入", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
    );

    saveAgentRuntimeConfig(pane, "kimi-code", { model: "kaya/a" });
    expect(getAgentRuntimeConfigState(pane)).toBeUndefined();
    expect(executor).not.toHaveBeenCalled();
  });

  it("空保存不建队列、不触发执行", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", {});
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
    expect(executor).not.toHaveBeenCalled();
  });

  it("runningAgents 的订阅被外部清掉后,公开入口会重新装订(自愈)", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(executor).not.toHaveBeenCalled();

    // runningAgents 的测试 reset 会清空它自己的订阅集 → 本模块的订阅失效。
    __resetRunningAgentsForTests();
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    // 公开入口重新装订订阅(此刻 agent 仍忙,依旧零写入)。
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" });
    expect(executor).not.toHaveBeenCalled();

    // 订阅已恢复:新的 idle 边沿能触发执行。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
    expect(executor).toHaveBeenCalledWith("p1", "kimi-code", {
      model: "kaya/a",
      permission: "plan",
    });
  });

  it("下一版意图在下一轮 idle 生效(结算时 agent 忙 → 不排空)", async () => {
    const first = deferred<RuntimeConfigApplyResult>();
    const second = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);

    // 执行期间的新保存属于下一版意图。
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" });
    // 结算时 agent 正忙(写入配置会让 agent 忙起来)→ 不排空,等下一轮 idle 边沿。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    first.resolve({ applied: ["model"], failed: [] });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({ permission: "plan" });
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
    expect(executor).toHaveBeenCalledTimes(1);

    // agent 忙完再空闲 → 下一版意图执行一次。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p1", "kimi-code", {
      permission: "plan",
    });

    second.resolve({ applied: ["permission"], failed: [] });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  // ── Task 1 review 回归用例(2026-10-29)──────────────────────────────

  it("旧执行的完成不得结算重建后的记录(同 revision 也不结算)", async () => {
    const first = deferred<RuntimeConfigApplyResult>();
    const second = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(executor).toHaveBeenCalledTimes(1);

    // agent 退出 → 旧意图作废、记录被删除。
    applyInteractionEvent({
      kind: "agent_exited",
      tab_id: "p1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();

    // 新实例重新排队 → 新记录的 revision 又从 1 开始(与旧记录撞号)。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/b" });
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p1", "kimi-code", { model: "kaya/b" });

    // 旧执行(#1)的完成迟到:不得结算新记录(即使 revision 相同)。
    first.resolve({ applied: ["model"], failed: [] });
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("applying");
    expect(state?.changes).toEqual({ model: "kaya/b" });

    second.resolve({ applied: ["model"], failed: [] });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("旧 dispatch 的字段级失败不得把更新的工作打成 error", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" }); // dispatch #1
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/b" }); // 在途期间的新版

    // 结算时 agent 忙 → 不排空;更新的一版仍是待生效。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    completion.resolve({
      applied: [],
      failed: [{ field: "model", code: "agent_runtime_verify_failed" }],
    });
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    // 旧失败不得贴到被替换的新值上。
    expect(state?.changes).toEqual({ model: "kaya/b" });
  });

  it("旧 dispatch 的拒绝不得把更新的工作打成 error", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" }); // dispatch #1
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/b" }); // 在途期间的新版

    // 结算时 agent 忙 → 不排空;更新的一版仍是待生效。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    completion.reject("agent_runtime_verify_failed");
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    expect(state?.changes).toEqual({ model: "kaya/b" });
  });

  it("取消更新的同字段编辑后,在途失败仍可重试在途的值", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => completion.promise)
      .mockImplementationOnce(() => Promise.resolve({ applied: ["model"], failed: [] }));
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" }); // dispatch A
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/b" }); // 新的同字段编辑
    cancelAgentRuntimeConfig("p1"); // 取消新版

    completion.reject("agent_runtime_verify_failed");
    await flushPromises();

    const failed = getAgentRuntimeConfigState("p1");
    expect(failed?.phase).toBe("error");
    // 取消新版后,在途的值被恢复成可重试的待生效值。
    expect(failed?.changes).toEqual({ model: "kaya/a" });

    retryAgentRuntimeConfig("p1");
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p1", "kimi-code", { model: "kaya/a" });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("resolved 结果报 not_idle 时保持 pending 并阻断重试", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    completion.resolve({
      applied: [],
      failed: [{ field: "model", code: "agent_runtime_not_idle" }],
    });
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    expect(state?.changes).toEqual({ model: "kaya/a" });

    // 重复的 idle 报告不得立刻重试(无紧密重试循环)。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
  });

  it("resolved 结果报 waiting 时保持 pending 并阻断重试", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    completion.resolve({
      applied: [],
      failed: [{ field: "model", code: "agent_runtime_waiting" }],
    });
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    expect(state?.changes).toEqual({ model: "kaya/a" });

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
  });

  it("resolved 结果报 instance_changed 时作废记录", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    completion.resolve({
      applied: [],
      failed: [{ field: "model", code: "agent_runtime_instance_changed" }],
    });
    await flushPromises();

    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("自动执行只在 non-idle → idle 边沿触发;已经在 idle 时保存仍立即执行", async () => {
    const first = deferred<RuntimeConfigApplyResult>();
    const second = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    installAgentRuntimeConfigExecutor(executor);

    // 忙碌时保存只排队,零写入。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    expect(executor).not.toHaveBeenCalled();

    // 边沿:running → idle → 执行一次。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);

    // 重复的 idle 报告不是边沿 → 不重复触发。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);

    // 已经在 idle 的另一个 pane:保存即执行一次(不依赖 idle 边沿)。
    seedAgent({ paneId: "p2", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p2", "kimi-code", { model: "kaya/b" });
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p2", "kimi-code", { model: "kaya/b" });
  });

  // ── Task 1 review round 2 回归用例(2026-10-29)──────────────────────

  it("resolved 报 busy 时保持 pending、不重复启动执行", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    completion.resolve({
      applied: [],
      failed: [{ field: "model", code: "agent_runtime_busy" }],
    });
    await flushPromises();

    // busy 是瞬时态(另一次执行在途):保持待生效,不得转 error。
    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    expect(state?.changes).toEqual({ model: "kaya/a" });

    // 不得重复启动执行器:重复的 idle 报告也不触发。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
  });

  it("rejected 报 busy 时保持 pending、不重复启动执行", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn().mockImplementation(() => completion.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
    completion.reject("agent_runtime_busy");
    await flushPromises();

    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("pending");
    expect(state?.error).toBeUndefined();
    expect(state?.changes).toEqual({ model: "kaya/a" });

    // 不得重复启动执行器。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
    expect(state?.retryable).toBe(true);
    retryAgentRuntimeConfig("p1");
    expect(executor).toHaveBeenCalledTimes(2);
  });

  it("执行成功后仍有更新的工作:当前空闲则恰好再执行一次", async () => {
    const first = deferred<RuntimeConfigApplyResult>();
    const second = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" }); // dispatch #1
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" }); // 在途期间的新版
    expect(executor).toHaveBeenCalledTimes(1);

    first.resolve({ applied: ["model"], failed: [] });
    await flushPromises();

    // 结算后仍有更新的待生效工作,且 agent 仍空闲 → 恰好再执行一次
    //(不依赖新的 idle 边沿)。
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p1", "kimi-code", {
      permission: "plan",
    });

    second.resolve({ applied: ["permission"], failed: [] });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("旧执行失败但仍有更新的工作:空闲时再执行一次,且不带上过期错误", async () => {
    const first = deferred<RuntimeConfigApplyResult>();
    const second = deferred<RuntimeConfigApplyResult>();
    const executor = vi
      .fn()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" }); // dispatch #1
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" }); // 在途期间的新版

    first.reject("agent_runtime_verify_failed");
    await flushPromises();

    // 更新的一版仍待生效,不被旧失败打成 error;空闲 → 恰好再执行一次。
    const state = getAgentRuntimeConfigState("p1");
    expect(state?.error).toBeUndefined();
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor.mock.calls[1]?.[2]).toMatchObject({ permission: "plan" });

    second.resolve({ applied: ["permission"], failed: [] });
    await flushPromises();
    // 旧执行失败的那个字段仍未生效,留在待生效集合里等后续重试。
    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({ model: "kaya/a" });
  });

  // ── 2026-10-30 Task 5 fix round 1:实例身份 ──
  //
  // agent_id 分不出「同一种 agent 的两个实例」—— Kimi A 退出、Kimi B 在
  // 同一个 pane 顶上时 agent_id 不变。队列必须按**实例**判:守卫里的实例
  // 与当前实例不符 → 拒收;执行时把期望代号交给后端复核。

  it("守卫的实例身份与当前实例不符 → 拒收(不入队、不执行)", () => {
    const executor = vi.fn();
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    // 守卫记的是另一个实例(同类型换过)→ 旧意图不得入队。
    saveAgentRuntimeConfig(
      "p1",
      "kimi-code",
      { permission: "plan" },
      { instanceId: "kimi-code #999" },
    );
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
    expect(executor).not.toHaveBeenCalled();
  });

  it("记录实例身份,并把期望实例代号交给执行器(后端执行前复核)", () => {
    const executor = vi.fn().mockResolvedValue({
      applied: ["permission"],
      failed: [],
    });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig(
      "p1",
      "kimi-code",
      { permission: "plan" },
      { instanceId: "kimi-code #1", expectedGeneration: "4242:0" },
    );
    expect(getAgentRuntimeConfigState("p1")?.instanceId).toBe("kimi-code #1");
    expect(getAgentRuntimeConfigState("p1")?.expectedGeneration).toBe("4242:0");
    // 执行器拿到期望代号 → 后端能在执行前发现「实例已换」并零写入。
    expect(executor).toHaveBeenCalledWith(
      "p1",
      "kimi-code",
      { permission: "plan" },
      "4242:0",
    );
  });

  it("没有期望代号时执行器仍是老的三参调用(老执行器语义不变)", () => {
    const executor = vi.fn().mockResolvedValue({
      applied: ["permission"],
      failed: [],
    });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" });
    expect(executor).toHaveBeenCalledWith("p1", "kimi-code", {
      permission: "plan",
    });
    expect(executor.mock.calls[0]).toHaveLength(3);
  });

  it("后端报 instance_changed 时作废记录(实例已换,旧意图不重试)", async () => {
    const executor = vi.fn().mockRejectedValue("agent_runtime_instance_changed");
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig(
      "p1",
      "kimi-code",
      { permission: "plan" },
      { instanceId: "kimi-code #1", expectedGeneration: "4242:0" },
    );
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
    expect(executor).toHaveBeenCalledTimes(1);
  });

  // ── 2026-10-30 Task 5 fix round 2:跨代保存 ──
  //
  // 代号 A 的待生效记录 + 代号 B 的新保存 = **两个不同的实例**。旧字段
  // 绝不能被带到 B 上执行 —— 整条旧记录作废,新记录只含新保存的内容。

  it("跨代保存:代号不同的新保存 → 旧记录整条作废,只执行新保存的内容", () => {
    const executor = vi.fn().mockResolvedValue({
      applied: [],
      failed: [],
    });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    // 第一版:实例 A(代号 100)—— permission 待生效。
    saveAgentRuntimeConfig(
      "p1",
      "kimi-code",
      { permission: "plan" },
      { instanceId: "kimi-code #1", expectedGeneration: "100:0" },
    );
    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({
      permission: "plan",
    });

    // 第二版:实例 B(代号 200)—— watcher 没看见替换,前端实例 ID 没变。
    saveAgentRuntimeConfig(
      "p1",
      "kimi-code",
      { model: "kaya/b" },
      { instanceId: "kimi-code #1", expectedGeneration: "200:0" },
    );

    // 旧记录整条作废:只剩新保存的内容,代号也是新的。
    const state = getAgentRuntimeConfigState("p1");
    expect(state?.changes).toEqual({ model: "kaya/b" });
    expect(state?.expectedGeneration).toBe("200:0");

    // 空闲 → 只执行 B 的内容(不得带上 A 的 permission)。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    expect(executor).toHaveBeenCalledTimes(1);
    expect(executor).toHaveBeenCalledWith(
      "p1",
      "kimi-code",
      { model: "kaya/b" },
      "200:0",
    );
  });

  // ── 2026-10-30 最终评审 IMPORTANT 6:显式保存解除阻断 ──────────────
  //
  // 后端报 not_idle / waiting / busy 是**上一次**执行的瞬时结论。用户
  // 又保存了一次 = 新的显式意图,必须**立刻**再试一次;否则它会一直
  // 卡到「agent 离开 idle 再回来」的那条边沿 —— agent 一直空闲时那条
  // 边沿永远不会来(用户看到的就是「保存了但什么都没发生」)。

  it("瞬时 not_idle 之后的**新显式保存**立即再执行一次", async () => {
    const executor = vi
      .fn()
      .mockRejectedValueOnce("agent_runtime_not_idle")
      .mockResolvedValue({ applied: ["permission"], failed: [] });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    // 第一次保存:后端说 not_idle(瞬时)。
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" });
    await flushPromises();
    expect(executor).toHaveBeenCalledTimes(1);
    // 阻断态:意图仍在待生效(没有失败、没有作废)。
    const blockedState = getAgentRuntimeConfigState("p1");
    expect(blockedState?.phase).toBe("pending");
    expect(blockedState?.changes).toEqual({ permission: "plan" });

    // 第二次保存(新的显式意图)→ **立刻**再执行一次。
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "never ask" });
    expect(executor).toHaveBeenCalledTimes(2);
    expect(executor).toHaveBeenLastCalledWith("p1", "kimi-code", {
      permission: "never ask",
    });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("自动触发仍然只认 idle 边沿(重复的 idle 报告不重复执行)", async () => {
    const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" });
    await flushPromises();
    expect(executor).not.toHaveBeenCalled();

    // 第一次 idle 边沿 → 执行一次(被 not_idle 挡回)。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    await flushPromises();
    expect(executor).toHaveBeenCalledTimes(1);

    // 重复的 idle 报告**不是**边沿 → 不得紧密重试。
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    await flushPromises();
    expect(executor).toHaveBeenCalledTimes(1);
  });

  // CRITICAL 1(2026-10-30 最终评审):代号是**不透明字符串**。数值形态
  // 在真实系统上会溢出 u64 / 超出 JS 安全整数范围 —— 经 IPC 往返被舍入
  // → 假「实例已换」。这条锁住「前端逐字比对,不做数值解释」。
  it("代号是字符串:超过 2^53 的数值部分逐字保留,不发生舍入", () => {
    const executor = vi.fn().mockResolvedValue({
      applied: ["permission"],
      failed: [],
    });
    installAgentRuntimeConfigExecutor(executor);

    // macOS 形态的启动时间(`tvsec << 20 | tvusec/1000`)。
    const macosStartedAt = (1787000000n << 20n) | 123456n;
    const generation = `4242:${macosStartedAt}`;
    expect(BigInt(generation.split(":")[1]!)).toBe(macosStartedAt);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    saveAgentRuntimeConfig(
      "p1",
      "kimi-code",
      { permission: "plan" },
      { instanceId: "kimi-code #1", expectedGeneration: generation },
    );
    expect(getAgentRuntimeConfigState("p1")?.expectedGeneration).toBe(generation);
    // 执行器拿到的就是原样的字符串(没有变成 number)。
    expect(executor).toHaveBeenCalledWith(
      "p1",
      "kimi-code",
      { permission: "plan" },
      generation,
    );
  });

  it("同一代的连续保存仍然按字段合并(不误伤 latest-wins)", () => {
    const executor = vi.fn().mockResolvedValue({
      applied: [],
      failed: [],
    });
    installAgentRuntimeConfigExecutor(executor);

    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    const guard = { instanceId: "kimi-code #1", expectedGeneration: "100:0" };
    saveAgentRuntimeConfig("p1", "kimi-code", { permission: "plan" }, guard);
    saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" }, guard);
    // 同代 → 字段合并(不是替换)。
    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({
      permission: "plan",
      model: "kaya/a",
    });
    expect(getAgentRuntimeConfigState("p1")?.expectedGeneration).toBe("100:0");
  });

  it("原生拒绝证据只留在当前失败记录，并随实例作废弃置", async () => {
    const first = deferred<RuntimeConfigApplyResult>();
    const second = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn()
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    installAgentRuntimeConfigExecutor(executor);
    const evidence = {
      model_alias: "kaya/deepseek-v4-1-flash",
      available_values: ["low", "medium", "high", "xhigh"],
    };

    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    saveAgentRuntimeConfig("p1", "codex", { thinking: "max" }, { expectedGeneration: "42:1" });
    first.resolve({
      applied: [],
      failed: [{ field: "thinking", code: "agent_runtime_unsupported", evidence }],
    });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")?.evidence).toEqual(evidence);

    retryAgentRuntimeConfig("p1");
    second.resolve({
      applied: [],
      failed: [{ field: "thinking", code: "agent_runtime_instance_changed" }],
    });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("旧执行的原生拒绝不得覆盖同一记录里的新意图", async () => {
    const completion = deferred<RuntimeConfigApplyResult>();
    const next = deferred<RuntimeConfigApplyResult>();
    const executor = vi.fn()
      .mockImplementationOnce(() => completion.promise)
      .mockImplementationOnce(() => next.promise);
    installAgentRuntimeConfigExecutor(executor);
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    saveAgentRuntimeConfig("p1", "codex", { thinking: "max" });
    saveAgentRuntimeConfig("p1", "codex", { thinking: "high" });
    completion.resolve({
      applied: [],
      failed: [{
        field: "thinking",
        code: "agent_runtime_unsupported",
        evidence: { model_alias: "kaya/a", available_values: ["low", "high"] },
      }],
    });
    await flushPromises();
    expect(getAgentRuntimeConfigState("p1")?.evidence).toBeUndefined();
    expect(getAgentRuntimeConfigState("p1")?.changes).toEqual({ thinking: "high" });
  });

  it("畸形证据 wire 按无证据处理，不让记录卡在 applying", async () => {
    const executor = vi.fn().mockResolvedValue({
      applied: [],
      failed: [{
        field: "thinking",
        code: "agent_runtime_unsupported",
        evidence: { model_alias: "kaya/a", available_values: null } as never,
      }],
    });
    installAgentRuntimeConfigExecutor(executor);
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    saveAgentRuntimeConfig("p1", "codex", { thinking: "max" });
    await flushPromises();
    const state = getAgentRuntimeConfigState("p1");
    expect(state?.phase).toBe("error");
    expect(state?.evidence).toBeUndefined();
  });

  it("12s 检查 non-idle 仍排剩余 45s 窗口；45s 检查 non-idle 零写且不再排", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);

      // agent 仍在活动(processRunningAgents 已清 blocked 位):
      // 12s 兜底触发时非 idle —— 不得丢第二次机会,按相对延迟排剩余 45s。
      // 基线含 store debounce 定时器(种子会重臂它),只在推进后看增量:
      // debounce 会在 12s 推进内烧掉,重排成功 → 恰好剩 45s 兜底这一把。
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
      expect(vi.getTimerCount()).toBe(1); // 剩余 45s 窗口已重排

      // 45s 兜底触发时仍 non-idle:零写入、不再排程(保留待生效,等真实边沿)。
      await vi.advanceTimersByTimeAsync(45_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");

      // 有界:之后任何时长都不再自动尝试。
      await vi.advanceTimersByTimeAsync(600_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("兜底不升级为显式路径：blocked 来自显式保存，兜底仍走自动执行器并保留代号", async () => {
    vi.useFakeTimers();
    try {
      const automatic = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      const explicit = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(automatic, explicit);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig(
        "p1",
        "kimi-code",
        { model: "kaya/a" },
        { expectedGeneration: "9:9" },
      );
      await flushPromises();
      expect(explicit).toHaveBeenCalledTimes(1);

      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      // 兜底是自动重试:自动执行器被调用,显式执行器不得被复用;
      // 期望代号随兜底 dispatch 一路带到后端复核。
      expect(automatic).toHaveBeenCalledTimes(1);
      expect(automatic).toHaveBeenLastCalledWith(
        "p1",
        "kimi-code",
        { model: "kaya/a" },
        "9:9",
      );
      expect(explicit).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("兜底启动后立即发布 applying：订阅者在 promise settle 前就能看到", async () => {
    vi.useFakeTimers();
    try {
      const completion = deferred<RuntimeConfigApplyResult>();
      const executor = vi
        .fn()
        .mockRejectedValueOnce("agent_runtime_not_idle")
        .mockImplementationOnce(() => completion.promise);
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();

      let notifications = 0;
      const unsubscribe = subscribeAgentRuntimeConfig(() => {
        notifications += 1;
      });
      await vi.advanceTimersByTimeAsync(12_000);
      // 兜底已真实启动执行:相位立即是 applying,且订阅者已被通知
      // (不等到 settle)。
      expect(executor).toHaveBeenCalledTimes(2);
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("applying");
      expect(notifications).toBeGreaterThanOrEqual(1);

      completion.resolve({ applied: ["model"], failed: [] });
      await flushPromises();
      expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
      unsubscribe();
    } finally {
      vi.useRealTimers();
    }
  });

  it("真实 idle 边沿启动执行后清掉剩余兜底窗口：边沿与 timer 不重复触发", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);

      // 12s 兜底时 non-idle → 重排剩余 45s(debounce 在推进内烧掉,
      // 恰剩重排出来的这一把)。
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(1);

      // 真实 idle 边沿驱动一次执行:剩余兜底窗口必须被清掉,
      // 不得在它到期时再触发一次(机会已被边沿消耗)。
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(2);
      await vi.advanceTimersByTimeAsync(600_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("兜底未能启动时原样恢复 blocked/retryable 并保留剩余窗口", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_busy");
      const uninstall = installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig("p1", "kimi-code", { model: "kaya/a" });
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
      // busy 结算:保持 pending 且 retryable=true(写域暂忙可直接重试)。
      expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
      expect(getAgentRuntimeConfigState("p1")?.retryable).toBe(true);

      // 卸载 executor 后 12s 兜底触发:零写入;busy 结算的 retryable 不得
      // 被吞,且仍排剩余 45s 窗口(相对第二次时机不丢)。
      uninstall();
      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
      let state = getAgentRuntimeConfigState("p1");
      expect(state?.phase).toBe("pending");
      expect(state?.retryable).toBe(true);
      expect(vi.getTimerCount()).toBe(1);

      // 45s 窗口用尽:仍零写,保留 pending + retryable 等手动重试。
      await vi.advanceTimersByTimeAsync(45_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);
      state = getAgentRuntimeConfigState("p1");
      expect(state?.phase).toBe("pending");
      expect(state?.retryable).toBe(true);

      // 恢复执行器后手动 retry 走显式路径。
      const explicit = vi.fn().mockResolvedValue({ applied: ["model"], failed: [] });
      installAgentRuntimeConfigExecutor(executor, explicit);
      retryAgentRuntimeConfig("p1");
      expect(explicit).toHaveBeenCalledTimes(1);
      await flushPromises();
    } finally {
      vi.useRealTimers();
    }
  });

  it("重排的兜底窗口在记录作废时一并清掉，不留孤儿定时器", async () => {
    vi.useFakeTimers();
    try {
      const executor = vi.fn().mockRejectedValue("agent_runtime_not_idle");
      installAgentRuntimeConfigExecutor(executor);
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
      saveAgentRuntimeConfig(
        "p1",
        "kimi-code",
        { model: "kaya/a" },
        { expectedGeneration: "1:0" },
      );
      await flushPromises();

      // 12s 兜底 non-idle → 重排 45s(debounce 在推进内烧掉,恰剩一把)。
      seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
      await vi.advanceTimersByTimeAsync(12_000);
      await flushPromises();
      expect(vi.getTimerCount()).toBe(1);

      // 换代保存:旧记录(连同它那把已重排的兜底定时器)整条作废。
      // 本模块记录不进 zustand store,保存不会重臂 debounce → 清零。
      saveAgentRuntimeConfig(
        "p1",
        "kimi-code",
        { model: "kaya/b" },
        { expectedGeneration: "2:0" },
      );
      expect(vi.getTimerCount()).toBe(0);
      await vi.advanceTimersByTimeAsync(600_000);
      await flushPromises();
      expect(executor).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });
});

it("显式保存只用当前用户通道，等待 idle 的配置用自动通道", async () => {
  const automatic = vi.fn().mockResolvedValue({ applied: ["thinking"], failed: [] });
  const explicit = vi.fn().mockResolvedValue({ applied: ["thinking"], failed: [] });
  installAgentRuntimeConfigExecutor(automatic, explicit);
  seedAgent({ paneId: "p1", state: "idle" });
  saveAgentRuntimeConfig("p1", "kimi-code", { thinking: "on" });
  expect(explicit).toHaveBeenCalledTimes(1);
  expect(automatic).not.toHaveBeenCalled();
  await flushPromises();
  seedAgent({ paneId: "p2", state: "running" });
  saveAgentRuntimeConfig("p2", "kimi-code", { thinking: "on" });
  seedAgent({ paneId: "p2", state: "idle" });
  expect(automatic).toHaveBeenCalledTimes(1);
  expect(explicit).toHaveBeenCalledTimes(1);
});

it("暂停恢复前撤销同实例未发出的配置意图，之后 idle 不重放", async () => {
  const automatic = vi.fn().mockResolvedValue({ applied: ["thinking"], failed: [] });
  installAgentRuntimeConfigExecutor(automatic);
  seedAgent({ paneId: "p1", state: "running" });
  saveAgentRuntimeConfig("p1", "kimi-code", { thinking: "on" }, { expectedGeneration: "42:100" });
  invokeMock.mockResolvedValue(undefined);
  await resumeAutomaticContinuation({ tab_id: "p1", agent_id: "kimi-code", generation: "42:100", automation_scope: { scope_id: "scope", revision: "2", state: "paused" } } as ObservationInstance);
  seedAgent({ paneId: "p1", state: "idle" });
  expect(automatic).not.toHaveBeenCalled();
  expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
});
