import { beforeEach, describe, expect, it, vi } from "vitest";

const runAgentMock = vi.hoisted(() => vi.fn());
const handoffMocks = vi.hoisted(() => ({
  takePendingDispatch: vi.fn(),
  takePendingReport: vi.fn(),
  dispatchAgentTodoNow: vi.fn(),
}));
const handoffImport = vi.hoisted(() => ({
  started: null as Promise<void> | null,
  release: null as Promise<void> | null,
  markStarted: null as (() => void) | null,
}));

vi.mock("../llm", () => ({ runAgent: runAgentMock }));
function mockHandoffImport(): void {
  vi.doMock("../handoffDispatch", async () => {
    handoffImport.markStarted?.();
    await handoffImport.release;
    return handoffMocks;
  });
}

describe("controlGrants 异步代际", () => {
  beforeEach(() => {
    vi.resetModules();
    vi.restoreAllMocks();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    handoffMocks.takePendingDispatch.mockReset().mockReturnValue(null);
    handoffMocks.takePendingReport.mockReset().mockReturnValue(false);
    handoffMocks.dispatchAgentTodoNow.mockReset();
  });

  it("handoff import 返回前撤销:旧批准不得继续 fire", async () => {
    let releaseImport!: () => void;
    let markImportStarted!: () => void;
    handoffImport.release = new Promise<void>((resolve) => {
      releaseImport = resolve;
    });
    handoffImport.started = new Promise<void>((resolve) => {
      markImportStarted = resolve;
    });
    handoffImport.markStarted = markImportStarted;
    mockHandoffImport();

    const { useStore } = await import("../store");
    const tauri = await import("../tauri");
    const control = await import("../controlGrants");
    useStore.setState({
      messages: [],
      llmStreaming: false,
      shellAlive: true,
      codingMode: true,
      terminal: { tabs: [], activeTabId: "" },
      currentConversationId: "c_test",
    });
    vi.spyOn(tauri, "controlGrantRespond").mockResolvedValue(undefined);
    await control.handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = useStore.getState().messages.find((message) => message.grantRequest)!;

    const responding = control.respondGrantRequest(card.id, true);
    await handoffImport.started;
    control.removeGrant("tab-1");
    releaseImport();
    await responding;
    await vi.dynamicImportSettled();

    expect(runAgentMock).not.toHaveBeenCalled();
    expect(control.__deferredResumeCountForTests()).toBe(0);
  });

  it("两个批准竞争 handoff import:只让较新的批准自动继续", async () => {
    let releaseImport!: () => void;
    let markImportStarted!: () => void;
    handoffImport.release = new Promise<void>((resolve) => {
      releaseImport = resolve;
    });
    handoffImport.started = new Promise<void>((resolve) => {
      markImportStarted = resolve;
    });
    handoffImport.markStarted = markImportStarted;
    mockHandoffImport();

    const { useStore } = await import("../store");
    const tauri = await import("../tauri");
    const control = await import("../controlGrants");
    useStore.setState({
      messages: [],
      llmStreaming: false,
      shellAlive: true,
      codingMode: true,
      terminal: { tabs: [], activeTabId: "" },
      currentConversationId: "c_test",
    });
    vi.spyOn(tauri, "controlGrantRespond").mockResolvedValue(undefined);
    await control.handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const cardA = useStore.getState().messages.find((message) => message.grantRequest)!;
    const respondingA = control.respondGrantRequest(cardA.id, true);
    await handoffImport.started;

    await control.handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "claude-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const cardB = useStore
      .getState()
      .messages.find((message) => message.grantRequest?.status === "pending")!;
    const respondingB = control.respondGrantRequest(cardB.id, true);
    releaseImport();
    await Promise.all([respondingA, respondingB]);
    await vi.dynamicImportSettled();

    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("claude-code");
    expect(runAgentMock.mock.calls[0]![0].userText).not.toContain("kimi-code");
  });

  it("新批准走 dispatch 早退:旧 busy 回调仍须失效", async () => {
    let releaseImport!: () => void;
    let markImportStarted!: () => void;
    handoffImport.release = new Promise<void>((resolve) => {
      releaseImport = resolve;
    });
    handoffImport.started = new Promise<void>((resolve) => {
      markImportStarted = resolve;
    });
    handoffImport.markStarted = markImportStarted;
    mockHandoffImport();

    const { useStore } = await import("../store");
    const tauri = await import("../tauri");
    const control = await import("../controlGrants");
    useStore.setState({
      messages: [],
      llmStreaming: true,
      shellAlive: true,
      codingMode: true,
      terminal: { tabs: [], activeTabId: "" },
      currentConversationId: "c_test",
    });
    vi.spyOn(tauri, "controlGrantRespond").mockResolvedValue(undefined);
    await control.handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const cardA = useStore.getState().messages.find((message) => message.grantRequest)!;
    const respondingA = control.respondGrantRequest(cardA.id, true);
    await handoffImport.started;
    releaseImport();
    await respondingA;

    let resolveBusy!: (outcome: string) => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveBusy = resolve;
        }),
    );
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    handoffMocks.takePendingDispatch.mockReturnValue("todo-b");
    await control.handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "claude-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const cardB = useStore
      .getState()
      .messages.find((message) => message.grantRequest?.status === "pending")!;
    await control.respondGrantRequest(cardB.id, true);
    expect(handoffMocks.dispatchAgentTodoNow).toHaveBeenCalledWith("todo-b");

    resolveBusy("busy");
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(control.__deferredResumeCountForTests()).toBe(0);
  });
});
