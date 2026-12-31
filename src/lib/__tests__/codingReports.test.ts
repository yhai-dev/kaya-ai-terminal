import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { useAuth } from "../auth";
import {
  applyAgentStatusSnapshot, applyInteractionEvent, listRunningAgents,
  __resetRunningAgentsForTests,
} from "../runningAgents";
import type { TuiInteractionPayload } from "../tauri";
import { setTestLocale, invokeMock } from "../../test/setup";
import { withSelfInducedStreamingReset } from "../streamingReset";

const runAgentMock = vi.hoisted(() => vi.fn());
const queueTurnMock = vi.hoisted(() => vi.fn((): object | null => null));
vi.mock("../llm", () => ({
  runAgent: runAgentMock,
  isLocalBaseUrl: () => false,
}));
vi.mock("../handoffDispatch", () => ({ getActiveQueueTurn: queueTurnMock }));

import {
  queueCodingOverviewReport, queueCodingInteractionReport, queueCodingAgyStatusReport,
  clearCodingReports, resumeCodingReportsAfterTurn,
} from "../codingReports";
import { subscribeNativeObservation } from "../nativeObservationStore";
import { followAgent, startSupervision } from "../supervision";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../peerSync";

const paid = {
  user_id: "u", provider: "wechat", plan: "trial", status: "active", has_access: true,
  trial_expires_at: "2099-01-01T00:00:00Z", subscription_expires_at: null,
};

function seedPane(paneId: string, agentId = "codex", state: "running" | "idle" | "waiting" = "running") {
  useStore.setState((s) => ({
    terminal: { ...s.terminal, tabs: [...s.terminal.tabs, {
      id: paneId, layout: { kind: "leaf", paneId }, activePaneId: paneId, createdAt: 1,
      panes: { [paneId]: {
        id: paneId, sessionId: `pty-${paneId}`, title: paneId, cwd: "~/project",
        hasForeground: true, status: "alive", createdAt: 1,
      } },
    }] },
  }));
  const previous = listRunningAgents().filter((a) => !a.origin && a.paneId !== paneId);
  applyAgentStatusSnapshot([
    ...previous.map((a) => ({ tab_id: a.paneId, agent_id: a.agentId, display_name: a.displayName, state: a.state, excerpt: a.excerpt, options: a.options })),
    {
      tab_id: paneId,
      agent_id: agentId,
      display_name: agentId === "codex" ? "Codex" : agentId === "antigravity-cli" ? "Antigravity CLI" : "Kimi Code",
      state,
      excerpt: "",
      options: [],
    },
  ]);
}

function event(kind: TuiInteractionPayload["kind"], paneId = "p1", excerpt = "测试全部通过"): TuiInteractionPayload {
  return { kind, tab_id: paneId, agent_id: "codex", excerpt, options: kind === "waiting" ? [{ key: "1", label: "Allow once" }] : [] };
}

function deliver(evt: TuiInteractionPayload) {
  applyInteractionEvent(evt);
  queueCodingInteractionReport(evt);
}

async function flush(ms = 500) {
  await vi.advanceTimersByTimeAsync(ms);
}

