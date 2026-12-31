import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { newChatSession } from "../newChatSession";
import { useStore } from "../store";
import {
  __resetGrantsForTests,
  handleControlGrantRequest,
  isGranted,
  respondGrantRequest,
} from "../controlGrants";
import * as tauri from "../tauri";
import {
  getAgentActivity,
  recordAgentActivity,
} from "../agentActivity";

const stopAgentMock = vi.fn();
const runAgentMock = vi.fn();
// runAgent 也要给出:controlGrants 的 auto-resume 会在 respond 后动态
// import("./llm") 取 runAgent —— 缺这个导出会打一条 console.error 噪音
// (R3:全量套件 stderr 干净化)。
vi.mock("../llm", () => ({
  stopAgent: () => stopAgentMock(),
  runAgent: (...args: unknown[]) => runAgentMock(...args),
}));
// 2026-09-18(E35):newChatSession 会调 codingMode 的会话级清理入口。
// mock 掉整个 codingMode 模块 —— 真实实现深度依赖 ../llm(上面 mock 只
// 给 stopAgent/runAgent 两个导出),且清理行为本身由 codingMode.test.ts
// 的 E35 用例覆盖,这里只锁定「调用过」。
const clearCodingModeMock = vi.hoisted(() => vi.fn());
vi.mock("../codingMode", () => ({
  clearCodingModeForNewSession: () => clearCodingModeMock(),
}));

describe("newChatSession", () => {
  beforeEach(() => {
    stopAgentMock.mockClear();
    clearCodingModeMock.mockClear();
    __resetGrantsForTests();
    useStore.setState({
      messages: [{ id: "m1", role: "user", content: "hi", createdAt: 0 }],
      currentConversationId: "c_old",
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("calls stopAgent then starts a new chat session", () => {
    const before = useStore.getState().chatSessionId;
    newChatSession();
    expect(stopAgentMock).toHaveBeenCalledTimes(1);
    expect(useStore.getState().chatSessionId).not.toBe(before);
    expect(useStore.getState().messages).toEqual([]);
    expect(useStore.getState().currentConversationId).toBe("");
  });

  // 2026-08-28(Minor-3):新会话全清「最近状态」锚点 —— 跨会话残留会让
  // 新会话的绑定前缀引用旧会话的 watcher 事实。
  it("新会话清全部最近状态锚点(Minor-3)", () => {
    recordAgentActivity("tab-1", "idle");
    recordAgentActivity("tab-2", "agent_exited");
    newChatSession();
    expect(getAgentActivity("tab-1")).toBeUndefined();
    expect(getAgentActivity("tab-2")).toBeUndefined();
  });

  // Coding 的绑定恢复快照是会话语义,新会话必须清理。
  it("新会话调 clearCodingModeForNewSession 清 coding 模式模块级状态(E35)", () => {
    newChatSession();
    expect(clearCodingModeMock).toHaveBeenCalledTimes(1);
  });

  // 孤儿对账(2026-08-17 修复):带着 pending 授权卡片开新会话时,
  // Rust 侧仍在等 control_grant_respond —— 卡片自动重发进新会话,
  // 用户仍能做出决策。
  it("带着 pending 授权卡片开新会话:卡片重发,用户仍可 respond", async () => {
    vi.spyOn(tauri, "controlGrantRespond").mockResolvedValue(undefined);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
    });
    newChatSession();
    const card = useStore.getState().messages.find((m) => m.grantRequest);
    expect(card?.grantRequest).toMatchObject({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      status: "pending",
    });
    await respondGrantRequest(card!.id, true);
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-1",
      "kimi-code",
      9200,
      true,
    );
    expect(isGranted("tab-1")).toBe(true);
  });

  it("flushes new chatSessionId to localStorage synchronously across reloads", () => {
    const before = useStore.getState().chatSessionId;
    newChatSession();
    const persisted = JSON.parse(localStorage.getItem("kaya") || "null");
    expect(persisted?.state?.chatSessionId).toBe(useStore.getState().chatSessionId);
    expect(persisted?.state?.chatSessionId).not.toBe(before);
    expect(persisted?.state?.currentConversationId).toBe("");
  });
});
