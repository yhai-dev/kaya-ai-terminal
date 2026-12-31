import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { collectPendingDecisions, answerWaitingDecision, pendingCandidates, usePendingDecisions } from "../pendingDecisions";
import { captureInteractionSource } from "../interactionIdentity";
import { applyInteractionEvent, getRunningAgent, __resetRunningAgentsForTests, type RunningAgentInfo } from "../runningAgents";
import { useStore, type Message } from "../store";
import { invokeMock } from "../../test/setup";
import { __seedPeerDeviceForTest } from "../peerSync";

const agent: RunningAgentInfo = {
  paneId: "remote:dev:t1", agentId: "kimi-code", displayName: "Kimi Code",
  instanceId: "Kimi Code #1", instanceNumber: 1, seq: 1, state: "waiting", excerpt: "Approve?",
  excerptSticky: false, options: [{ key: "1", label: "Approve" }],
  origin: { deviceId: "dev", deviceName: "Mac" }, generation: "g1", waitingToken: "w1",
};
function notice(source?: RunningAgentInfo): Message {
  const interactionNotice = {
    tab_id: agent.paneId, tab_label: agent.instanceId, agent_id: agent.agentId,
    excerpt: agent.excerpt, options: agent.options, status: "pending" as const,
  };
  return { id: "notice", role: "assistant", content: "", createdAt: 1,
    interactionNotice: source ? captureInteractionSource(interactionNotice, source) : interactionNotice };
}

describe("pending decision projection", () => {
  it("merges a waiting fact and its notice only with captured authoritative identity", () => {
    expect(collectPendingDecisions([agent], [notice(agent)])).toMatchObject([
      { kind: "message", messageId: "notice", category: "interaction" },
    ]);
    expect(collectPendingDecisions([agent], [notice()])).toHaveLength(2);
  });

  it("does not guess by pane, name or project when the instance has changed", () => {
    expect(collectPendingDecisions([{ ...agent, generation: "g2", waitingToken: "w2" }], [notice(agent)]))
      .toMatchObject([{ kind: "waiting" }]);
  });

  it("removes an answered notice without exposing the same waiting fact again", () => {
    const message = notice(agent);
    message.interactionNotice = { ...message.interactionNotice!, status: "answered" };
    expect(collectPendingDecisions([agent], [message])).toEqual([]);
  });

  it("counts a three-task proposal once and excludes ordinary messages and terminal decisions", () => {
    const draft: Message = { id: "tasks", role: "assistant", content: "", createdAt: 2,
      taskDraft: { status: "pending", tasks: [{ title: "a" }, { title: "b" }, { title: "c" }] } };
    expect(collectPendingDecisions([{ ...agent, state: "running" }], [draft, {
      ...draft, id: "done", taskDraft: { ...draft.taskDraft!, status: "confirmed" },
    }, { id: "text", role: "assistant", content: "task", createdAt: 3 }]))
      .toEqual([{ kind: "message", messageId: "tasks", category: "task-draft" }]);
  });

  it("covers all six message categories without counting expired proposals", () => {
    const base = { role: "assistant" as const, content: "", createdAt: 1 };
    const messages = [
      { ...base, id: "g", grantRequest: { status: "pending" } },
      { ...base, id: "c", configEditRequest: { status: "pending" } },
      notice(),
      { ...base, id: "t", taskDraft: { status: "pending", tasks: [] } },
      { ...base, id: "s", scheduleRequest: { status: "pending" } },
      { ...base, id: "o", configOptimizeProposal: { status: "pending" } },
      { ...base, id: "e", configOptimizeProposal: { status: "expired" } },
    ] as Message[];
    expect(collectPendingDecisions([], messages).map((item) => item.kind === "message" && item.category))
      .toEqual(["grant", "config-edit", "interaction", "task-draft", "schedule", "config-optimize"]);
  });
});

