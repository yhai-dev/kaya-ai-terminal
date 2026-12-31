// agents 目录缓存单飞(2026-11-15 独立复审):
//  - 单飞只合并「同代同时在途」的调用;需要新快照的调用方(恢复栏发现
//    缓存缺当前 agent id)必须能强制发起新探测,不复用安装前发起的旧代际;
//  - __resetAgentsCacheForTests 之后,旧代际在途探测彻底失去发布权
//    (不得回填 cachedAgents),否则前一用例的结果会漏进后一用例。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  __resetAgentsCacheForTests,
  getCachedAgents,
  refreshAgentsCache,
} from "../agentsCache";

interface PendingProbe {
  resolve: (value: unknown) => void;
  reject: (reason: unknown) => void;
}

function agent(id: string) {
  return { id, display_name: id };
}

/** 每次 agents_list 都留一个未决句柄,由测试显式 resolve。 */
function deferProbes(): PendingProbe[] {
  const pending: PendingProbe[] = [];
  invokeMock.mockImplementation((command: string) => {
    if (command !== "agents_list") return Promise.resolve(undefined);
    return new Promise((resolve, reject) => {
      pending.push({
        resolve: (value) => resolve(value),
        reject: (reason) => reject(reason),
      });
    });
  });
  return pending;
}

const probeCalls = () =>
  invokeMock.mock.calls.filter(([command]) => command === "agents_list").length;

beforeEach(() => {
  __resetAgentsCacheForTests();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
});

afterEach(() => {
  __resetAgentsCacheForTests();
  vi.restoreAllMocks();
});

describe("refreshAgentsCache — 单飞", () => {
  it("同代同时在途调用合并为一次探测", async () => {
    const pending = deferProbes();
    const a = refreshAgentsCache();
    const b = refreshAgentsCache();
    await Promise.resolve();
    expect(probeCalls()).toBe(1);
    pending[0]!.resolve({ agents: [agent("kimi-code")], warnings: [] });
    await expect(a).resolves.toMatchObject({ agents: [{ id: "kimi-code" }] });
    await expect(b).resolves.toMatchObject({ agents: [{ id: "kimi-code" }] });
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["kimi-code"]);
    // 探测落地后槽位释放:新调用发起新探测。
    refreshAgentsCache();
    await Promise.resolve();
    expect(probeCalls()).toBe(2);
  });

  it("强制新快照不复用安装前发起的旧代际在途探测", async () => {
    const pending = deferProbes();
    // 安装完成前发起的探测(旧代际)。
    const beforeInstall = refreshAgentsCache();
    await Promise.resolve();
    expect(probeCalls()).toBe(1);
    // 恢复栏发现缓存缺当前 agent → 强制新探测。
    const forced = refreshAgentsCache({ force: true });
    await Promise.resolve();
    expect(probeCalls()).toBe(2);
    // 安装后的新探测先落地。
    pending[1]!.resolve({ agents: [agent("kimi-code"), agent("codex")], warnings: [] });
    await expect(forced).resolves.toMatchObject({
      agents: [{ id: "kimi-code" }, { id: "codex" }],
    });
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["kimi-code", "codex"]);
    // 旧代际迟到结果不得覆盖较新的快照。
    pending[0]!.resolve({ agents: [agent("kimi-code")], warnings: [] });
    await expect(beforeInstall).resolves.toMatchObject({ agents: [{ id: "kimi-code" }] });
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["kimi-code", "codex"]);
  });

  it("cache 为空时强制新快照不复用普通在途探测", async () => {
    // 原漏洞:cache=null 时没有任何「已发布快照」可供比较,旧实现用
    // 代际大小判断,安装前发起的普通探测会被 force 当成新的复用。
    const pending = deferProbes();
    expect(getCachedAgents()).toBeNull();
    void refreshAgentsCache(); // 安装前发起的普通探测(在途)
    await Promise.resolve();
    expect(probeCalls()).toBe(1);

    const forced = refreshAgentsCache({ force: true });
    await Promise.resolve();
    expect(probeCalls()).toBe(2); // 必须新探测
    pending[1]!.resolve({ agents: [agent("kimi-code")], warnings: [] });
    await expect(forced).resolves.toMatchObject({ agents: [{ id: "kimi-code" }] });
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["kimi-code"]);

    // 旧普通探测迟到:旧代际无发布权,不得覆盖新快照。
    pending[0]!.resolve({ agents: [], warnings: [] });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["kimi-code"]);
  });

  it("已发布旧快照 + 普通在途探测:强制新快照不复用它,且同批强制只打一次 IPC", async () => {
    const pending = deferProbes();
    // 旧快照先落地(安装前)。
    const stale = refreshAgentsCache();
    await Promise.resolve();
    pending[0]!.resolve({ agents: [], warnings: [] });
    await stale;
    expect(getCachedAgents()).toEqual([]);
    // 先有一个普通探测在途(仍是旧代际)—— 强制调用不复用它。
    void refreshAgentsCache();
    await Promise.resolve();
    expect(pending).toHaveLength(2);
    const forcedA = refreshAgentsCache({ force: true });
    await Promise.resolve();
    expect(pending).toHaveLength(3);
    // 第二个恢复栏同时发现缺 agent:复用同一个**强制**探测,不再打 IPC。
    const forcedB = refreshAgentsCache({ force: true });
    await Promise.resolve();
    expect(pending).toHaveLength(3);
    // 普通调用也可复用 force 发起的探测(它比缓存新),不额外打 IPC。
    void refreshAgentsCache();
    await Promise.resolve();
    expect(pending).toHaveLength(3);
    pending[2]!.resolve({ agents: [agent("codex")], warnings: [] });
    await expect(forcedA).resolves.toMatchObject({ agents: [{ id: "codex" }] });
    await expect(forcedB).resolves.toMatchObject({ agents: [{ id: "codex" }] });
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["codex"]);
  });
});

describe("__resetAgentsCacheForTests — 代际隔离", () => {
  it("reset 后在途探测不得回填缓存", async () => {
    const pending = deferProbes();
    const inFlight = refreshAgentsCache();
    await Promise.resolve();
    expect(probeCalls()).toBe(1);
    __resetAgentsCacheForTests();
    pending[0]!.resolve({ agents: [agent("kimi-code")], warnings: [] });
    await expect(inFlight).resolves.toMatchObject({ agents: [{ id: "kimi-code" }] });
    expect(getCachedAgents()).toBeNull();
    // reset 后发起的探测独立生效。
    const next = refreshAgentsCache();
    await Promise.resolve();
    pending[1]!.resolve({ agents: [agent("codex")], warnings: [] });
    await next;
    expect(getCachedAgents()?.map((entry) => entry.id)).toEqual(["codex"]);
  });
});
