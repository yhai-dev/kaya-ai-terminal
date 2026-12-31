import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  __resetAgentActivityForTests,
  clearAgentActivity,
  clearAllAgentActivity,
  getAgentActivity,
  recordAgentActivity,
} from "../agentActivity";

// agentActivity 是无依赖叶子模块(per-tab「最近 watcher 状态」锚点:
// codingMode 写、llm 读),不需要 store / tauri mock。模块级 Map 跨用例
// 残留,每个用例前显式清空;时间戳断言走 fake timers,不写墙钟阈值。
describe("agentActivity", () => {
  beforeEach(() => {
    __resetAgentActivityForTests();
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("写入后可读回:kind 原样、at 是数字时间戳", () => {
    recordAgentActivity("tab-1", "waiting");
    const activity = getAgentActivity("tab-1");
    expect(activity).toBeDefined();
    expect(activity?.kind).toBe("waiting");
    expect(typeof activity?.at).toBe("number");
  });

  it("未记录的 tab 返回 undefined", () => {
    expect(getAgentActivity("tab-never")).toBeUndefined();
  });

  it("at 记录的是写入时刻的 Date.now()", () => {
    vi.setSystemTime(1_700_000_000_000);
    recordAgentActivity("tab-1", "agent_appeared");
    expect(getAgentActivity("tab-1")?.at).toBe(1_700_000_000_000);
  });

  it("多 tab 各自独立:kind 互不串扰,清除一个不影响另一个", () => {
    recordAgentActivity("tab-a", "waiting");
    recordAgentActivity("tab-b", "agent_exited");
    expect(getAgentActivity("tab-a")?.kind).toBe("waiting");
    expect(getAgentActivity("tab-b")?.kind).toBe("agent_exited");

    clearAgentActivity("tab-a");
    expect(getAgentActivity("tab-a")).toBeUndefined();
    expect(getAgentActivity("tab-b")?.kind).toBe("agent_exited");
  });

  it("同一 tab 后写覆盖先写,时间戳同步更新", () => {
    vi.setSystemTime(1_000_000);
    recordAgentActivity("tab-1", "busy");
    vi.setSystemTime(2_000_000);
    recordAgentActivity("tab-1", "idle");
    expect(getAgentActivity("tab-1")).toEqual({ kind: "idle", at: 2_000_000 });
  });

  it("kind 不做校验/规整,未知 kind 原样透传", () => {
    // 消费侧(llm.ts 透传进 agent_target → Rust agent_binding.rs 查短
    // 标签)对未知 kind 不附状态句 —— 前提是这里原样存,模块层不吞不改。
    recordAgentActivity("tab-1", "some_future_kind");
    expect(getAgentActivity("tab-1")?.kind).toBe("some_future_kind");
  });

  it("clearAgentActivity 对未记录的 tab 是 no-op(不抛、不影响其他 tab)", () => {
    recordAgentActivity("tab-1", "busy");
    expect(() => clearAgentActivity("tab-never")).not.toThrow();
    expect(getAgentActivity("tab-1")?.kind).toBe("busy");
  });

  it("clearAllAgentActivity 全量清理(新会话入口语义)", () => {
    recordAgentActivity("tab-1", "idle");
    recordAgentActivity("tab-2", "busy");
    clearAllAgentActivity();
    expect(getAgentActivity("tab-1")).toBeUndefined();
    expect(getAgentActivity("tab-2")).toBeUndefined();
  });

  it("__resetAgentActivityForTests 与全清同效(测试卫生 API)", () => {
    recordAgentActivity("tab-1", "waiting");
    recordAgentActivity("tab-2", "agent_appeared");
    __resetAgentActivityForTests();
    expect(getAgentActivity("tab-1")).toBeUndefined();
    expect(getAgentActivity("tab-2")).toBeUndefined();
  });

  it("字段名契约:返回对象恰好是 { kind, at }", () => {
    // llm.ts 组 agent_target.recent_activity 时读 activity.kind /
    // activity.at(→ at_ms)—— 这对字段名是 codingMode ↔ llm 的
    // 隐式契约,改名不会编译错(动态查表),只会静默丢状态句,这里锁死。
    recordAgentActivity("tab-1", "waiting");
    const activity = getAgentActivity("tab-1");
    expect(Object.keys(activity!).sort()).toEqual(["at", "kind"]);
    expect(typeof activity!.kind).toBe("string");
    expect(typeof activity!.at).toBe("number");
  });
});