describe("Coding 低频只读汇报", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    clearCodingReports();
    __resetRunningAgentsForTests();
    __resetPeerSyncForTests();
    setTestLocale("zh-CN");
    queueTurnMock.mockReturnValue(null);
    runAgentMock.mockReset().mockImplementation(async () => {
      useStore.getState().setLLMStreaming(true);
      return "started";
    });
    useStore.setState((s) => ({
      codingMode: true, llmStreaming: false, chatSessionId: "chat-a", currentConversationId: "conv-a",
      agentTarget: null, pendingAgentTargetNote: null,
      terminal: { ...s.terminal, tabs: [] },
      llm: { ...s.llm, provider: "openai-compatible", baseUrl: "https://api.example.com/v1", apiKey: "configured" },
    }));
    useAuth.setState({ settled: true, snapshot: paid as never });
  });

  afterEach(() => {
    clearCodingReports();
    vi.clearAllTimers();
    vi.useRealTimers();
    setTestLocale("zh-CN");
  });

  it("开启后汇报所有本机实例，保持用户绑定与换绑便签", async () => {
    seedPane("p1", "codex", "idle");
    seedPane("p2", "kimi-code", "running");
    seedPane("native-only", "antigravity-cli", "running");
    applyAgentStatusSnapshot([
      { tab_id: "p1", agent_id: "codex", display_name: "Codex", state: "idle", excerpt: "", options: [] },
      { tab_id: "p2", agent_id: "kimi-code", display_name: "Kimi Code", state: "running", excerpt: "", options: [] },
      {
        tab_id: "native-only",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
        agy_status: { session_id: "pty-native-only", generation: "99:1", revision: "1", state: "working" },
      },
    ]);
    applyInteractionEvent({ ...event("idle", "remote:d:p"), agent_id: "codex" }, { deviceId: "d", deviceName: "远程" }, { generation: "1:opaque" });
    applyInteractionEvent({ ...event("idle", "remote:d:r-agy"), agent_id: "antigravity-cli" }, { deviceId: "d", deviceName: "远程" }, { generation: "2:opaque" });
    const target = { tabId: "p2", agentId: "kimi-code", displayName: "Kimi Code", label: "Kimi Code #2" };
    useStore.setState({ agentTarget: target, pendingAgentTargetNote: "用户换绑便签" });
    queueCodingOverviewReport();
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    const args = runAgentMock.mock.calls[0]![0];
    expect(args).toMatchObject({ messageKind: "host", mustReply: true, readOnlyReport: true });
    expect(args.userText).toContain('"tab_id":"p1"');
    expect(args.userText).toContain('"tab_id":"native-only"');
    expect(args.userText).toContain('"read_only":true');
    expect(args.userText).toContain('"writable":false');
    expect(args.userText).toContain('"agy_status":"working"');
    expect(args.userText).not.toContain("r-agy");
    expect(args.userText).toContain('"tab_id":"p2"');
    expect(args.userText).toContain('"cwd":"~/project"');
    expect(args.userText).toContain('"state":"idle"');
    expect(args.userText).toContain('"state":"running"');
    expect(args.userText).not.toContain("remote:d:p");
    expect(useStore.getState().agentTarget).toEqual(target);
    expect(useStore.getState().pendingAgentTargetNote).toBe("用户换绑便签");
  });

  it("空工作区仍发出一次开启反馈，重复请求合并", async () => {
    queueCodingOverviewReport();
    queueCodingOverviewReport();
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("[]");
  });

  it("同一开启代际的 overview 只汇报一次，关闭重开后可重新汇报", async () => {
    queueCodingOverviewReport();
    await flush();
    useStore.getState().setLLMStreaming(false);
    queueCodingOverviewReport();
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
    useStore.getState().setCodingMode(false);
    useStore.getState().setCodingMode(true);
    queueCodingOverviewReport();
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  it("首次创建 conversation 不作废报告身份，仍保持同代际只发一次", async () => {
    useStore.setState({ currentConversationId: "" });
    runAgentMock.mockImplementationOnce(async () => {
      useStore.getState().setLLMStreaming(true);
      useStore.setState({ currentConversationId: "new-conversation" });
      return "started";
    });
    queueCodingOverviewReport();
    await flush();
    useStore.getState().setLLMStreaming(false);
    queueCodingOverviewReport();
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("多个 Agent 的 idle / waiting 合并，等待只读不代答", async () => {
    seedPane("p1");
    seedPane("p2");
    deliver(event("idle", "p1", "测试通过"));
    deliver(event("waiting", "p2", "需要批准"));
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    const args = runAgentMock.mock.calls[0]![0];
    expect(args.userText).toContain("测试通过");
    expect(args.userText).toContain("需要批准");
    expect(args.userText).toContain("terminal_read");
    expect(args.readOnlyReport).toBe(true);
  });

  it("同 pane 只汇报最新 waiting，不转述被替代的 idle", async () => {
    seedPane("p1");
    deliver(event("idle", "p1", "旧结果"));
    deliver(event("waiting", "p1", "新菜单"));
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("新菜单");
    expect(runAgentMock.mock.calls[0]![0].userText).not.toContain("旧结果");
  });

  it("用户回合在途时只登记，收尾后短暂让位再补发", async () => {
    seedPane("p1");
    useStore.getState().setLLMStreaming(true);
    deliver(event("idle"));
    await flush(20_000);
    expect(runAgentMock).not.toHaveBeenCalled();
    useStore.getState().setLLMStreaming(false);
    expect(runAgentMock).not.toHaveBeenCalled();
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("恢复或起跑失败的显示复位不启动待发报告，真实收尾才唤醒", async () => {
    seedPane("p1");
    useStore.getState().setLLMStreaming(true);
    deliver(event("idle"));
    withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
    await flush(20_000);
    expect(runAgentMock).not.toHaveBeenCalled();
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("已确认的队列回合占位优先于自动报告", async () => {
    seedPane("p1");
    queueTurnMock.mockReturnValue({ phase: "dispatch" });
    deliver(event("idle"));
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
    queueTurnMock.mockReturnValue(null);
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await flush(1_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it.each(["busy", "resolved", "agent_exited"] as const)("%s 取消此前待发事实", async (kind) => {
    seedPane("p1");
    useStore.getState().setLLMStreaming(true);
    deliver(event("idle"));
    deliver(event(kind));
    useStore.getState().setLLMStreaming(false);
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("busy / appeared / status_update 本身不启动回合", async () => {
    seedPane("p1");
    for (const kind of ["busy", "agent_appeared", "status_update"] as const) deliver(event(kind));
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("远端 idle / waiting 不进入本机自动读屏链", async () => {
    for (const kind of ["idle", "waiting"] as const) {
      const evt = event(kind, "remote:d:p");
      applyInteractionEvent(evt, { deviceId: "d", deviceName: "远程" }, { generation: "1:opaque" });
      queueCodingInteractionReport(evt);
    }
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("同一静止 idle 在收尾回填后不重复，busy 之后可再次跟进", async () => {
    seedPane("p1");
    deliver(event("idle"));
    await flush();
    useStore.getState().setLLMStreaming(false);
    deliver(event("idle"));
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
    deliver(event("busy"));
    deliver(event("idle"));
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  it("overview 覆盖当前 idle 与 waiting，不因回填再起第二回合", async () => {
    seedPane("p1");
    deliver(event("idle"));
    queueCodingOverviewReport();
    await flush();
    useStore.getState().setLLMStreaming(false);
    deliver(event("idle"));
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("waiting 打断上一轮 idle 去重，即使菜单很快关闭且结果文字相同也跟进", async () => {
    seedPane("p1");
    deliver(event("idle"));
    await flush();
    useStore.getState().setLLMStreaming(false);
    deliver(event("waiting"));
    deliver(event("idle"));
    await flush(11_000);
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  it("旧 Agent 的迟到退出不会取消已换代实例的待发报告", async () => {
    seedPane("p1");
    applyInteractionEvent({ ...event("idle"), agent_id: "kimi-code" });
    queueCodingInteractionReport({ ...event("idle"), agent_id: "kimi-code" });
    deliver(event("agent_exited"));
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    expect(runAgentMock.mock.calls[0]![0].userText).toContain('"agent_id":"kimi-code"');
  });

  it("短时间内的新结果保留但限频，聚合期间继续更新最新结果", async () => {
    seedPane("p1");
    deliver(event("idle", "p1", "第一轮"));
    await flush();
    useStore.getState().setLLMStreaming(false);
    deliver(event("busy"));
    deliver(event("idle", "p1", "第二轮"));
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    deliver(event("idle", "p1", "第二轮补充"));
    await flush(11_000);
    expect(runAgentMock).toHaveBeenCalledTimes(2);
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("第二轮补充");
  });

  it.each(["mode", "session", "conversation", "clear"] as const)("%s 变化作废待发与 import 窗口内的旧工作", async (change) => {
    seedPane("p1");
    deliver(event("idle"));
    // 同步推进 timer，只让异步 import 入队，随后立即撤销。
    vi.advanceTimersByTime(500);
    if (change === "mode") {
      useStore.getState().setCodingMode(false);
      useStore.getState().setCodingMode(true);
    } else if (change === "session") useStore.setState({ chatSessionId: "chat-b" });
    else if (change === "conversation") useStore.setState({ currentConversationId: "conv-b" });
    else clearCodingReports();
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it.each(["closed", "pty_replaced", "agent_replaced"] as const)("%s 使旧实例结果失效", async (change) => {
    seedPane("p1");
    deliver(event("idle"));
    if (change === "closed") useStore.getState().setTerminalTabs([]);
    else if (change === "agent_replaced") applyInteractionEvent({ ...event("idle"), agent_id: "kimi-code" });
    else useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: s.terminal.tabs.map((t) => ({ ...t, panes: { ...t.panes, p1: { ...t.panes.p1!, sessionId: "new-pty" } } })) } }));
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("等待用户长回合超过 TTL 后不补发陈旧结果", async () => {
    seedPane("p1");
    useStore.getState().setLLMStreaming(true);
    deliver(event("idle"));
    await flush(6 * 60_000);
    useStore.getState().setLLMStreaming(false);
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("auth 尚未落定时保留开启报告，落定后仅发一次", async () => {
    useAuth.setState({ settled: false, snapshot: null });
    queueCodingOverviewReport();
    await flush();
    expect(runAgentMock).not.toHaveBeenCalled();
    useAuth.setState({ settled: true, snapshot: paid as never });
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("英文界面使用英文报告指令与显示摘要", async () => {
    setTestLocale("en");
    queueCodingOverviewReport();
    await flush();
    const args = runAgentMock.mock.calls[0]![0];
    expect(args.userText).toContain("terminal_read");
    expect(args.userText).not.toContain("Coding 模式");
    expect(args.displayText).not.toContain("正在");
    expect(args.displayText).not.toContain("hostWorkspaceReport");
  });

  it("大量结果只保留最近有界 pane，模型输入仍为完整 JSON 且不超过输入预算", async () => {
    useStore.getState().setLLMStreaming(true);
    for (let index = 0; index < 80; index++) {
      const paneId = `p${index}`;
      seedPane(paneId);
      deliver(event("idle", paneId, "中🙂".repeat(2_000)));
    }
    useStore.getState().setLLMStreaming(false);
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    const text = runAgentMock.mock.calls[0]![0].userText as string;
    expect(text).toContain('"tab_id":"p79"');
    expect(text).not.toContain('"tab_id":"p0"');
    expect(new TextEncoder().encode(text).length).toBeLessThan(32_768);
    const rows = JSON.parse(text.slice(text.indexOf("\n[") + 1)) as object[];
    expect(rows.length).toBe(64);
  });

  it.each(["no_key", "no_auth"] as const)("%s 时不发模型也不产生重试循环", async (reason) => {
    if (reason === "no_key") useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "" } }));
    if (reason === "no_auth") useAuth.setState({ snapshot: null });
    queueCodingOverviewReport();
    await flush(60_000);
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // 桌面 Chat 统一付费/7天试用门禁：过期后无论 BYOK 还是内置模型均不空转调用 runAgent。
  it("已登录但无付费 + BYOK → 60s 内不调用 runAgent", async () => {
    useAuth.setState({
      snapshot: { ...paid, has_access: false, trial_expires_at: null } as never,
    });
    queueCodingOverviewReport();
    await flush(60_000);
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // 同矩阵的负向半区:无付费但选中内置模型(yunhou)→ 内置付费门必拒,
  // 60s 内不得调用模型(不空转重试)。
  it("已登录但无付费 + 内置模型(yunhou)→ 60s 内不调用 runAgent", async () => {
    useAuth.setState({
      snapshot: { ...paid, has_access: false, trial_expires_at: null } as never,
    });
    useStore.setState((s) => ({ llm: { ...s.llm, provider: "yunhou" } }));
    queueCodingOverviewReport();
    await flush(60_000);
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("普通 Chat 的 llm_chat 起跑拒绝释放容量后，真实 runAgent 失败沿会促评待发报告", async () => {
    seedPane("p1");
    const actual = await vi.importActual<typeof import("../llm")>("../llm");
    let rejectChat!: (reason: Error) => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_chat") {
        return new Promise((_resolve, reject) => { rejectChat = reject; });
      }
      return undefined;
    });
    const ordinary = actual.runAgent({ userText: "普通用户回合" });
    for (let i = 0; i < 20 && !invokeMock.mock.calls.some((call) => call[0] === "llm_chat"); i++) {
      await Promise.resolve();
    }
    expect(invokeMock.mock.calls.some((call) => call[0] === "llm_chat")).toBe(true);
    deliver(event("idle"));
    rejectChat(new Error("synthetic start failure"));
    await expect(ordinary).resolves.toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);

    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    expect(runAgentMock.mock.calls[0]![0]).toMatchObject({ readOnlyReport: true, messageKind: "host" });
  });

  it("runAgent 晚到 busy 等真实回合收尾，不由显示自复位循环重试", async () => {
    seedPane("p1");
    runAgentMock.mockImplementationOnce(async () => {
      useStore.getState().setLLMStreaming(true);
      withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
      return "busy";
    }).mockResolvedValueOnce("failed");
    deliver(event("idle"));
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
    // IM 完成时显示可能已经是 false，不能靠人为制造 streaming 沿唤醒。
    resumeCodingReportsAfterTurn();
    resumeCodingReportsAfterTurn();
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
    await flush(60_000);
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  it("真实收尾通知不能复活已清理会话的待发报告", async () => {
    seedPane("p1");
    runAgentMock.mockResolvedValueOnce("busy");
    deliver(event("idle"));
    await flush();
    clearCodingReports();
    resumeCodingReportsAfterTurn();
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it.each(["mode", "session", "pane", "busy"] as const)("runAgent 起跑 await 内的 %s 变化使回调拒绝旧报告", async (change) => {
    seedPane("p1");
    let release!: () => void;
    runAgentMock.mockImplementationOnce(async (args: { isReportCurrent?: () => boolean }) => {
      useStore.getState().setLLMStreaming(true);
      await new Promise<void>((resolve) => { release = resolve; });
      const current = args.isReportCurrent?.() ?? true;
      withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
      return current ? "started" : "failed";
    });
    deliver(event("idle"));
    await flush();
    const args = runAgentMock.mock.calls[0]![0];
    expect(args.isReportCurrent?.()).toBe(true);
    if (change === "mode") useStore.getState().setCodingMode(false);
    else if (change === "session") useStore.setState({ chatSessionId: "chat-b" });
    else if (change === "pane") useStore.getState().setTerminalTabs([]);
    else deliver(event("busy"));
    expect(args.isReportCurrent?.()).toBe(false);
    release();
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("事实持续变化时重试有界，不会每 250ms 空转", async () => {
    seedPane("p1", "codex", "idle");
    let attempts = 0;
    runAgentMock.mockImplementation(async (args: { isReportCurrent?: () => boolean }) => {
      attempts += 1;
      useStore.getState().setLLMStreaming(true);
      // 每次起跑都让事实变化 → 报告必然失效（持续 churn）。
      applyAgentStatusSnapshot([{
        tab_id: "p1", agent_id: "codex", display_name: "Codex",
        state: "idle", excerpt: `第 ${attempts} 次变化`, options: [],
      }]);
      const current = args.isReportCurrent?.() ?? true;
      withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
      return current ? "started" : "failed";
    });
    queueCodingOverviewReport();
    await flush(60_000);
    // 重试次数有界：不能每 250ms 新建/中止一次 Rust 会话直到 TTL。
    expect(runAgentMock.mock.calls.length).toBeLessThanOrEqual(4);
    // 但开启汇报不能永久丢失：预算用尽后仍要交付。
    expect(runAgentMock.mock.calls.length).toBeGreaterThan(1);
    const delivered = runAgentMock.mock.results.map((result) => result.value);
    await expect(delivered[delivered.length - 1]).resolves.toBe("started");
  });

  it("开启报告在起跑中状态变化后重新取整体事实，只重试失效的那次", async () => {
    seedPane("p1", "codex", "idle");
    let release!: () => void;
    runAgentMock.mockImplementationOnce(async (args: { isReportCurrent?: () => boolean }) => {
      useStore.getState().setLLMStreaming(true);
      await new Promise<void>((resolve) => { release = resolve; });
      const current = args.isReportCurrent?.() ?? true;
      withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
      return current ? "started" : "failed";
    });
    queueCodingOverviewReport();
    await flush();
    const args = runAgentMock.mock.calls[0]![0];
    deliver(event("busy"));
    expect(args.isReportCurrent?.()).toBe(false);
    release();
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
    expect(runAgentMock.mock.calls[1]![0].userText).toContain('"state":"running"');
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  it("旧报告起跑时关闭重开，旧自复位后仍唤醒新代际整体报告", async () => {
    seedPane("p1", "codex", "idle");
    let release!: () => void;
    runAgentMock.mockImplementationOnce(async (args: { isReportCurrent?: () => boolean }) => {
      useStore.getState().setLLMStreaming(true);
      await new Promise<void>((resolve) => { release = resolve; });
      const current = args.isReportCurrent?.() ?? true;
      withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
      return current ? "started" : "failed";
    });
    queueCodingOverviewReport();
    await flush();
    const oldArgs = runAgentMock.mock.calls[0]![0];
    useStore.getState().setCodingMode(false);
    useStore.getState().setCodingMode(true);
    queueCodingOverviewReport();
    expect(oldArgs.isReportCurrent()).toBe(false);
    // 新报告排入时 streaming 仍由旧起跑占用，必须等旧 owner 自复位。
    expect(useStore.getState().llmStreaming).toBe(true);
    release();
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
    expect(runAgentMock.mock.calls[1]![0].userText).toContain('"tab_id":"p1"');
  });

  it("起跑 await 中的新等待替换旧 idle，旧回合失败不清掉新请求", async () => {
    seedPane("p1");
    let release!: () => void;
    runAgentMock.mockImplementationOnce(async (args: { isReportCurrent?: () => boolean }) => {
      useStore.getState().setLLMStreaming(true);
      await new Promise<void>((resolve) => { release = resolve; });
      const current = args.isReportCurrent?.() ?? true;
      withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
      return current ? "started" : "failed";
    });
    deliver(event("idle", "p1", "旧结果"));
    await flush();
    const args = runAgentMock.mock.calls[0]![0];
    deliver(event("waiting", "p1", "新菜单"));
    expect(args.isReportCurrent?.()).toBe(false);
    release();
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("新菜单");
    expect(runAgentMock.mock.calls[1]![0].userText).not.toContain("旧结果");
  });

  it("followAgent 后即使监督快照尚未返回，Coding 旧汇报也立即停发", async () => {
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") return { instances: [], reports: [] };
      return undefined;
    });
    const stopSup = startSupervision();
    try {
      await vi.advanceTimersByTimeAsync(0);
      seedPane("p1", "codex", "idle");
      await followAgent({
        pane_id: "p1",
        agent_id: "codex",
        pty_session_id: "pty-p1",
        generation: "42:1",
        provider_id: "p",
        model_id: "m",
        task: "",
        max_tokens: 100,
        max_nanousd: 1000,
        input_nanousd_per_token: 1,
        output_nanousd_per_token: 1,
        locale: "zh-CN",
      });
      deliver(event("idle", "p1", "已完成"));
      await flush();
      expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      stopSup();
    }
  });

  it("本机实例通过 nativeObservationStore 提供代际时，旧代际监督不误压制新代际", async () => {
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") {
        return {
          instances: [{ id: "rel-old", pane_id: "p1", generation: "42:1", status: "active", issue: null }],
          reports: [],
        };
      }
      if (command === "agents_observation_feed_snapshot") {
        return {
          epoch: "e1",
          revision: "1",
          value: {
            instances: [{ pane_id: "p1", agent_id: "codex", session_id: "pty-p1", generation: "42:2", projection: null }],
          },
        };
      }
      return undefined;
    });
    const stopObs = subscribeNativeObservation(() => {});
    const stopSup = startSupervision();
    try {
      seedPane("p1", "codex", "running");
      for (let i = 0; i < 8; i += 1) await Promise.resolve();
      deliver(event("waiting", "p1", "需要确认"));
      await flush();
      expect(runAgentMock).toHaveBeenCalledOnce();
    } finally {
      stopObs();
      stopSup();
    }
  });

  it("Finding #19: followAgent 后 supervision_snapshot 瞬态失败仍持续压制 Coding 汇报与刷新，直到权威快照确认监督已结束", async () => {
    let snapshotBehavior: "empty" | "fail" = "empty";
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") {
        if (snapshotBehavior === "fail") {
          throw new Error("transient_snapshot_error");
        }
        return { instances: [], reports: [] };
      }
      return undefined;
    });
    const stopSup = startSupervision();
    try {
      await vi.advanceTimersByTimeAsync(0);
      seedPane("p1", "codex", "idle");

      // 在流式期间先入队一条旧待发报告，随后启用监督且 snapshot 瞬态失败
      useStore.getState().setLLMStreaming(true);
      deliver(event("idle", "p1", "监督前入队的旧结果"));
      snapshotBehavior = "fail";
      await followAgent({
        pane_id: "p1",
        agent_id: "codex",
        pty_session_id: "pty-p1",
        generation: "42:1",
        provider_id: "p",
        model_id: "m",
        task: "",
        max_tokens: 100,
        max_nanousd: 1000,
        input_nanousd_per_token: 1,
        output_nanousd_per_token: 1,
        locale: "zh-CN",
      });
      await vi.advanceTimersByTimeAsync(0);

      // 放开 streaming 并追加新事件 + 尝试 overview flush：瞬态失败期间全部压制
      useStore.getState().setLLMStreaming(false);
      deliver(event("waiting", "p1", "瞬态失败期间到达的新等待"));
      queueCodingOverviewReport();
      await flush(10_000);
      expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      stopSup();
    }

    // 验证有界重试窗口内收到权威空快照后，Coding 汇报恢复放行
    let mode: "empty" | "fail" = "empty";
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") {
        if (mode === "fail") throw new Error("transient_snapshot_error");
        return { instances: [], reports: [] };
      }
      return undefined;
    });
    clearCodingReports();
    useStore.setState({ chatSessionId: "chat-b" });
    const stopSup2 = startSupervision();
    try {
      await vi.advanceTimersByTimeAsync(0);
      mode = "fail";
      await followAgent({
        pane_id: "p1",
        agent_id: "codex",
        pty_session_id: "pty-p1",
        generation: "42:1",
        provider_id: "p",
        model_id: "m",
        task: "",
        max_tokens: 100,
        max_nanousd: 1000,
        input_nanousd_per_token: 1,
        output_nanousd_per_token: 1,
        locale: "zh-CN",
      });
      await vi.advanceTimersByTimeAsync(0);
      // 瞬态失败后 250ms 内（重试 300ms 尚未触发）汇报必须被压制
      deliver(event("idle", "p1", "重试前的空闲结果"));
      await flush(260);
      expect(runAgentMock).not.toHaveBeenCalled();

      // 300ms 重试拿到权威空快照，确认监督关系已不存在
      mode = "empty";
      await vi.advanceTimersByTimeAsync(100);
      deliver(event("waiting", "p1", "监督结束后的等待确认"));
      await flush(500);
      expect(runAgentMock).toHaveBeenCalledOnce();
      expect(runAgentMock.mock.calls[0]![0].userText).toContain("监督结束后的等待确认");
    } finally {
      stopSup2();
    }
  });

  it("已授权在线远程 Agent 纳入开启总览与 waiting/idle 只读汇报（携带 device_id 与原生 tab_id）", async () => {
    __seedPeerDeviceForTest({
      device_id: "dev-b",
      device_name: "公司 PC",
      online: true,
      protocol_v: 2,
      incompatible_version: false,
      last_seen_ms: 1,
    });
    applyInteractionEvent(
      { ...event("idle", "remote:dev-b:tab-r1", "远端已完成"), agent_id: "codex" },
      { deviceId: "dev-b", deviceName: "公司 PC" },
      { generation: "g-remote-1", accessMode: "observe", cwd: "/srv/app", project: "Backend" },
    );

    queueCodingOverviewReport();
    await flush();
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    const overviewArgs = runAgentMock.mock.calls[0]![0];
    expect(overviewArgs.readOnlyReport).toBe(true);
    expect(overviewArgs.userText).toContain('"tab_id":"tab-r1"');
    expect(overviewArgs.userText).toContain('"device_id":"dev-b"');
    expect(overviewArgs.userText).toContain('"device_name":"公司 PC"');
    expect(overviewArgs.userText).toContain('"access_mode":"observe"');

    withSelfInducedStreamingReset(() => useStore.getState().setLLMStreaming(false));
    deliver({
      kind: "waiting",
      tab_id: "remote:dev-b:tab-r1",
      agent_id: "codex",
      excerpt: "是否继续部署？",
      options: [{ key: "1", label: "继续" }],
    });
    await flush(10_500);
    expect(runAgentMock).toHaveBeenCalledTimes(2);
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("是否继续部署");
    expect(runAgentMock.mock.calls[1]![0].userText).toContain('"device_id":"dev-b"');
  });

  it("监督本机实例时仍汇报已授权的远程实例", async () => {
    let active = false;
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") return {
        instances: active ? [{ id: "rel-p1", pane_id: "p1", generation: "42:1", status: "active", issue: null }] : [],
        reports: [],
      };
      if (command === "supervision_follow") active = true;
      return undefined;
    });
    const stopSup = startSupervision();
    try {
      await vi.advanceTimersByTimeAsync(0);
      seedPane("p1", "codex", "idle");
      await followAgent({
        pane_id: "p1", agent_id: "codex", pty_session_id: "pty-p1", generation: "42:1",
        provider_id: "p", model_id: "m", task: "", max_tokens: 100, max_nanousd: 1000,
        input_nanousd_per_token: 1, output_nanousd_per_token: 1, locale: "zh-CN",
      });
      __seedPeerDeviceForTest({ device_id: "dev-b", device_name: "公司 PC", online: true,
        protocol_v: 2, incompatible_version: false, last_seen_ms: 1 });
      applyInteractionEvent(event("idle", "remote:dev-b:tab-r1", "远端结果"),
        { deviceId: "dev-b", deviceName: "公司 PC" }, { generation: "g-remote-1", accessMode: "observe" });

      let currentDuringStart = false;
      runAgentMock.mockImplementationOnce(async (args) => {
        currentDuringStart = args.isReportCurrent();
        return "started";
      });
      queueCodingOverviewReport();
      await flush();
      expect(runAgentMock).toHaveBeenCalledOnce();
      const args = runAgentMock.mock.calls[0]![0];
      expect(args.readOnlyReport).toBe(true);
      expect(args.userText).toContain('"device_id":"dev-b"');
      expect(args.userText).not.toContain('"tab_id":"p1"');
      expect(currentDuringStart).toBe(true);
    } finally {
      stopSup();
    }
  });

  it("Coding 汇报先脱敏完整远端设备名，再按字节裁剪", async () => {
    const labelPrefix = `${"工位".repeat(11)}lab `;
    const syntheticKey = `sk-proj-${"fixture_".repeat(5)}`;
    const deviceName = `${labelPrefix}${syntheticKey}${" tail".repeat(5)}`;
    __seedPeerDeviceForTest({
      device_id: "dev-b", device_name: deviceName, online: true,
      protocol_v: 2, incompatible_version: false, last_seen_ms: 1,
    });
    applyInteractionEvent(event("idle", "remote:dev-b:tab-r1"), { deviceId: "dev-b", deviceName }, {
      generation: "10:1", accessMode: "observe",
    });

    queueCodingOverviewReport();
    await flush();

    expect(runAgentMock).toHaveBeenCalledOnce();
    const prompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(prompt).toContain(`"device_name":"${labelPrefix}[REDACTED:openai-key] tail"`);
    expect(prompt).not.toContain(syntheticKey.slice(0, 14));
  });

  it("Coding 汇报在各字段预算前脱敏项目、目录和活动摘录", async () => {
    // 三个前缀都把完整邮箱推过对应字段的字节边界。
    const cwdPrefix = `/${"区".repeat(77)}/work/`;
    const projectPrefix = `${"📘".repeat(27)}: `;
    const excerptPrefix = `${"状态".repeat(23)}: `;
    const remoteAddress = "fixture-remote@example.invalid";
    const localAddress = "fixture-local@example.invalid";
    seedPane("local-pane", "codex", "idle");
    useStore.getState().setPaneCwdById("local-pane", `/local/${localAddress}`);
    useStore.getState().setPaneProject("local-pane", `本机项目 ${localAddress}`);
    __seedPeerDeviceForTest({
      device_id: "dev-b", device_name: "公司 PC", online: true,
      protocol_v: 2, incompatible_version: false, last_seen_ms: 1,
    });
    applyInteractionEvent(
      event("idle", "remote:dev-b:tab-r1", `${excerptPrefix}${remoteAddress}/tail`),
      { deviceId: "dev-b", deviceName: "公司 PC" },
      {
        generation: "10:1", accessMode: "observe",
        cwd: `${cwdPrefix}${remoteAddress}/tail`, project: `${projectPrefix}${remoteAddress}/tail`,
      },
    );

    queueCodingOverviewReport();
    await flush();

    expect(runAgentMock).toHaveBeenCalledOnce();
    const prompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(prompt).toContain(`"cwd":"${cwdPrefix}[REDACTED:email]/t"`);
    expect(prompt).toContain(`"project":"${projectPrefix}[REDACTED:email]/t"`);
    expect(prompt).toContain(`"excerpt":"${excerptPrefix}[REDACTED:email]/tai"`);
    expect(prompt).toContain('"cwd":"/local/[REDACTED:email]"');
    expect(prompt).toContain('"project":"本机项目 [REDACTED:email]"');
    expect(prompt).toContain('"device_name":"公司 PC"');
    expect(prompt).not.toContain("fixture-remote@");
    expect(prompt).not.toContain("fixture-local@");
  });

  it("本机 AGY 状态跃迁至 waiting/done/error 时触发只读跟进（不带 interactionNotice），working 与退出时清理", async () => {
    seedPane("agy-1", "antigravity-cli", "running");
    const { applyAgyStatus } = await import("../runningAgents");
    const pushAgy = (state: "idle" | "working" | "waiting" | "done" | "error", rev: string) => {
      applyAgyStatus({
        tab_id: "agy-1",
        session_id: "pty-agy-1",
        generation: "88:1",
        revision: rev,
        state,
      });
      queueCodingAgyStatusReport("agy-1");
    };

    // working / idle 状态不主动触发跟进
    pushAgy("working", "1");
    pushAgy("idle", "1b");
    await flush(1_000);
    expect(runAgentMock).not.toHaveBeenCalled();

    // waiting 触发只读跟进且不附带 interactionNotice
    pushAgy("waiting", "2");
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    const firstCall = runAgentMock.mock.calls[0]![0];
    expect(firstCall.interactionNotice).toBeUndefined();
    expect(firstCall.userText).toContain('"tab_id":"agy-1"');
    expect(firstCall.userText).toContain('"agy_status":"waiting"');
    expect(firstCall.userText).toContain('"read_only":true');
    expect(firstCall.userText).toContain('"writable":false');

    // 回合结束后 done 触发一次跟进，再收到 working 时清除未发出跟进
    useStore.getState().setLLMStreaming(false);
    await flush(20_000);
    pushAgy("done", "3");
    pushAgy("working", "4");
    await flush(1_000);
    expect(runAgentMock).toHaveBeenCalledOnce();

    // error 排队后在 agent_exited 时清理
    pushAgy("error", "5");
    deliver({ kind: "agent_exited", tab_id: "agy-1", agent_id: "antigravity-cli", excerpt: "", options: [] });
    await flush(1_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("agy:status 先于 agentStatusSnapshot 到达时，snapshot 落卡后仍补发跟进汇报", async () => {
    const { applyAgyStatus } = await import("../runningAgents");
    // 创建存活 pane，但尚未通过 snapshot 注册 runningAgents 卡片
    useStore.setState((s) => ({
      terminal: {
        ...s.terminal,
        tabs: [
          ...s.terminal.tabs,
          {
            id: "agy-race",
            layout: { kind: "leaf", paneId: "agy-race" },
            activePaneId: "agy-race",
            createdAt: 1,
            panes: {
              "agy-race": {
                id: "agy-race",
                sessionId: "pty-agy-race",
                title: "agy-race",
                cwd: "/work/agy-race",
                hasForeground: true,
                status: "alive",
                createdAt: 1,
              },
            },
          },
        ],
      },
    }));

    applyAgyStatus({
      tab_id: "agy-race",
      session_id: "pty-agy-race",
      generation: "77:1",
      revision: "1",
      state: "waiting",
    });
    queueCodingAgyStatusReport("agy-race");
    expect(runAgentMock).not.toHaveBeenCalled();

    applyAgentStatusSnapshot([
      {
        tab_id: "agy-race",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
      },
    ]);
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    const call = runAgentMock.mock.calls[0]![0];
    expect(call.userText).toContain('"tab_id":"agy-race"');
    expect(call.userText).toContain('"agy_status":"waiting"');
    expect(call.interactionNotice).toBeUndefined();
  });

  it("supervision_snapshot 初始失败时不误压制远端节点、本机只读 AGY 汇报或全局概览，同时继续压制本机协作实例", async () => {
    const { applyAgyStatus } = await import("../runningAgents");
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") {
        throw new Error("transient_snapshot_error");
      }
      return undefined;
    });
    useStore.setState((s) => ({
      terminal: {
        ...s.terminal,
        tabs: [
          ...s.terminal.tabs,
          {
            id: "agy-fail",
            layout: { kind: "leaf", paneId: "agy-fail" },
            activePaneId: "agy-fail",
            createdAt: 1,
            panes: {
              "agy-fail": {
                id: "agy-fail",
                sessionId: "pty-agy-fail",
                title: "agy-fail",
                cwd: "/work/agy-fail",
                hasForeground: true,
                status: "alive",
                createdAt: 1,
              },
            },
          },
        ],
      },
    }));

    const stopSup = startSupervision();
    try {
      await vi.advanceTimersByTimeAsync(0);

      // 本机协作实例在初始快照未确认时应继续保持 fail-closed 压制
      seedPane("local-collab", "claude-code", "waiting");
      deliver(event("waiting", "local-collab", "是否允许？"));
      await flush();
      expect(runAgentMock).not.toHaveBeenCalled();

      // 远端协作实例与本机只读 AGY 不可被本机监督占坑误压制
      __seedPeerDeviceForTest({
        device_id: "dev-b",
        device_name: "Node B",
        online: true,
        protocol_v: 2,
        incompatible_version: false,
        last_seen_ms: 1,
      });
      applyInteractionEvent(
        event("waiting", "remote:dev-b:tab-r1", "远端需要确认"),
        { deviceId: "dev-b", deviceName: "Node B" },
        { generation: "g-remote-fail", accessMode: "observe" },
      );
      applyAgentStatusSnapshot([
        {
          tab_id: "agy-fail",
          agent_id: "antigravity-cli",
          display_name: "Antigravity CLI",
          state: "running",
          excerpt: "",
          options: [],
        },
      ]);
      applyAgyStatus({
        tab_id: "agy-fail",
        session_id: "pty-agy-fail",
        generation: "88:1",
        revision: "1",
        state: "waiting",
      });

      queueCodingOverviewReport();
      await flush();
      expect(runAgentMock).toHaveBeenCalledOnce();
      const prompt = runAgentMock.mock.calls[0]![0].userText as string;
      expect(prompt).toContain('"device_id":"dev-b"');
      expect(prompt).toContain('"tab_id":"agy-fail"');
      expect(prompt).toContain('"agy_status":"waiting"');
      expect(prompt).not.toContain('"tab_id":"local-collab"');

      // 只有本机 AGY 在跑时，overview 也不得被 line 389 的误判清空
      runAgentMock.mockClear();
      useStore.getState().setLLMStreaming(false);
      deliver({ kind: "agent_exited", tab_id: "local-collab", agent_id: "claude-code", excerpt: "", options: [] });
      useStore.setState({ chatSessionId: "s-agy-only" });
      clearCodingReports();
      queueCodingOverviewReport();
      await flush();
      expect(runAgentMock).toHaveBeenCalledOnce();
      expect(runAgentMock.mock.calls[0]![0].userText).toContain('"tab_id":"agy-fail"');
    } finally {
      stopSup();
    }
  });

  it("持久化 codingMode=true 启动恢复（reportOverview=false）不会因全表扫描误报存量 AGY", async () => {
    const { applyAgyStatus } = await import("../runningAgents");
    useStore.setState((s) => ({
      terminal: {
        ...s.terminal,
        tabs: [
          ...s.terminal.tabs,
          {
            id: "agy-existing",
            layout: { kind: "leaf", paneId: "agy-existing" },
            activePaneId: "agy-existing",
            createdAt: 1,
            panes: {
              "agy-existing": {
                id: "agy-existing",
                sessionId: "pty-agy-existing",
                title: "agy-existing",
                cwd: "/work/agy-existing",
                hasForeground: true,
                status: "alive",
                createdAt: 1,
              },
            },
          },
          {
            id: "agy-working",
            layout: { kind: "leaf", paneId: "agy-working" },
            activePaneId: "agy-working",
            createdAt: 2,
            panes: {
              "agy-working": {
                id: "agy-working",
                sessionId: "pty-agy-working",
                title: "agy-working",
                cwd: "/work/agy-working",
                hasForeground: true,
                status: "alive",
                createdAt: 2,
              },
            },
          },
          {
            id: "collab-1",
            layout: { kind: "leaf", paneId: "collab-1" },
            activePaneId: "collab-1",
            createdAt: 3,
            panes: {
              "collab-1": {
                id: "collab-1",
                sessionId: "pty-collab-1",
                title: "collab-1",
                cwd: "/work/collab-1",
                hasForeground: true,
                status: "alive",
                createdAt: 3,
              },
            },
          },
        ],
      },
    }));

    // 模拟启动恢复（reportOverview: false）：先有存量 waiting AGY 与抢先到达的 working AGY，
    // 再由快照回填卡片，随后还有无关协作 agent 的状态变化。
    applyAgyStatus({
      tab_id: "agy-existing",
      session_id: "pty-agy-existing",
      generation: "88:1",
      revision: "1",
      state: "waiting",
    });
    applyAgyStatus({
      tab_id: "agy-working",
      session_id: "pty-agy-working",
      generation: "89:1",
      revision: "1",
      state: "working",
    });
    queueCodingAgyStatusReport("agy-working");

    applyAgentStatusSnapshot([
      {
        tab_id: "agy-existing",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
      },
      {
        tab_id: "agy-working",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
      },
    ]);
    applyInteractionEvent({ kind: "busy", tab_id: "collab-1", agent_id: "claude-code", excerpt: "running", options: [] });
    await flush(1_000);
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("clearCodingReports() 换会话/清理后不会重扫旧 AGY，且清空待回填的 deferred AGY", async () => {
    const { applyAgyStatus } = await import("../runningAgents");
    seedPane("agy-1", "antigravity-cli", "running");
    seedPane("collab-other", "claude-code", "running");

    applyAgyStatus({
      tab_id: "agy-1",
      session_id: "pty-agy-1",
      generation: "88:1",
      revision: "1",
      state: "waiting",
    });
    queueCodingAgyStatusReport("agy-1");
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();

    // 换会话 / 停止清理后，即使有无关 agent 事件或快照刷新，也不得重扫旧 AGY 重复触发。
    useStore.getState().setLLMStreaming(false);
    useStore.setState({ chatSessionId: "chat-session-2" });
    clearCodingReports();
    applyInteractionEvent({ kind: "busy", tab_id: "collab-other", agent_id: "claude-code", excerpt: "still busy", options: [] });
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();

    // 处于 deferredAgyPanes 等待中的 pane 在 clearCodingReports() 或 agent_exited 后，快照到达也不触发。
    useStore.setState((s) => ({
      terminal: {
        ...s.terminal,
        tabs: [
          ...s.terminal.tabs,
          {
            id: "agy-deferred-clear",
            layout: { kind: "leaf", paneId: "agy-deferred-clear" },
            activePaneId: "agy-deferred-clear",
            createdAt: 4,
            panes: {
              "agy-deferred-clear": {
                id: "agy-deferred-clear",
                sessionId: "pty-agy-deferred-clear",
                title: "agy-deferred-clear",
                cwd: "/work/agy-deferred-clear",
                hasForeground: true,
                status: "alive",
                createdAt: 4,
              },
            },
          },
          {
            id: "agy-deferred-exit",
            layout: { kind: "leaf", paneId: "agy-deferred-exit" },
            activePaneId: "agy-deferred-exit",
            createdAt: 5,
            panes: {
              "agy-deferred-exit": {
                id: "agy-deferred-exit",
                sessionId: "pty-agy-deferred-exit",
                title: "agy-deferred-exit",
                cwd: "/work/agy-deferred-exit",
                hasForeground: true,
                status: "alive",
                createdAt: 5,
              },
            },
          },
        ],
      },
    }));

    applyAgyStatus({
      tab_id: "agy-deferred-clear",
      session_id: "pty-agy-deferred-clear",
      generation: "90:1",
      revision: "1",
      state: "waiting",
    });
    queueCodingAgyStatusReport("agy-deferred-clear");
    clearCodingReports();

    applyAgyStatus({
      tab_id: "agy-deferred-exit",
      session_id: "pty-agy-deferred-exit",
      generation: "91:1",
      revision: "1",
      state: "done",
    });
    queueCodingAgyStatusReport("agy-deferred-exit");
    queueCodingInteractionReport({ kind: "agent_exited", tab_id: "agy-deferred-exit", agent_id: "antigravity-cli", excerpt: "", options: [] });

    applyAgentStatusSnapshot([
      {
        tab_id: "agy-deferred-clear",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
      },
      {
        tab_id: "agy-deferred-exit",
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        state: "running",
        excerpt: "",
        options: [],
      },
    ]);
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
  });

  it("原生只读隔离生效时自动汇报正文排除远端态势并保留本机内容，关闭时保持既有行为", async () => {
    const baseStatus = {
      available: true,
      reason_code: "ok",
      platform_supported: true,
      sidecar_verified: true,
      gateway_running: true,
      active_domains: 1,
      max_domains: 4,
      pinned_version: "0.178.0",
      native_capabilities_enabled: true,
    };
    useStore.setState((s) => ({
      codexRuntimeStatus: baseStatus,
      terminal: {
        ...s.terminal,
        tabs: [
          ...s.terminal.tabs,
          {
            id: "local-build",
            layout: { kind: "leaf", paneId: "local-build" },
            activePaneId: "local-build",
            createdAt: 10,
            panes: {
              "local-build": {
                id: "local-build",
                sessionId: "pty-local-build",
                title: "local-build",
                cwd: "/work/local-app",
                project: "local-app",
                hasForeground: true,
                status: "alive",
                createdAt: 10,
              },
            },
          },
        ],
      },
    }));

    seedPane("local-build", "claude-code", "idle");
    applyInteractionEvent(event("idle", "local-build", "local build green"));
    __seedPeerDeviceForTest({
      device_id: "dev-remote-iso",
      device_name: "RemoteMacSecret",
      online: true,
      protocol_v: 2,
      incompatible_version: false,
      last_seen_ms: 1,
    });
    applyInteractionEvent(
      event("waiting", "remote:dev-remote-iso:tab-r9", "remote secret excerpt"),
      { deviceId: "dev-remote-iso", deviceName: "RemoteMacSecret" },
      {
        generation: "g-remote-iso",
        accessMode: "observe",
        cwd: "/workspace/remote-secret",
        project: "remote-secret",
      },
    );

    // 1. native_capabilities_enabled = true：总览汇报仅含本机，不含远端设备/路径/摘录。
    queueCodingOverviewReport();
    await flush();
    expect(runAgentMock).toHaveBeenCalledOnce();
    const nativePrompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(nativePrompt).toContain('"tab_id":"local-build"');
    expect(nativePrompt).toContain("/work/local-app");
    expect(nativePrompt).toContain("local build green");
    expect(nativePrompt).not.toContain("dev-remote-iso");
    expect(nativePrompt).not.toContain("RemoteMacSecret");
    expect(nativePrompt).not.toContain("/workspace/remote-secret");
    expect(nativePrompt).not.toContain("remote secret excerpt");
    expect(nativePrompt).not.toContain("tab-r9");

    // 2. native_capabilities_enabled = true：纯远端增量事件不触发跟进汇报。
    runAgentMock.mockClear();
    useStore.getState().setLLMStreaming(false);
    deliver(event("waiting", "remote:dev-remote-iso:tab-r9", "remote approval needed"));
    await flush(20_000);
    expect(runAgentMock).not.toHaveBeenCalled();

    // 3. native_capabilities_enabled = false：保留既有行为（汇报包含远端与本机）。
    useStore.setState({
      chatSessionId: "s-legacy-remote-keep",
      codexRuntimeStatus: { ...baseStatus, native_capabilities_enabled: false },
    });
    clearCodingReports();
    queueCodingOverviewReport();
    await flush(20_000);
    expect(runAgentMock).toHaveBeenCalledOnce();
    const legacyPrompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(legacyPrompt).toContain('"tab_id":"local-build"');
    expect(legacyPrompt).toContain('"device_id":"dev-remote-iso"');
    expect(legacyPrompt).toContain("RemoteMacSecret");
    expect(legacyPrompt).toContain("/workspace/remote-secret");
  });
});
