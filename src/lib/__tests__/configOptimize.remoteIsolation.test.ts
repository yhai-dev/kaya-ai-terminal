import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useAuth } from "../auth";
import { analyzeAgentConfig, __resetConfigOptimizeForTests } from "../configOptimize";
import { __resetHostTurnForTests } from "../hostTurn";
import { useStore } from "../store";

const PAID_SNAPSHOT = {
  user_id: "usr_opt_iso",
  provider: "wechat",
  plan: "trial",
  status: "active",
  has_access: true,
  trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
  subscription_expires_at: null,
};

describe("analyzeAgentConfig 真实调用链远端绑定隔离（[B3]）", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    __resetConfigOptimizeForTests();
    __resetHostTurnForTests();
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT as never });
    useStore.setState((s) => ({
      currentConversationId: "conv_opt_iso",
      chatSessionId: "cs_opt_iso",
      llmStreaming: false,
      llm: { ...s.llm, provider: "openai-compatible", apiKey: "sk-test" },
      codexRuntimeStatus: {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: true,
      },
    }));
  });

  afterEach(() => {
    __resetConfigOptimizeForTests();
    __resetHostTurnForTests();
  });

  it.each(["settings", "chat"] as const)(
    "entry=%s 经真实 fireHostTurnGuarded -> runAgent -> llm_chat 不继承全局远端绑定并保留切换便签",
    async (entry) => {
      const remoteBinding = {
        tabId: "remote:dev-b:tab-1",
        agentId: "claude-code",
        displayName: "Claude Code",
        label: "RemoteMac",
        deviceId: "dev-b",
        deviceName: "RemoteMac",
        generation: "10:1",
      };
      useStore.setState({
        agentTarget: remoteBinding,
        pendingAgentTargetNote: "保留切换便签",
      });
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "llm_chat" ? "m_opt_ok" : undefined,
      );

      expect(await analyzeAgentConfig("claude-code", entry)).toBe("started");
      const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
      expect(chatCall).toBeDefined();
      const args = (chatCall![1] as { args: { host_turn?: boolean; agent_target?: unknown } }).args;
      expect(args.host_turn).toBe(true);
      expect(args.agent_target).toBeUndefined();
      expect(useStore.getState().agentTarget).toEqual(remoteBinding);
      expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");
    },
  );

  it("L7c R1 [B3]: fireProgressReport 经真实 runAgent -> llm_chat 不继承全局远端绑定并保留切换便签", async () => {
    const { fireProgressReport, __resetHandoffDispatchForTests } = await import("../handoffDispatch");
    __resetHandoffDispatchForTests();
    const remoteBinding = {
      tabId: "remote:dev-b:tab-1",
      agentId: "claude-code",
      displayName: "Claude Code",
      label: "RemoteMac",
      deviceId: "dev-b",
      deviceName: "RemoteMac",
      generation: "10:1",
    };
    useStore.setState({
      agentTarget: remoteBinding,
      pendingAgentTargetNote: "保留切换便签",
      todoList: [
        {
          id: "q-local-rep",
          seq: 1,
          title: "本机汇报项",
          brief: "check",
          state: "running",
          attempts: 1,
          createdAt: Date.now(),
          updatedAt: Date.now(),
          target: { agentId: "claude-code", paneId: "pane-local-rep" },
        },
      ] as never,
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      if (cmd === "llm_chat") return "m_queue_rep_ok";
      return undefined;
    });
    await fireProgressReport("manual");
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    const args = (chatCall![1] as { args: { host_turn?: boolean; agent_target?: unknown } }).args;
    expect(args.host_turn).toBe(true);
    expect(args.agent_target).toBeUndefined();
    expect(useStore.getState().agentTarget).toEqual(remoteBinding);
    expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");
    __resetHandoffDispatchForTests();
  });

  it("L7c [B5]: 定时任务、本机驾驶授权续跑、本机时机询问均不继承全局远端绑定并保留切换便签", async () => {
    const remoteBinding = {
      tabId: "remote:dev-b:tab-1",
      agentId: "claude-code",
      displayName: "Claude Code",
      label: "RemoteMac",
      deviceId: "dev-b",
      deviceName: "RemoteMac",
      generation: "10:1",
    };
    const assertLocalHostTurn = async (trigger: () => Promise<void>) => {
      invokeMock.mockClear();
      useStore.setState({
        llmStreaming: false,
        agentTarget: remoteBinding,
        pendingAgentTargetNote: "保留切换便签",
      });
      await trigger();
      const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
      expect(chatCall).toBeDefined();
      const args = (chatCall![1] as { args: { host_turn?: boolean; agent_target?: unknown } }).args;
      expect(args.host_turn).toBe(true);
      expect(args.agent_target).toBeUndefined();
      expect(useStore.getState().agentTarget).toEqual(remoteBinding);
      expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");
    };

    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      if (cmd === "llm_chat") return "m_b5_ok";
      return undefined;
    });

    // 1. 定时任务（schedules.ts）
    const { fireDueSchedules } = await import("../schedules");
    await assertLocalHostTurn(async () => {
      const now = Date.now();
      useStore.setState({
        schedules: [
          {
            id: "sched-iso-1",
            prompt: "本机定时汇报",
            kind: "interval",
            intervalMinutes: 1,
            enabled: true,
            createdAt: now - 120_000,
            lastRunAt: now - 120_000,
            runCount: 0,
            maxRuns: undefined,
          },
        ] as never,
      });
      await fireDueSchedules(now);
    });

    // 2. 本机驾驶授权续跑（controlGrants.ts）
    const { respondGrantRequest, __resetGrantsForTests } = await import("../controlGrants");
    const runningAgents = await import("../runningAgents");
    __resetGrantsForTests();
    await assertLocalHostTurn(async () => {
      useStore.setState((s) => ({
        codingMode: true,
        terminal: {
          ...s.terminal,
          tabs: [
            {
              id: "local-grant-tab",
              title: "shell",
              cwd: "/tmp",
              sessionId: "s-1",
              layout: { type: "leaf", paneId: "local-grant-tab" },
              panes: {
                "local-grant-tab": {
                  id: "local-grant-tab",
                  title: "shell",
                  cwd: "/tmp",
                  sessionId: "s-1",
                  status: "alive",
                },
              },
              activePaneId: "local-grant-tab",
            },
          ] as never,
        },
        messages: [
          {
            id: "msg-grant-iso",
            role: "system",
            content: "",
            ts: Date.now(),
            grantRequest: {
              tab_id: "local-grant-tab",
              agent_id: "claude-code",
              pid: 4242,
              status: "pending",
              origin: "local",
              conversation_id: "conv_opt_iso",
            },
          },
        ] as never,
      }));
      runningAgents.applyInteractionEvent({
        tab_id: "local-grant-tab",
        agent_id: "claude-code",
        kind: "idle",
        excerpt: "",
        options: [],
      });
      await respondGrantRequest("msg-grant-iso", true);
      await vi.waitFor(() =>
        expect(invokeMock.mock.calls.find((c) => c[0] === "llm_chat")).toBeDefined(),
      );
    });
    __resetGrantsForTests();

    // 3. 本机时机询问（handoffDispatch.ts）
    const { sweepTimingAsks, __resetHandoffDispatchForTests } = await import("../handoffDispatch");
    __resetHandoffDispatchForTests();
    await assertLocalHostTurn(async () => {
      useStore.setState({
        commanderConfirmMode: "ask",
        todoList: [
          {
            id: "q-ask-iso",
            seq: 1,
            title: "本机时机询问项",
            brief: "ask",
            state: "pending",
            attempts: 0,
            createdAt: Date.now(),
            updatedAt: Date.now(),
            target: { agentId: "claude-code", paneId: "local-grant-tab" },
          },
        ] as never,
      });
      sweepTimingAsks();
      await vi.waitFor(() =>
        expect(invokeMock.mock.calls.find((c) => c[0] === "llm_chat")).toBeDefined(),
      );
    });
    __resetHandoffDispatchForTests();
  });

  it("L7c R2 [B2]: 混合感知、进度汇报、时机询问在 llm_conv_busy await 期间切为原生隔离时无远端正文或短引用出站", async () => {
    const legacyStatus = {
      available: true,
      reason_code: "ok",
      platform_supported: true,
      sidecar_verified: true,
      gateway_running: true,
      active_domains: 1,
      max_domains: 4,
      pinned_version: "0.178.0",
      native_capabilities_enabled: false,
    };
    const nativeStatus = { ...legacyStatus, native_capabilities_enabled: true };
    const {
      firePerceiveTurn,
      fireProgressReport,
      sweepTimingAsks,
      settleQueueTurn,
      getActiveQueueTurn,
      __resetHandoffDispatchForTests,
    } = await import("../handoffDispatch");
    const runningAgents = await import("../runningAgents");
    const { recordActivity } = await import("../activityLedger");
    __resetHandoffDispatchForTests();
    runningAgents.__resetRunningAgentsForTests();

    useStore.setState((s) => ({
      codingMode: false,
      terminal: {
        ...s.terminal,
        tabs: [
          {
            id: "local-b2-tab",
            title: "shell",
            cwd: "/tmp",
            sessionId: "s-b2",
            layout: { type: "leaf", paneId: "local-b2-tab" },
            panes: {
              "local-b2-tab": {
                id: "local-b2-tab",
                title: "shell",
                cwd: "/tmp",
                sessionId: "s-b2",
                status: "alive",
              },
            },
            activePaneId: "local-b2-tab",
          },
        ] as never,
      },
    }));
    runningAgents.applyInteractionEvent({
      tab_id: "local-b2-tab",
      agent_id: "claude-code",
      kind: "idle",
      excerpt: "",
      options: [],
    });
    runningAgents.applyInteractionEvent(
      {
        tab_id: "remote:dev-b2:tab-r",
        agent_id: "kimi-code",
        kind: "idle",
        excerpt: "",
        options: [],
      },
      { deviceId: "dev-b2", deviceName: "RemoteB2" },
      { generation: "11:1", accessMode: "control" },
    );

    const setupFlipOnConvBusy = () => {
      useStore.setState({ llmStreaming: false, codexRuntimeStatus: legacyStatus });
      invokeMock.mockClear();
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "coordination_scheduling_authority") {
          return { authority: "legacy", writer_epoch: 0, tombstone: false };
        }
        if (cmd === "llm_conv_busy") {
          useStore.setState({ codexRuntimeStatus: nativeStatus });
          return false;
        }
        if (cmd === "llm_chat") return "m_b2_ok";
        return undefined;
      });
    };

    // 1. 混合感知（本机 running + 远端 pending 共用本机观察窗格）：llm_conv_busy 切为隔离后取消提交，零远端正文/短引用出站
    useStore.setState({
      todoList: [
        {
          id: "b2-local-1",
          seq: 1,
          title: "本机感知项",
          brief: "local-b2-brief",
          state: "running",
          attempts: 1,
          createdAt: Date.now(),
          updatedAt: Date.now(),
          target: { agentId: "claude-code", paneId: "local-b2-tab" },
        },
        {
          id: "b2-rem-1",
          seq: 2,
          title: "REMOTESECRET_PERC",
          brief: "REMOTESECRET_BRIEF",
          state: "pending",
          attempts: 0,
          createdAt: Date.now(),
          updatedAt: Date.now(),
          watchPaneId: "local-b2-tab",
          target: { agentId: "kimi-code", deviceId: "dev-b2", paneId: "remote:dev-b2:tab-r" },
        },
      ] as never,
    });
    recordActivity("local-b2-tab", "busy", "local work");
    setupFlipOnConvBusy();
    firePerceiveTurn("local-b2-tab");
    await vi.waitFor(() =>
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(true),
    );
    await new Promise((r) => setTimeout(r, 20));
    expect(invokeMock.mock.calls.filter((c) => c[0] === "llm_chat")).toHaveLength(0);
    expect(useStore.getState().todoList.find((t) => t.id === "b2-local-1")?.state).toBe("running");
    while (getActiveQueueTurn()) await settleQueueTurn();

    // 2. 混合进度汇报：llm_conv_busy 切为隔离后取消提交，零远端标题或设备标识出站
    useStore.setState({
      todoList: [
        {
          id: "b2-rep-local",
          seq: 1,
          title: "本机汇报标题",
          brief: "l",
          state: "running",
          attempts: 1,
          createdAt: Date.now(),
          updatedAt: Date.now(),
          target: { agentId: "claude-code", paneId: "local-b2-tab" },
        },
        {
          id: "b2-rep-rem",
          seq: 2,
          title: "REMOTESECRET_REPORT",
          brief: "r",
          state: "running",
          attempts: 1,
          createdAt: Date.now(),
          updatedAt: Date.now(),
          target: { agentId: "kimi-code", deviceId: "dev-b2", paneId: "remote:dev-b2:tab-r" },
        },
      ] as never,
    });
    setupFlipOnConvBusy();
    await fireProgressReport("manual");
    await vi.waitFor(() =>
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(true),
    );
    await new Promise((r) => setTimeout(r, 20));
    expect(invokeMock.mock.calls.filter((c) => c[0] === "llm_chat")).toHaveLength(0);
    while (getActiveQueueTurn()) await settleQueueTurn();

    // 3. 远端时机询问：llm_conv_busy 切为隔离后直接取消提交，零 llm_chat 出站
    __resetHandoffDispatchForTests();
    useStore.setState({
      commanderConfirmMode: "ask",
      todoList: [
        {
          id: "b2-ask-rem",
          seq: 1,
          title: "REMOTESECRET_ASK",
          brief: "r",
          state: "pending",
          attempts: 0,
          createdAt: Date.now(),
          updatedAt: Date.now(),
          target: { agentId: "kimi-code", deviceId: "dev-b2", paneId: "remote:dev-b2:tab-r" },
        },
      ] as never,
    });
    setupFlipOnConvBusy();
    sweepTimingAsks();
    await vi.waitFor(() =>
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(true),
    );
    await new Promise((r) => setTimeout(r, 20));
    expect(invokeMock.mock.calls.filter((c) => c[0] === "llm_chat")).toHaveLength(0);

    // 4. [NEW-1] llm_conv_busy 期间用户停止或切号/切会话同时开启隔离：零重试、零 llm_chat 出站
    const { stopAgent } = await import("../llm");
    for (const action of ["stop", "switch_account"] as const) {
      __resetHandoffDispatchForTests();
      useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT as never });
      useStore.setState({
        currentConversationId: "conv_opt_iso",
        chatSessionId: "cs_opt_iso",
        llmStreaming: false,
        codexRuntimeStatus: legacyStatus,
        todoList: [
          {
            id: `n1-local-${action}`,
            seq: 1,
            title: "停止切号本机汇报",
            brief: "l",
            state: "running",
            attempts: 1,
            createdAt: Date.now(),
            updatedAt: Date.now(),
            target: { agentId: "claude-code", paneId: "local-b2-tab" },
          },
          {
            id: `n1-rem-${action}`,
            seq: 2,
            title: "REMOTESECRET_N1",
            brief: "r",
            state: "running",
            attempts: 1,
            createdAt: Date.now(),
            updatedAt: Date.now(),
            target: { agentId: "kimi-code", deviceId: "dev-b2", paneId: "remote:dev-b2:tab-r" },
          },
        ] as never,
      });
      invokeMock.mockClear();
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "coordination_scheduling_authority") {
          return { authority: "legacy", writer_epoch: 0, tombstone: false };
        }
        if (cmd === "llm_conv_busy") {
          if (action === "stop") {
            void stopAgent();
          } else {
            useAuth.setState((a) => ({
              snapshot: { ...PAID_SNAPSHOT, user_id: "usr_switched_acc" } as never,
              paidAccessLossEpoch: a.paidAccessLossEpoch + 1,
            }));
            useStore.setState({
              currentConversationId: "conv_new_account",
              chatSessionId: "cs_new_account",
            });
          }
          useStore.setState({ codexRuntimeStatus: nativeStatus });
          return false;
        }
        if (cmd === "llm_chat") return "m_should_never_send";
        return undefined;
      });
      await fireProgressReport("manual");
      await new Promise((r) => setTimeout(r, 20));
      expect(invokeMock.mock.calls.filter((c) => c[0] === "llm_chat")).toHaveLength(0);
    }
    __resetHandoffDispatchForTests();
    runningAgents.__resetRunningAgentsForTests();
  });

  it.each(["authority_flip", "conv_busy_flip"] as const)(
    "L7c R2 [B1]: 远端观察本机自动派发在 %s 异步窗口切为原生隔离时回滚 pending、退回 attempts=0 且零 llm_chat",
    async (windowStage) => {
      const legacyStatus = {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: false,
      };
      const nativeStatus = { ...legacyStatus, native_capabilities_enabled: true };
      const { sweepTimingAsks, __resetHandoffDispatchForTests } = await import("../handoffDispatch");
      const { __grantForTests, __resetGrantsForTests } = await import("../controlGrants");
      const runningAgents = await import("../runningAgents");
      __resetHandoffDispatchForTests();
      __resetGrantsForTests();
      runningAgents.__resetRunningAgentsForTests();

      useStore.setState((s) => ({
        codingMode: true,
        commanderConfirmMode: "auto",
        codexRuntimeStatus: legacyStatus,
        terminal: {
          ...s.terminal,
          tabs: [
            {
              id: "local-b1-tab",
              title: "shell",
              cwd: "/tmp",
              sessionId: "s-b1",
              layout: { type: "leaf", paneId: "local-b1-tab" },
              panes: {
                "local-b1-tab": {
                  id: "local-b1-tab",
                  title: "shell",
                  cwd: "/tmp",
                  sessionId: "s-b1",
                  status: "alive",
                },
              },
              activePaneId: "local-b1-tab",
            },
          ] as never,
        },
        todoList: [
          {
            id: "b1-auto-watch",
            seq: 1,
            title: "自动远端观察本机项",
            brief: "check",
            state: "pending",
            attempts: 0,
            createdAt: Date.now(),
            updatedAt: Date.now(),
            watchPaneId: "remote:dev-b1:tab-r",
            target: { agentId: "claude-code", paneId: "local-b1-tab" },
          },
        ] as never,
      }));
      runningAgents.applyInteractionEvent({
        tab_id: "local-b1-tab",
        agent_id: "claude-code",
        kind: "idle",
        excerpt: "",
        options: [],
      });
      runningAgents.applyInteractionEvent(
        {
          tab_id: "remote:dev-b1:tab-r",
          agent_id: "kimi-code",
          kind: "idle",
          excerpt: "",
          options: [],
        },
        { deviceId: "dev-b1", deviceName: "RemoteB1" },
        { generation: "12:1", accessMode: "control" },
      );
      __grantForTests("local-b1-tab", "claude-code");

      let flippedAfterRunning = false;
      invokeMock.mockClear();
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "coordination_scheduling_authority") {
          // 仅在 markAgentTodoRunning 已落盘 running 后（即 fireTurn 内部复核写权威时）切换原生隔离
          const cur = useStore.getState().todoList.find((t) => t.id === "b1-auto-watch");
          if (windowStage === "authority_flip" && !flippedAfterRunning && cur?.state === "running") {
            flippedAfterRunning = true;
            useStore.setState({ codexRuntimeStatus: nativeStatus });
          }
          return { authority: "legacy", writer_epoch: 0, tombstone: false };
        }
        if (cmd === "llm_conv_busy") {
          const cur = useStore.getState().todoList.find((t) => t.id === "b1-auto-watch");
          if (windowStage === "conv_busy_flip" && cur?.state === "running") {
            flippedAfterRunning = true;
            useStore.setState({ codexRuntimeStatus: nativeStatus });
          }
          return false;
        }
        if (cmd === "llm_chat") return "m_should_not_send";
        return undefined;
      });

      sweepTimingAsks();
      await vi.waitFor(() => {
        expect(flippedAfterRunning).toBe(true);
        const cur = useStore.getState().todoList.find((t) => t.id === "b1-auto-watch");
        expect(cur?.state).toBe("pending");
        expect(cur?.attempts).toBe(0);
      });
      await new Promise((r) => setTimeout(r, 30));
      const finalItem = useStore.getState().todoList.find((t) => t.id === "b1-auto-watch");
      expect(finalItem?.state).toBe("pending");
      expect(finalItem?.attempts).toBe(0);
      expect(invokeMock.mock.calls.filter((c) => c[0] === "llm_chat")).toHaveLength(0);

      __resetHandoffDispatchForTests();
      __resetGrantsForTests();
      runningAgents.__resetRunningAgentsForTests();
    },
  );
});