describe("pending scan cost under streaming deltas", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    useStore.setState(useStore.getInitialState());
  });

  // 带访问器的快照:读 messages[index] 会记一次槽位读取,读消息字段会记一次
  // 字段读取。用它们证明「未变前缀不再被判定」,而不是只测某一层缓存。
  function tracked(items: Message[]) {
    const slots = items.map(() => 0);
    const array = [...items];
    items.forEach((item, index) => Object.defineProperty(array, index, {
      get() { slots[index] += 1; return item; },
      enumerable: true,
      configurable: true,
    }));
    return { array: array as readonly Message[], slots };
  }
  function message(id: string, fields: { decision: boolean }, counter: { fields: number }): Message {
    return Object.defineProperty(
      { id, role: "assistant", content: id, createdAt: 1 },
      "grantRequest",
      { get() { counter.fields += 1; return fields.decision ? { status: "pending" } : undefined; } },
    ) as Message;
  }

  it("reuses the unchanged prefix instead of re-judging its slots", () => {
    const counter = { fields: 0 };
    const settled = message("settled", { decision: false }, counter);
    const deciding = message("deciding", { decision: true }, counter);
    const streaming = (content: string): Message =>
      ({ id: "stream", role: "assistant", content, createdAt: 3 });
    const first = tracked([settled, deciding, streaming("")]);
    expect(pendingCandidates(first.array)).toEqual([deciding]);
    expect(first.slots).toEqual([1, 1, 1]);
    const judged = counter.fields;
    expect(judged).toBe(2);
    // 同一份快照的多个订阅者:零额外读取。
    expect(pendingCandidates(first.array)).toEqual([deciding]);
    expect(first.slots).toEqual([1, 1, 1]);
    // 流式 delta 只换末尾槽位:未变前缀只做一次身份比较,不再判定消息字段;
    // 候选按身份复用(不走第二遍)。
    const second = tracked([settled, deciding, streaming("t0")]);
    expect(pendingCandidates(second.array)).toEqual([deciding]);
    expect(second.slots).toEqual([1, 1, 1]);
    expect(counter.fields).toBe(judged);
    // 再下一个 delta:新数组的未变槽位读取恒为 1,字段判定仍为 0。
    const third = tracked([settled, deciding, streaming("t1")]);
    expect(pendingCandidates(third.array)).toEqual([deciding]);
    expect(third.slots).toEqual([1, 1, 1]);
    expect(counter.fields).toBe(judged);
  });

  it("falls back to a full scan when the prefix breaks on insert or removal", () => {
    const counter = { fields: 0 };
    const first = message("first", { decision: false }, counter);
    const deciding = message("deciding", { decision: true }, counter);
    pendingCandidates(tracked([first, deciding]).array);
    const afterJudged = counter.fields;
    // 中间插入:前缀在第一个不同处断开,插入点之后重新判定。
    const inserted = message("inserted", { decision: true }, counter);
    expect(pendingCandidates(tracked([first, inserted, deciding]).array)).toEqual([inserted, deciding]);
    // 断点之后重扫:新消息要判定;旧候选命中按消息身份的判定缓存,不重读字段。
    expect(counter.fields).toBe(afterJudged + 1);
    // 删除候选:新快照里没有它,计数随之消失。
    expect(pendingCandidates(tracked([first, inserted]).array)).toEqual([inserted]);
  });

  it("does not re-read unchanged messages for every streaming delta", () => {
    let reads = 0;
    const settled = Object.defineProperty(
      { id: "settled", role: "assistant", content: "earlier turn", createdAt: 1 },
      "grantRequest",
      { get() { reads += 1; return undefined; } },
    ) as Message;
    const streaming: Message = { id: "stream", role: "assistant", content: "", createdAt: 2 };
    useStore.setState({ messages: [settled, streaming] });
    const { result } = renderHook(() => usePendingDecisions());
    expect(result.current).toEqual([]);
    const baseline = reads;
    for (let i = 0; i < 5; i++) {
      act(() => useStore.setState((state) => ({
        messages: [state.messages[0], { ...state.messages[1], content: `t${i}` }],
      })));
    }
    expect(reads).toBe(baseline);
    // 缓存只按消息身份命中:换成新的待决卡片仍然立刻进计数。
    act(() => useStore.setState((state) => ({
      messages: [state.messages[0], { ...state.messages[1], grantRequest: { status: "pending" } } as Message],
    })));
    expect(result.current).toMatchObject([{ kind: "message", messageId: "stream", category: "grant" }]);
  });
});

describe("waiting decision identity", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    __resetRunningAgentsForTests();
    useStore.setState(useStore.getInitialState());
    __seedPeerDeviceForTest({ device_id: "dev", device_name: "Mac", online: true,
      protocol_v: 2, incompatible_version: false, last_seen_ms: 1 });
    applyInteractionEvent({ kind: "waiting", tab_id: agent.paneId, agent_id: agent.agentId,
      excerpt: agent.excerpt, options: agent.options }, agent.origin,
    { generation: "g1", waitingToken: "w1", accessMode: "control" });
  });

  it("rejects an old remote menu before dispatch", async () => {
    const captured = getRunningAgent(agent.paneId)!;
    applyInteractionEvent({ kind: "waiting", tab_id: agent.paneId, agent_id: agent.agentId,
      excerpt: agent.excerpt, options: agent.options }, agent.origin,
    { generation: "g1", waitingToken: "w2" });
    await answerWaitingDecision(captured, "1");
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
  });

  it("submits a current menu once while its first response is in flight", async () => {
    let finish!: (value: string) => void;
    invokeMock.mockImplementation((command) => command === "peer_interaction_answer"
      ? new Promise<string>((resolve) => { finish = resolve; }) : Promise.resolve());
    const captured = getRunningAgent(agent.paneId)!;
    const first = answerWaitingDecision(captured, "1");
    const second = answerWaitingDecision(captured, "1");
    expect(invokeMock.mock.calls.filter(([name]) => name === "peer_interaction_answer")).toHaveLength(1);
    finish("Approved");
    await Promise.all([first, second]);
  });

  it("a waiting agent without choices has no answer operation", async () => {
    await answerWaitingDecision({ ...getRunningAgent(agent.paneId)!, options: [] }, "1");
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
  });

  it("rejects an earlier occurrence of an identical local menu", async () => {
    useStore.getState().setTerminalTabs([{
      id: "tab", activePaneId: "p", layout: { kind: "leaf", paneId: "p" }, createdAt: 1,
      panes: { p: { id: "p", sessionId: "s", title: "shell", cwd: "/tmp", status: "alive",
        hasForeground: true, createdAt: 1 } },
    }]);
    const event = { kind: "waiting" as const, tab_id: "p", agent_id: agent.agentId,
      excerpt: agent.excerpt, options: agent.options };
    applyInteractionEvent(event);
    const captured = getRunningAgent("p")!;
    applyInteractionEvent({ ...event, kind: "resolved" });
    applyInteractionEvent(event);
    await answerWaitingDecision(captured, "1", "s");
    expect(invokeMock).not.toHaveBeenCalledWith("interaction_answer", expect.anything());
    await answerWaitingDecision(getRunningAgent("p")!, "1", "s");
    expect(invokeMock).toHaveBeenCalledWith("interaction_answer", { tabId: "p", key: "1" });
  });
});
