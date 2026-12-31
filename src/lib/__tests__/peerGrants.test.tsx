// 跨机授权卡单测(v2 节点协议):
// - 发起端(incoming)经 handleControlGrantRequest（来自 llm tui_control_grant_requested
//   或 TodoDock/DirectSlash need_grant）落卡，批准经 peerGrantRespond 过 wire（无 rememberScope）；
// - 执行端(local_exec)经 peer:frame remote_grant_requested 弹本机卡；
// - 任一端收到 grant_sync / peer:grant-resolved 消解卡片，重复幂等；
// - 本机授权 supersede 严格过滤 !origin && !grant_id，不误杀 B 端跨机卡；
// - bye / 离线 / peerGrantRespond 返回 stale/unknown 错误时立即摘除 pendingPeerRequests 并置 expired，
//   绝不在 /new 新会话复活僵尸卡；
// - GrantSync::Resolved(Approved) 且来源为桌面 LLM 时触发标准自动续跑。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ReactNode } from "react";
import { render, screen } from "@testing-library/react";

const runAgentMock = vi.hoisted(() => vi.fn());
vi.mock("../llm", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../llm")>();
  return { ...orig, runAgent: runAgentMock };
});

vi.mock("react-markdown", () => ({
  default: ({ children }: { children?: ReactNode }) => (
    <div data-testid="md">{children}</div>
  ),
}));

import { invokeMock, listenMock, toastWarningMock } from "../../test/setup";
import { useStore, type Message } from "../store";
import {
  __deferredResumeCountForTests,
  __resetGrantsForTests,
  handleControlGrantRequest,
  isGranted,
  respondGrantRequest,
} from "../controlGrants";
import { __resetPeerSyncForTests, initPeerSync, peerDeviceLabel } from "../peerSync";
import { __resetRunningAgentsForTests, getRunningAgent } from "../runningAgents";
import { __resetPeerGrantsForTests, initPeerGrants, stopPeerGrants } from "../peerGrants";
import * as peer from "../peer";
import { useAuth } from "../auth";
import {
  __resetHandoffDispatchForTests,
  dispatchAgentTodoNow,
  peekDispatchBlockReason,
} from "../handoffDispatch";
import { toast } from "../toast";
import { MessageItem } from "../../components/MessageItem";

type FrameHandler = (e: { payload: unknown }) => void;
let peerFrameHandler: FrameHandler | null = null;
let grantResolvedHandler: FrameHandler | null = null;

function emitPeerFrame(
  fromDeviceId: string,
  frame: Record<string, unknown>,
  direction: "incoming" | "local_exec" = "incoming",
): void {
  if (!peerFrameHandler) throw new Error("peer:frame listener 未注册(先 initPeerSync)");
  peerFrameHandler({ payload: { from_device_id: fromDeviceId, direction, frame } });
}

function hello(deviceId: string, name: string): void {
  emitPeerFrame(deviceId, { type: "hello", device_name: name, protocol_v: 2 });
}

function remoteGrantRequestFrame(grantId: string, paneId = "t1"): Record<string, unknown> {
  return {
    type: "remote_grant_requested",
    grant_id: grantId,
    pane_id: paneId,
    agent_id: "kimi-code",
    generation: "gen-v2",
    preview: "npm test",
  };
}

function cardByGrantId(grantId: string): Message | undefined {
  return useStore.getState().messages.find((m) => m.grantRequest?.grant_id === grantId);
}

let peerGrantRespondSpy: ReturnType<typeof vi.spyOn>;

beforeEach(() => {
  __resetGrantsForTests();
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  __resetPeerGrantsForTests();
  useStore.setState({
    messages: [],
    llmStreaming: false,
    codingMode: true,
    shellAlive: true,
    currentConversationId: "conv-main",
    llm: { ...useStore.getState().llm, provider: "openai-compatible", apiKey: "sk-test" },
    terminal: { tabs: [], activeTabId: "" },
  });
  peerGrantRespondSpy = vi
    .spyOn(peer, "peerGrantRespond")
    .mockResolvedValue(undefined);
  runAgentMock.mockReset();
  runAgentMock.mockResolvedValue("started");
  peerFrameHandler = null;
  grantResolvedHandler = null;
  listenMock.mockImplementation(async (event: string, handler: FrameHandler) => {
    if (event === "peer:frame") peerFrameHandler = handler;
    if (event === "peer:grant-resolved") grantResolvedHandler = handler;
    return () => {};
  });
  initPeerGrants();
  initPeerSync();
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("发起端卡片(incoming)", () => {
  it("统一消费扩展 tui_control_grant_requested，批准走 v2 peerGrantRespond（无 rememberScope）", async () => {
    hello("dev-b", "公司 PC");
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g1",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    const card = cardByGrantId("g1");
    expect(card?.grantRequest).toMatchObject({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      status: "pending",
      grant_id: "g1",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      origin: { deviceId: "dev-b", deviceName: "公司 PC", direction: "incoming" },
    });

    render(<MessageItem m={card!} />);
    expect(screen.getByTestId("grant-card-origin").textContent).toContain("目标设备");
    expect(screen.getByTestId("grant-card-origin").textContent).toContain("公司 PC");
    expect(screen.getByTestId("grant-card-preview").textContent).toContain("npm test");
    expect(screen.queryByTestId("grant-remember")).toBeNull();

    await respondGrantRequest(card!.id, true);
    expect(peerGrantRespondSpy).toHaveBeenCalledWith({
      deviceId: "dev-b",
      grantId: "g1",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "gen-v2",
      approved: true,
    });
    expect(cardByGrantId("g1")?.grantRequest?.status).toBe("granted");
    expect(isGranted("t1")).toBe(false);
  });

  it("桌面 LLM 来源卡片收到 grant_sync resolved(approved) 时触发一次标准自动续跑", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-resume",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "ls",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    expect(getRunningAgent("remote:dev-b:t1")).toBeDefined();

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-resume",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    expect(cardByGrantId("g-resume")?.grantRequest?.status).toBe("granted");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    // 重复 peer:grant-resolved 不重复续跑
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-resume",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        resolution: { status: "approved" },
      },
    });
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });
});

describe("执行端本机卡(direction local_exec)与防误杀", () => {
  it("B 端 remote_grant_requested 落卡，本机 superseded 严格过滤 !origin 不误杀跨机卡", async () => {
    hello("dev-a", "家里 Mac");
    emitPeerFrame("dev-a", remoteGrantRequestFrame("g2", "t1"), "local_exec");
    const card = cardByGrantId("g2");
    expect(card?.grantRequest?.origin).toEqual({
      deviceId: "dev-a",
      direction: "local_exec",
    });

    // 同 tab_id 触发本机授权请求时，B 端跨机卡不得被本机 supersede
    await handleControlGrantRequest({ tab_id: "t1", agent_id: "kimi-code", pid: 9001 });
    expect(cardByGrantId("g2")?.grantRequest?.status).toBe("pending");

    render(<MessageItem m={card!} />);
    expect(screen.getByTestId("grant-card-origin").textContent).toContain("来自设备");
    expect(screen.getByTestId("grant-card-origin").textContent).toContain("家里 Mac");

    await respondGrantRequest(card!.id, true);
    expect(peerGrantRespondSpy).toHaveBeenCalledWith({
      deviceId: "dev-a",
      grantId: "g2",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "gen-v2",
      approved: true,
    });
    expect(cardByGrantId("g2")?.grantRequest?.status).toBe("granted");
  });
});

describe("防僵尸卡与镜像消解(grant_sync / bye / stale)", () => {
  it("grant_sync 消解本端卡片且异源忽略", () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g3"), "local_exec");
    expect(cardByGrantId("g3")?.grantRequest?.status).toBe("pending");

    emitPeerFrame("dev-c", {
      type: "grant_sync",
      grant_id: "g3",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    expect(cardByGrantId("g3")?.grantRequest?.status).toBe("pending");

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g3",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    expect(cardByGrantId("g3")?.grantRequest?.status).toBe("granted");
    expect(peerGrantRespondSpy).not.toHaveBeenCalled();

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g3",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "denied",
    });
    expect(cardByGrantId("g3")?.grantRequest?.status).toBe("granted");
  });

  it("对端 bye 时立即清理 pendingPeerRequests 并置 expired，开新会话绝不复活僵尸卡", () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g-bye"), "local_exec");
    expect(cardByGrantId("g-bye")?.grantRequest?.status).toBe("pending");

    emitPeerFrame("dev-b", { type: "bye" });
    expect(cardByGrantId("g-bye")?.grantRequest?.status).toBe("expired");

    useStore.getState().startNewChatSession();
    expect(cardByGrantId("g-bye")).toBeUndefined();
  });

  it("peerGrantRespond 返回失效/未知 grant_id 时立即摘除，绝不在新会话复活", async () => {
    hello("dev-b", "公司 PC");
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-stale",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
    });
    peerGrantRespondSpy.mockRejectedValueOnce(new Error("unknown_grant"));
    const card = cardByGrantId("g-stale")!;
    await expect(respondGrantRequest(card.id, true)).rejects.toThrow("unknown_grant");
    expect(cardByGrantId("g-stale")?.grantRequest?.status).toBe("expired");

    useStore.getState().startNewChatSession();
    expect(cardByGrantId("g-stale")).toBeUndefined();
  });
});

describe("deviceName 解析、形状闸与孤儿对账", () => {
  it("设备缓存未命中回落 device_id，hello 晚到后更新 label", () => {
    expect(peerDeviceLabel("dev-ghost")).toBe("dev-ghost");
    hello("dev-late", "迟到的新机");
    expect(peerDeviceLabel("dev-late")).toBe("迟到的新机");
  });

  it("同 grant_id 重复建卡去重；缺必填字段 fail-closed", () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g7"), "local_exec");
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g7"), "local_exec");
    expect(
      useStore.getState().messages.filter((m) => m.grantRequest?.grant_id === "g7"),
    ).toHaveLength(1);

    emitPeerFrame("dev-b", { type: "remote_grant_requested", pane_id: "t1", preview: "x" }, "local_exec");
    expect(useStore.getState().messages.filter((m) => m.grantRequest?.preview === "x")).toHaveLength(0);
  });

  it("孤儿对账:messages 清空后 pending 的 peer 卡补回仍可批答", async () => {
    hello("dev-b", "公司 PC");
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g8",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "echo hi",
      direction: "incoming",
    });
    useStore.getState().startNewChatSession();
    const card = cardByGrantId("g8");
    expect(card?.grantRequest).toMatchObject({
      status: "pending",
      grant_id: "g8",
      origin: { deviceId: "dev-b", direction: "incoming" },
    });
    await respondGrantRequest(card!.id, true);
    expect(peerGrantRespondSpy).toHaveBeenCalledWith({
      deviceId: "dev-b",
      grantId: "g8",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "gen-v2",
      approved: true,
    });
  });
});

describe("本机卡回归(origin 缺省 = local)", () => {
  it("handleControlGrantRequest 本机卡无 origin 且无 remember 勾选", async () => {
    invokeMock.mockResolvedValue(undefined);
    await handleControlGrantRequest({ tab_id: "tab-1", agent_id: "kimi-code", pid: 9200 });
    const card = useStore.getState().messages.find((m) => m.grantRequest)!;
    expect(card.grantRequest?.origin).toBeUndefined();
    render(<MessageItem m={card} />);
    expect(screen.queryByTestId("grant-card-origin")).toBeNull();
    expect(screen.queryByTestId("grant-remember")).toBeNull();
  });
});

describe("乱序消解短期有界缓冲(earlyResolvedGrants)", () => {
  it("peer:grant-resolved(approved/write_failed) 与 grant_sync(denied) 先于落卡到达时不卡死 pending", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });

    grantResolvedHandler?.({
      payload: {
        grant_id: "g-early-ok",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        resolution: { status: "approved" },
      },
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-early-ok",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    expect(cardByGrantId("g-early-ok")?.grantRequest?.status).toBe("granted");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-early-deny",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "denied",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-early-deny",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
    });
    expect(cardByGrantId("g-early-deny")?.grantRequest?.status).toBe("denied");

    const toastErrorSpy = vi.spyOn(toast, "error");
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-early-amb",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        resolution: { status: "write_failed", code: "ambiguous" },
      },
    });
    // 后到但非终局的 approved 不覆盖已缓存的终局 write_failed
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-early-amb",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "decision",
      approved: true,
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-early-amb",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "rm -rf build",
      direction: "incoming",
      conversation_id: "conv-main",
    });
    expect(cardByGrantId("g-early-amb")?.grantRequest?.status).toBe("expired");
    expect(toastErrorSpy).toHaveBeenCalledWith(expect.stringMatching(/未确认|uncertain/i));
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  it("异源设备与对端 bye/断线不跨设备污染且清空缓存", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-c", {
      type: "grant_sync",
      grant_id: "g-wrong-dev",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-wrong-dev",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "ls",
      direction: "incoming",
    });
    expect(cardByGrantId("g-wrong-dev")?.grantRequest?.status).toBe("pending");

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-bye-clear",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "denied",
    });
    emitPeerFrame("dev-b", { type: "bye" });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-bye-clear",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "ls",
      direction: "incoming",
    });
    expect(cardByGrantId("g-bye-clear")?.grantRequest?.status).toBe("pending");
  });

  it("遵循 60s 短 TTL 与 128 条 FIFO 上限，不无限增长", async () => {
    vi.useFakeTimers();
    try {
      hello("dev-b", "公司 PC");
      emitPeerFrame("dev-b", {
        type: "grant_sync",
        grant_id: "g-ttl",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        action: "resolved",
        status: "denied",
      });
      await vi.advanceTimersByTimeAsync(60_001);
      await handleControlGrantRequest({
        tab_id: "t1",
        agent_id: "kimi-code",
        pid: 0,
        grant_id: "g-ttl",
        device_id: "dev-b",
        device_name: "公司 PC",
        generation: "gen-v2",
        preview: "ls",
        direction: "incoming",
      });
      expect(cardByGrantId("g-ttl")?.grantRequest?.status).toBe("pending");

      for (let i = 0; i < 129; i++) {
        emitPeerFrame("dev-b", {
          type: "grant_sync",
          grant_id: `g-cap-${i}`,
          pane_id: "t1",
          agent_id: "kimi-code",
          generation: "gen-v2",
          action: "resolved",
          status: "denied",
        });
      }
      await handleControlGrantRequest({
        tab_id: "t1",
        agent_id: "kimi-code",
        pid: 0,
        grant_id: "g-cap-0",
        device_id: "dev-b",
        device_name: "公司 PC",
        generation: "gen-v2",
        preview: "ls",
        direction: "incoming",
      });
      await handleControlGrantRequest({
        tab_id: "t1",
        agent_id: "kimi-code",
        pid: 0,
        grant_id: "g-cap-1",
        device_id: "dev-b",
        device_name: "公司 PC",
        generation: "gen-v2",
        preview: "ls",
        direction: "incoming",
      });
      await handleControlGrantRequest({
        tab_id: "t1",
        agent_id: "kimi-code",
        pid: 0,
        grant_id: "g-cap-128",
        device_id: "dev-b",
        device_name: "公司 PC",
        generation: "gen-v2",
        preview: "ls",
        direction: "incoming",
      });
      expect(cardByGrantId("g-cap-0")?.grantRequest?.status).toBe("pending");
      expect(cardByGrantId("g-cap-1")?.grantRequest?.status).toBe("denied");
      expect(cardByGrantId("g-cap-128")?.grantRequest?.status).toBe("denied");
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("PR #223 Round-2 #12/#14: 来源隔离与五元组身份强校验", () => {
  it("direct_slash 与 todo_dock 卡片在 decision(approved) / resolved(approved/approved_and_executed) 下绝不自动续跑桌面 LLM；decision 不触发 desktop_llm 续跑", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });

    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-slash-no-resume",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "/deploy",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "direct_slash",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-todo-no-resume",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "todo work",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "todo_dock",
    });

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-slash-no-resume",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "decision",
      approved: true,
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-slash-no-resume",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-slash-no-resume",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        origin_kind: "direct_slash",
        resolution: { status: "approved" },
      },
    });

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-todo-no-resume",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved_and_executed",
    });
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-todo-no-resume",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        origin_kind: "todo_dock",
        resolution: { status: "approved" },
      },
    });

    await vi.waitFor(() => {
      expect(cardByGrantId("g-slash-no-resume")?.grantRequest?.status).toBe("granted");
      expect(cardByGrantId("g-todo-no-resume")?.grantRequest?.status).toBe("granted");
    });
    for (let i = 0; i < 6; i += 1) await Promise.resolve();
    expect(runAgentMock).not.toHaveBeenCalled();

    // desktop_llm 卡片收到 decision(approved) 时还不续跑，直到 resolved(approved) 才触发一次续跑
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-desk-order",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "ls",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-desk-order",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "decision",
      approved: true,
    });
    await vi.waitFor(() =>
      expect(cardByGrantId("g-desk-order")?.grantRequest?.status).toBe("granted"),
    );
    for (let i = 0; i < 6; i += 1) await Promise.resolve();
    expect(runAgentMock).not.toHaveBeenCalled();

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-desk-order",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    // origin_kind 为非 desktop_llm 时也拒绝续跑
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-desk-wrong-origin-kind",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "pwd",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-desk-wrong-origin-kind",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        origin_kind: "direct_slash",
        resolution: { status: "approved" },
      },
    });
    await vi.waitFor(() =>
      expect(cardByGrantId("g-desk-wrong-origin-kind")?.grantRequest?.status).toBe("granted"),
    );
    for (let i = 0; i < 6; i += 1) await Promise.resolve();
    expect(runAgentMock).toHaveBeenCalledTimes(1);

    // 同夹具阳性对照：desktop_llm 卡片收到匹配 origin_kind=desktop_llm 后应触发第 2 次续跑
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-desk-control-ok",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "pwd",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-desk-control-ok",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        origin_kind: "desktop_llm",
        resolution: { status: "approved" },
      },
    });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
  });

  it("五元组(device_id/pane_id/agent_id/generation)失配在卡片与早到缓存中均被零副作用忽略", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });

    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-5tuple",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });

    const mismatches = [
      { device: "dev-x", pane_id: "t1", agent_id: "kimi-code", generation: "gen-v2" },
      { device: "dev-b", pane_id: "t-other", agent_id: "kimi-code", generation: "gen-v2" },
      { device: "dev-b", pane_id: "t1", agent_id: "codex", generation: "gen-v2" },
      { device: "dev-b", pane_id: "t1", agent_id: "kimi-code", generation: "gen-stale" },
    ];
    for (const bad of mismatches) {
      emitPeerFrame(bad.device, {
        type: "grant_sync",
        grant_id: "g-5tuple",
        pane_id: bad.pane_id,
        agent_id: bad.agent_id,
        generation: bad.generation,
        action: "resolved",
        status: "approved",
      });
      grantResolvedHandler?.({
        payload: {
          grant_id: "g-5tuple",
          device_id: bad.device,
          pane_id: bad.pane_id,
          agent_id: bad.agent_id,
          generation: bad.generation,
          resolution: { status: "approved" },
        },
      });
    }
    for (let i = 0; i < 6; i += 1) await Promise.resolve();
    expect(cardByGrantId("g-5tuple")?.grantRequest?.status).toBe("pending");
    expect(runAgentMock).not.toHaveBeenCalled();

    // 早到缓存也按完整五元组建键：不同 generation 的早到终态不得污染新卡片
    grantResolvedHandler?.({
      payload: {
        grant_id: "g-early-5tuple",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-old",
        resolution: { status: "approved" },
      },
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-early-5tuple",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-new",
      preview: "ls",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    expect(cardByGrantId("g-early-5tuple")?.grantRequest?.status).toBe("pending");
    expect(runAgentMock).not.toHaveBeenCalled();

    // 完全匹配五元组才消解原卡片并触发一次续跑
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-5tuple",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    expect(cardByGrantId("g-5tuple")?.grantRequest?.status).toBe("granted");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
  });
});

describe("PR #223 Round-2 #1: initPeerGrants 端到端接线在断线/stream_switched 下锁定失败绝不解锁回 pending", () => {
  it("pending_grant 与早到竞态收到 peer:grant-resolved(write_failed/ambiguous) + onPeerDeviceOffline 均收敛 failed(sensing_failed) 且重连不再重派", async () => {
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    useAuth.setState({
      settled: true,
      snapshot: {
        user_id: "usr_t",
        provider: "wechat",
        plan: "trial",
        status: "active",
        has_access: true,
        trial_expires_at: new Date(Date.now() + 86400000).toISOString(),
        subscription_expires_at: null,
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "coordination", writer_epoch: 1, tombstone: true };
      }
      return undefined;
    });

    const peerAgentWriteSpy = vi.spyOn(peer, "peerAgentWrite");
    try {
      hello("dev-b", "公司 PC");
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        event_kind: "idle",
        access_mode: "control",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "kimi-code",
        generation: "gen-v2",
        event_kind: "idle",
        access_mode: "control",
      });

      // 分支 1：已落盘 pending_grant 后收到 fail_origins_for_device 发的 write_failed(ambiguous) + bye(onPeerDeviceOffline)
      const idPendingGrant = (await useStore.getState().addAgentTodo({
        title: "跨机待授权断线",
        brief: "运行修复",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      }))!;
      peerAgentWriteSpy.mockResolvedValueOnce({
        status: "need_grant",
        grant_id: "g-e2e-disconnect",
        preview: "运行修复",
      });
      await dispatchAgentTodoNow(idPendingGrant);
      await vi.waitFor(() => {
        expect(cardByGrantId("g-e2e-disconnect")?.grantRequest).toMatchObject({
          status: "pending",
          grant_source: "todo_dock",
        });
      });
      expect(useStore.getState().todoList.find((t) => t.id === idPendingGrant)).toMatchObject({
        state: "pending",
        remoteAttempt: { status: "pending_grant", grantId: "g-e2e-disconnect" },
      });

      grantResolvedHandler?.({
        payload: {
          grant_id: "g-e2e-disconnect",
          device_id: "dev-b",
          pane_id: "t1",
          agent_id: "kimi-code",
          generation: "gen-v2",
          origin_kind: "todo_dock",
          resolution: { status: "write_failed", code: "ambiguous" },
        },
      });
      emitPeerFrame("dev-b", { type: "bye" });

      await vi.waitFor(() => {
        const todo = useStore.getState().todoList.find((t) => t.id === idPendingGrant);
        expect(todo?.state).toBe("failed");
        expect(todo?.failCause).toBe("sensing_failed");
        expect(todo?.remoteAttempt).toBeUndefined();
      });
      expect(cardByGrantId("g-e2e-disconnect")?.grantRequest?.status).toBe("expired");
      expect(peekDispatchBlockReason(idPendingGrant)).toBe("not_pending");

      // 对端重连复活也不得解锁或重新派发，且 todo_dock 不触发 LLM 自动续跑
      hello("dev-b", "公司 PC");
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        event_kind: "idle",
        access_mode: "control",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "kimi-code",
        generation: "gen-v2",
        event_kind: "idle",
        access_mode: "control",
      });
      await dispatchAgentTodoNow(idPendingGrant);
      expect(peerAgentWriteSpy).toHaveBeenCalledTimes(1);
      expect(useStore.getState().todoList.find((t) => t.id === idPendingGrant)?.state).toBe("failed");

      // 分支 2：早到竞态 — peer:grant-resolved(write_failed/ambiguous) 先于 peerAgentWrite 返回 need_grant 到达
      const idEarlyRace = (await useStore.getState().addAgentTodo({
        title: "跨机早到竞态断线",
        brief: "继续修复",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t2" },
      }))!;
      peerAgentWriteSpy.mockImplementationOnce(async () => {
        grantResolvedHandler?.({
          payload: {
            grant_id: "g-e2e-early-amb",
            device_id: "dev-b",
            pane_id: "t2",
            agent_id: "kimi-code",
            generation: "gen-v2",
            origin_kind: "todo_dock",
            resolution: { status: "write_failed", code: "ambiguous" },
          },
        });
        await new Promise((r) => setTimeout(r, 0));
        return {
          status: "need_grant",
          grant_id: "g-e2e-early-amb",
          preview: "继续修复",
        };
      });

      await dispatchAgentTodoNow(idEarlyRace);
      expect(peerAgentWriteSpy).toHaveBeenCalledTimes(2);
      await vi.waitFor(() => {
        const todo = useStore.getState().todoList.find((t) => t.id === idEarlyRace);
        expect(todo?.state).toBe("failed");
        expect(todo?.failCause).toBe("sensing_failed");
        expect(todo?.remoteAttempt).toBeUndefined();
      });
      await vi.waitFor(() => {
        expect(cardByGrantId("g-e2e-early-amb")?.grantRequest?.status).toBe("expired");
      });

      // 即使随后再收到 bye + 重连，也保持 failed(sensing_failed) 绝不回退 pending
      emitPeerFrame("dev-b", { type: "bye" });
      hello("dev-b", "公司 PC");
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "kimi-code",
        generation: "gen-v2",
        event_kind: "idle",
        access_mode: "control",
      });
      await vi.waitFor(() => {
        expect(useStore.getState().todoList.find((t) => t.id === idEarlyRace)?.state).toBe("failed");
      });
      await dispatchAgentTodoNow(idEarlyRace);
      expect(peerAgentWriteSpy).toHaveBeenCalledTimes(2);
      expect(peekDispatchBlockReason(idEarlyRace)).toBe("not_pending");
      expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      __resetHandoffDispatchForTests();
    }
  });
});

describe("PR #223 Round-3 #4: 跨机授权自动续跑必须绑定并复核原 Agent 与 generation", () => {
  it("同 pane 匹配五元组且未换代时自动续跑正常触发（正基线）", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r3-ok",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "pwd",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r3-ok",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
  });

  it("deferred 续跑等待期间同 pane 切换 generation 或 agentId 时取消续跑且零 runAgent 调用", async () => {
    hello("dev-b", "公司 PC");
    useStore.getState().setLLMStreaming(true);
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r3-def-gen",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "ls",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r3-def-gen",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    expect(__deferredResumeCountForTests()).toBe(1);
    expect(runAgentMock).not.toHaveBeenCalled();

    // streaming 结束前同 pane 换代到 gen-v3
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v3",
      event_kind: "agent_appeared",
      access_mode: "control",
    });
    expect(getRunningAgent("remote:dev-b:t1")?.generation).toBe("gen-v3");
    toastWarningMock.mockClear();
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    await import("../llm");
    await Promise.resolve();
    expect(runAgentMock).not.toHaveBeenCalled();

    // 另一张卡：等待期间同 pane 换 agentId(kimi-code → codex)
    useStore.getState().setLLMStreaming(true);
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t2",
      agent_id: "kimi-code",
      generation: "gen-t2",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t2",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r3-def-agent",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-t2",
      preview: "ls",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r3-def-agent",
      pane_id: "t2",
      agent_id: "kimi-code",
      generation: "gen-t2",
      action: "resolved",
      status: "approved",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t2",
      agent_id: "codex",
      generation: "gen-t2",
      event_kind: "agent_appeared",
      access_mode: "control",
    });
    expect(getRunningAgent("remote:dev-b:t2")?.agentId).toBe("codex");
    toastWarningMock.mockClear();
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    await import("../llm");
    await Promise.resolve();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("立即续跑在异步 import('./llm') 窗口内同 pane 切换 generation 时中止且零 runAgent 调用", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r3-imm-win",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    toastWarningMock.mockClear();

    // grant_sync 触发 fireGrantResume 进入 await import("./llm") 微任务窗口，同步切代
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r3-imm-win",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v3",
      event_kind: "agent_appeared",
      access_mode: "control",
    });
    expect(getRunningAgent("remote:dev-b:t1")?.generation).toBe("gen-v3");

    await vi.waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("busy 重试路径在同 pane 切换 generation 后丢弃重试，不再重新入队或调用 runAgent", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r3-busy",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });

    runAgentMock.mockImplementationOnce(async () => {
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v3",
        event_kind: "agent_appeared",
        access_mode: "control",
      });
      return "busy";
    });
    toastWarningMock.mockClear();

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r3-busy",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-v2",
      action: "resolved",
      status: "approved",
    });

    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    expect(__deferredResumeCountForTests()).toBe(0);

    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await import("../llm");
    await Promise.resolve();
    expect(runAgentMock).toHaveBeenCalledTimes(1);

    // 同步覆盖 flushDeferredGrantResumes 的 busy 重试路径在换代后同样丢弃
    useStore.getState().setLLMStreaming(true);
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t2",
      agent_id: "kimi-code",
      generation: "gen-t2-v1",
      event_kind: "waiting",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t2",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r3-def-busy",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-t2-v1",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r3-def-busy",
      pane_id: "t2",
      agent_id: "kimi-code",
      generation: "gen-t2-v1",
      action: "resolved",
      status: "approved",
    });
    expect(__deferredResumeCountForTests()).toBe(1);

    runAgentMock.mockImplementationOnce(async () => {
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "kimi-code",
        generation: "gen-t2-v2",
        event_kind: "agent_appeared",
        access_mode: "control",
      });
      return "busy";
    });
    toastWarningMock.mockClear();
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    expect(__deferredResumeCountForTests()).toBe(0);

    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await import("../llm");
    await Promise.resolve();
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  it("PR #223 Round-4 #9-TS: 等待授权期间切换全局 agentTarget 时，续跑仍携带原始 remoteBinding 的 agentTargetOverride 与 isTargetCurrent，不串发到新目标", async () => {
    hello("dev-b", "公司 PC");
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-orig",
      event_kind: "waiting",
      access_mode: "control",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t9",
      agent_id: "codex",
      generation: "gen-other",
      event_kind: "idle",
      access_mode: "control",
    });
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-r4-override",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-orig",
      preview: "npm test",
      direction: "incoming",
      conversation_id: "conv-main",
      grant_source: "desktop_llm",
    });

    // 等待授权期间用户把全局 agentTarget 切换到了另一个远程 Agent（t9/codex）
    const newGlobalTarget = {
      tabId: "remote:dev-b:t9",
      agentId: "codex",
      displayName: "Codex",
      label: "Codex #1",
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "gen-other",
    };
    useStore.setState({
      agentTarget: newGlobalTarget,
      pendingAgentTargetNote: "switched to codex",
    });

    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g-r4-override",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-orig",
      action: "resolved",
      status: "approved",
    });

    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const callArgs = runAgentMock.mock.calls[0]![0] as {
      agentTargetOverride?: Record<string, unknown>;
      isTargetCurrent?: () => boolean;
    };
    expect(callArgs.agentTargetOverride).toMatchObject({
      tabId: "remote:dev-b:t1",
      agentId: "kimi-code",
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "gen-orig",
    });
    expect(callArgs.isTargetCurrent).toBeTypeOf("function");
    expect(callArgs.isTargetCurrent!()).toBe(true);
    // 原实例换代后，同一 isTargetCurrent 立即返回 false
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-rotated",
      event_kind: "agent_appeared",
      access_mode: "control",
    });
    expect(callArgs.isTargetCurrent!()).toBe(false);
    // 全局绑定未被篡改
    expect(useStore.getState().agentTarget).toEqual(newGlobalTarget);
  });

  it("PR #223 Round-4 #8 E2E: 真实 peerSync 播种期换代与消失均收敛远程 running Todo 为 failed(sensing_failed) 且保留 target.paneId", async () => {
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    let returnRotatedSnapshot = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "coordination", writer_epoch: 1, tombstone: true };
      }
      if (cmd === "peer_list") {
        return [
          {
            device_id: "dev-b",
            device_name: "公司 PC",
            online: true,
            protocol_v: 2,
            incompatible_version: false,
            last_seen_ms: 1,
          },
        ];
      }
      if (cmd === "peer_agent_snapshot") {
        if (!returnRotatedSnapshot) return undefined;
        return [
          {
            from_device_id: "",
            frame: {
              type: "projection_watermark",
              projection_epoch: "ep-seed-r4",
              projection_revision: "10",
            },
          },
          {
            from_device_id: "dev-b",
            frame: {
              type: "hello",
              device_name: "公司 PC",
              protocol_v: 2,
              stream_id: "s-seed-2",
              stream_seq: "10",
              retired_stream_ids: ["s-seed-1"],
            },
          },
          // t1 换代为 gen-2，t2 在权威快照中已消失
          {
            from_device_id: "dev-b",
            frame: {
              type: "agent_event",
              pane_id: "t1",
              agent_id: "kimi-code",
              generation: "gen-2",
              event_kind: "idle",
              access_mode: "control",
              stream_id: "s-seed-2",
              stream_seq: "10",
            },
          },
        ];
      }
      return undefined;
    });

    try {
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "公司 PC",
        protocol_v: 2,
        stream_id: "s-seed-1",
        stream_seq: "1",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-1",
        event_kind: "busy",
        access_mode: "control",
        stream_id: "s-seed-1",
        stream_seq: "2",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "kimi-code",
        generation: "gen-1",
        event_kind: "busy",
        access_mode: "control",
        stream_id: "s-seed-1",
        stream_seq: "3",
      });
      await vi.waitFor(() => {
        expect(getRunningAgent("remote:dev-b:t1")?.generation).toBe("gen-1");
        expect(getRunningAgent("remote:dev-b:t2")?.generation).toBe("gen-1");
      });
      const idRotated = (await useStore.getState().addAgentTodo({
        title: "播种换代任务",
        brief: "b1",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      }))!;
      const idVanished = (await useStore.getState().addAgentTodo({
        title: "播种消失任务",
        brief: "b2",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t2" },
      }))!;
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === idRotated || t.id === idVanished
            ? { ...t, state: "running" as const, attempts: 1, everDispatched: true }
            : t,
        ),
      }));

      // 重新 initPeerSync 触发权威快照播种（流 s-seed-1 → s-seed-2）：t1 换代、t2 消失
      returnRotatedSnapshot = true;
      initPeerSync();

      await vi.waitFor(() => {
        const tRot = useStore.getState().todoList.find((t) => t.id === idRotated);
        const tVan = useStore.getState().todoList.find((t) => t.id === idVanished);
        expect(tRot?.state).toBe("failed");
        expect(tRot?.failCause).toBe("sensing_failed");
        expect(tRot?.target.paneId).toBe("remote:dev-b:t1");
        expect(tVan?.state).toBe("failed");
        expect(tVan?.failCause).toBe("sensing_failed");
        expect(tVan?.target.paneId).toBe("remote:dev-b:t2");
      });
    } finally {
      __resetHandoffDispatchForTests();
    }
  });

  it("P1-FE-1 (#8): live 换流、projection_epoch 换纪元与 bye 经 dropRemoteInstances 均收敛远程 running Todo 与 sending remoteAttempt 为 failed(sensing_failed) 且保留 target.paneId", async () => {
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    let snapshotMode: "none" | "ep1" | "ep2" = "none";
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "coordination", writer_epoch: 1, tombstone: true };
      }
      if (cmd === "peer_list") {
        return [
          {
            device_id: "dev-b",
            device_name: "公司 PC",
            online: true,
            protocol_v: 2,
            incompatible_version: false,
            last_seen_ms: 1,
          },
        ];
      }
      if (cmd === "peer_agent_snapshot") {
        if (snapshotMode === "none") return undefined;
        if (snapshotMode === "ep1") {
          return [
            {
              from_device_id: "",
              frame: {
                type: "projection_watermark",
                projection_epoch: "ep-rot-1",
                projection_revision: "1",
              },
            },
            {
              from_device_id: "dev-b",
              frame: {
                type: "hello",
                device_name: "公司 PC",
                protocol_v: 2,
                stream_id: "s-ep-1",
                stream_seq: "1",
              },
            },
            {
              from_device_id: "dev-b",
              frame: {
                type: "agent_event",
                pane_id: "t-ep",
                agent_id: "kimi-code",
                generation: "gen-ep-1",
                event_kind: "busy",
                access_mode: "control",
                stream_id: "s-ep-1",
                stream_seq: "1",
              },
            },
          ];
        }
        return [
          {
            from_device_id: "",
            frame: {
              type: "projection_watermark",
              projection_epoch: "ep-rot-2",
              projection_revision: "1",
            },
          },
          {
            from_device_id: "dev-b",
            frame: {
              type: "hello",
              device_name: "公司 PC",
              protocol_v: 2,
              stream_id: "s-ep-2",
              stream_seq: "1",
            },
          },
        ];
      }
      return undefined;
    });

    try {
      // 1. Live stream rotation: s-live-1 → s-live-2
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "公司 PC",
        protocol_v: 2,
        stream_id: "s-live-1",
        stream_seq: "1",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-live",
        agent_id: "kimi-code",
        generation: "gen-live-1",
        event_kind: "busy",
        access_mode: "control",
        stream_id: "s-live-1",
        stream_seq: "2",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-send",
        agent_id: "kimi-code",
        generation: "gen-send-1",
        event_kind: "idle",
        access_mode: "control",
        stream_id: "s-live-1",
        stream_seq: "3",
      });
      await vi.waitFor(() => {
        expect(getRunningAgent("remote:dev-b:t-live")?.generation).toBe("gen-live-1");
        expect(getRunningAgent("remote:dev-b:t-send")?.generation).toBe("gen-send-1");
      });
      const idLiveRun = (await useStore.getState().addAgentTodo({
        title: "实时换流运行任务",
        brief: "b-live",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-live" },
      }))!;
      const idLiveSend = (await useStore.getState().addAgentTodo({
        title: "实时换流在途发送任务",
        brief: "b-send",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-send" },
      }))!;
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) => {
          if (t.id === idLiveRun) {
            return { ...t, state: "running" as const, attempts: 1, everDispatched: true };
          }
          if (t.id === idLiveSend) {
            return {
              ...t,
              remoteAttempt: {
                attemptId: "att-live-1",
                status: "sending" as const,
                deviceId: "dev-b",
                deviceName: "公司 PC",
                paneId: "remote:dev-b:t-send",
                tabId: "t-send",
                agentId: "kimi-code",
                generation: "gen-send-1",
                startedAt: Date.now(),
              },
            };
          }
          return t;
        }),
      }));

      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "公司 PC",
        protocol_v: 2,
        stream_id: "s-live-2",
        stream_seq: "1",
      });
      await vi.waitFor(() => {
        const tRun = useStore.getState().todoList.find((t) => t.id === idLiveRun);
        const tSend = useStore.getState().todoList.find((t) => t.id === idLiveSend);
        expect(tRun?.state).toBe("failed");
        expect(tRun?.failCause).toBe("sensing_failed");
        expect(tRun?.target.paneId).toBe("remote:dev-b:t-live");
        expect(tSend?.state).toBe("failed");
        expect(tSend?.failCause).toBe("sensing_failed");
        expect(tSend?.target.paneId).toBe("remote:dev-b:t-send");
      });

      // 2. bye: 正在执行的远程 Todo 收敛为 failed(sensing_failed) 且保留 target.paneId
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-bye",
        agent_id: "kimi-code",
        generation: "gen-bye-1",
        event_kind: "busy",
        access_mode: "control",
        stream_id: "s-live-2",
        stream_seq: "2",
      });
      expect(getRunningAgent("remote:dev-b:t-bye")?.generation).toBe("gen-bye-1");
      const idBye = (await useStore.getState().addAgentTodo({
        title: "bye 收敛任务",
        brief: "b-bye",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-bye" },
      }))!;
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === idBye
            ? { ...t, state: "running" as const, attempts: 1, everDispatched: true }
            : t,
        ),
      }));
      emitPeerFrame("dev-b", {
        type: "bye",
        reason: "shutdown",
        stream_id: "s-live-2",
        stream_seq: "3",
      });
      await vi.waitFor(() => {
        const tBye = useStore.getState().todoList.find((t) => t.id === idBye);
        expect(tBye?.state).toBe("failed");
        expect(tBye?.failCause).toBe("sensing_failed");
        expect(tBye?.target.paneId).toBe("remote:dev-b:t-bye");
      });

      // 3. projection_epoch rotation: 新纪元权威快照清掉旧纪元实例并收敛 running Todo
      snapshotMode = "ep1";
      initPeerSync();
      await vi.waitFor(() =>
        expect(getRunningAgent("remote:dev-b:t-ep")?.generation).toBe("gen-ep-1"),
      );
      const idEpoch = (await useStore.getState().addAgentTodo({
        title: "换纪元收敛任务",
        brief: "b-ep",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-ep" },
      }))!;
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === idEpoch
            ? { ...t, state: "running" as const, attempts: 1, everDispatched: true }
            : t,
        ),
      }));
      snapshotMode = "ep2";
      initPeerSync();
      await vi.waitFor(() => {
        const tEp = useStore.getState().todoList.find((t) => t.id === idEpoch);
        expect(tEp?.state).toBe("failed");
        expect(tEp?.failCause).toBe("sensing_failed");
        expect(tEp?.target.paneId).toBe("remote:dev-b:t-ep");
      });
    } finally {
      __resetHandoffDispatchForTests();
    }
  });
});

describe("PR #223 #19: initPeerGrants 失败可重试、单飞去重与代际防竞态", () => {
  it("listen 失败(异步 reject / 同步 throw)后不锁死，重试 initPeerGrants 成功并正常消费 peer:grant-resolved", async () => {
    stopPeerGrants();
    listenMock.mockReset();

    let activeHandler: FrameHandler | null = null;
    const unlistenOk = vi.fn();
    let calls = 0;
    listenMock.mockImplementation((event: string, handler: FrameHandler) => {
      if (event !== "peer:grant-resolved") return Promise.resolve(() => {});
      calls += 1;
      if (calls === 1) return Promise.reject(new Error("ipc listen failed"));
      if (calls === 2) throw new Error("sync listen failed");
      activeHandler = handler;
      return Promise.resolve(unlistenOk);
    });

    hello("dev-b", "公司 PC");
    await expect(initPeerGrants()).rejects.toThrow("ipc listen failed");
    // 异步 reject 失败后必须立即退订全部 peerSync 槽位，不留半初始化泄漏回调
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g-leaked-async"), "local_exec");
    expect(cardByGrantId("g-leaked-async")).toBeUndefined();

    await expect(initPeerGrants()).rejects.toThrow("sync listen failed");
    // 同步 throw 失败后同样必须退订全部 peerSync 槽位
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g-leaked-sync"), "local_exec");
    expect(cardByGrantId("g-leaked-sync")).toBeUndefined();

    await expect(initPeerGrants()).resolves.toBeUndefined();
    expect(calls).toBe(3);

    // 重试成功后 peerSync 槽位恢复正常消费
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g-after-retry"), "local_exec");
    expect(cardByGrantId("g-after-retry")?.grantRequest?.status).toBe("pending");

    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-retry-ok",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
    });
    expect(cardByGrantId("g-retry-ok")?.grantRequest?.status).toBe("pending");

    activeHandler!({
      payload: {
        grant_id: "g-retry-ok",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        resolution: { status: "denied" },
      },
    });
    expect(cardByGrantId("g-retry-ok")?.grantRequest?.status).toBe("denied");

    stopPeerGrants();
    expect(unlistenOk).toHaveBeenCalledTimes(1);
  });

  it("并发重复调用 initPeerGrants 复用同一在途 Promise、只注册一次监听，完成后再次调用为 no-op", async () => {
    stopPeerGrants();
    listenMock.mockReset();

    let resolveListen!: (unlisten: () => void) => void;
    const unlistenFn = vi.fn();
    let grantListenCalls = 0;
    listenMock.mockImplementation((event: string) => {
      if (event === "peer:grant-resolved") {
        grantListenCalls += 1;
        return new Promise<() => void>((resolve) => {
          resolveListen = resolve;
        });
      }
      return Promise.resolve(() => {});
    });

    const p1 = initPeerGrants();
    const p2 = initPeerGrants();
    expect(p1).toBe(p2);
    expect(grantListenCalls).toBe(1);

    resolveListen(unlistenFn);
    await Promise.all([p1, p2]);

    await initPeerGrants();
    expect(grantListenCalls).toBe(1);
    stopPeerGrants();
    expect(unlistenFn).toHaveBeenCalledTimes(1);
  });

  it("被取代代际的迟到 resolve 立即自解绑且不覆盖新代际；被取代代际的迟到 reject 不重置新代际状态", async () => {
    stopPeerGrants();
    listenMock.mockReset();

    const deferreds: Array<{
      resolve: (u: () => void) => void;
      reject: (e: Error) => void;
      handler: FrameHandler;
    }> = [];
    listenMock.mockImplementation((event: string, handler: FrameHandler) => {
      if (event !== "peer:grant-resolved") return Promise.resolve(() => {});
      return new Promise<() => void>((resolve, reject) => {
        deferreds.push({ resolve, reject, handler });
      });
    });

    // 1. gen1 在途期间 stop + 重启 gen2，gen2 先完成，随后 gen1 迟到 resolve
    const p1 = initPeerGrants();
    expect(deferreds).toHaveLength(1);
    stopPeerGrants();

    const p2 = initPeerGrants();
    expect(deferreds).toHaveLength(2);
    const unlisten2 = vi.fn();
    deferreds[1]!.resolve(unlisten2);
    await p2;

    const unlisten1 = vi.fn();
    deferreds[0]!.resolve(unlisten1);
    await p1;

    // gen1 迟到 resolve 立即调用自身 unlisten1，且不覆盖 unlisten2
    expect(unlisten1).toHaveBeenCalledTimes(1);
    expect(unlisten2).not.toHaveBeenCalled();

    // gen1 迟到触发旧 handler 必须零副作用
    hello("dev-b", "公司 PC");
    await handleControlGrantRequest({
      tab_id: "t1",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-gen-guard",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-v2",
      preview: "npm test",
      direction: "incoming",
    });
    deferreds[0]!.handler({
      payload: {
        grant_id: "g-gen-guard",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        resolution: { status: "denied" },
      },
    });
    expect(cardByGrantId("g-gen-guard")?.grantRequest?.status).toBe("pending");

    // gen2 handler 正常工作
    deferreds[1]!.handler({
      payload: {
        grant_id: "g-gen-guard",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-v2",
        resolution: { status: "denied" },
      },
    });
    expect(cardByGrantId("g-gen-guard")?.grantRequest?.status).toBe("denied");

    // 2. 再测 gen3 被 stop + gen4 取代后，gen3 迟到 reject 不得重置 gen4 的 initialized
    stopPeerGrants();
    expect(unlisten2).toHaveBeenCalledTimes(1);

    const p3 = initPeerGrants();
    stopPeerGrants();
    const p4 = initPeerGrants();
    const unlisten4 = vi.fn();
    deferreds[3]!.resolve(unlisten4);
    await p4;

    deferreds[2]!.reject(new Error("stale gen3 failure"));
    await expect(p3).rejects.toThrow("stale gen3 failure");

    // gen4 保持 initialized 且其 peerSync 回调未被 gen3 迟到失败误清
    await initPeerGrants();
    expect(deferreds).toHaveLength(4);
    emitPeerFrame("dev-b", remoteGrantRequestFrame("g-gen4-intact"), "local_exec");
    expect(cardByGrantId("g-gen4-intact")?.grantRequest?.status).toBe("pending");

    stopPeerGrants();
    expect(unlisten4).toHaveBeenCalledTimes(1);
  });
});

describe("PR #223 #24 E2E: 真实 peer:frame 退出/换代收敛 pending_grant Todo，迟到 GrantSync::Resolved 不覆写", () => {
  it("实时 agent_exited 与同 pane 换代均收敛 pending_grant Todo 为 failed(sensing_failed)，保留归属且阻断后续迟到终态与重派", async () => {
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    useAuth.setState({
      settled: true,
      snapshot: {
        user_id: "usr_t",
        provider: "wechat",
        plan: "trial",
        status: "active",
        has_access: true,
        trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
        subscription_expires_at: null,
      } as never,
    });
    let writeCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "coordination", writer_epoch: 1, tombstone: true };
      }
      if (cmd === "peer_agent_write") {
        writeCalls += 1;
        return {
          status: "need_grant",
          grant_id: `g-r5-exit-${writeCalls}`,
          preview: "remote work",
        };
      }
      return undefined;
    });

    try {
      hello("dev-b", "公司 PC");
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-exit",
        agent_id: "kimi-code",
        generation: "gen-exit-1",
        event_kind: "idle",
        access_mode: "control",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-rot",
        agent_id: "kimi-code",
        generation: "gen-rot-1",
        event_kind: "idle",
        access_mode: "control",
      });

      const idExit = (await useStore.getState().addAgentTodo({
        title: "待授权期间退出任务",
        brief: "b-exit",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-exit" },
      }))!;
      const idRot = (await useStore.getState().addAgentTodo({
        title: "待授权期间换代任务",
        brief: "b-rot",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-rot" },
      }))!;

      await dispatchAgentTodoNow(idExit);
      await dispatchAgentTodoNow(idRot);
      expect(useStore.getState().todoList.find((t) => t.id === idExit)?.remoteAttempt?.status).toBe(
        "pending_grant",
      );
      expect(useStore.getState().todoList.find((t) => t.id === idRot)?.remoteAttempt?.status).toBe(
        "pending_grant",
      );

      // 1. 实时 agent_exited 到达
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-exit",
        agent_id: "kimi-code",
        generation: "gen-exit-1",
        event_kind: "agent_exited",
        access_mode: "control",
      });
      // 2. 同 pane 新代际 agent_appeared 到达（无显式 exited）
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-rot",
        agent_id: "kimi-code",
        generation: "gen-rot-2",
        event_kind: "agent_appeared",
        access_mode: "control",
      });

      await vi.waitFor(() => {
        const tExit = useStore.getState().todoList.find((t) => t.id === idExit);
        const tRot = useStore.getState().todoList.find((t) => t.id === idRot);
        expect(tExit?.state).toBe("failed");
        expect(tExit?.failCause).toBe("sensing_failed");
        expect(tExit?.remoteAttempt).toBeUndefined();
        expect(tExit?.target.paneId).toBe("remote:dev-b:t-exit");
        expect(tRot?.state).toBe("failed");
        expect(tRot?.failCause).toBe("sensing_failed");
        expect(tRot?.remoteAttempt).toBeUndefined();
        expect(tRot?.target.paneId).toBe("remote:dev-b:t-rot");
      });

      // 再次显式执行 unpinAgentTodoPane 仍保留 target.paneId 归属
      await useStore.getState().unpinAgentTodoPane("remote:dev-b:t-exit");
      await useStore.getState().unpinAgentTodoPane("remote:dev-b:t-rot");
      expect(useStore.getState().todoList.find((t) => t.id === idExit)?.target.paneId).toBe(
        "remote:dev-b:t-exit",
      );
      expect(useStore.getState().todoList.find((t) => t.id === idRot)?.target.paneId).toBe(
        "remote:dev-b:t-rot",
      );

      // 3. 五种迟到 GrantSync::Resolved 均不得覆盖已收敛的 failed(sensing_failed) 或清掉归属
      const lateStatuses = [
        { status: "approved_and_executed" },
        { status: "denied" },
        { status: "expired" },
        { status: "write_failed", code: "stale_instance" },
        { status: "approved" },
      ] as const;
      for (const s of lateStatuses) {
        emitPeerFrame("dev-b", {
          type: "grant_sync",
          grant_id: "g-r5-exit-1",
          pane_id: "t-exit",
          agent_id: "kimi-code",
          generation: "gen-exit-1",
          action: "resolved",
          ...s,
        });
        emitPeerFrame("dev-b", {
          type: "grant_sync",
          grant_id: "g-r5-exit-2",
          pane_id: "t-rot",
          agent_id: "kimi-code",
          generation: "gen-rot-1",
          action: "resolved",
          ...s,
        });
      }
      await Promise.resolve();
      await Promise.resolve();

      for (const [id, paneId] of [
        [idExit, "remote:dev-b:t-exit"],
        [idRot, "remote:dev-b:t-rot"],
      ] as const) {
        const todo = useStore.getState().todoList.find((t) => t.id === id)!;
        expect(todo.state).toBe("failed");
        expect(todo.failCause).toBe("sensing_failed");
        expect(todo.remoteAttempt).toBeUndefined();
        expect(todo.target.paneId).toBe(paneId);
        expect(peekDispatchBlockReason(id)).toBe("not_pending");
        await dispatchAgentTodoNow(id);
      }
      expect(writeCalls).toBe(2);

      // 4. need_grant 返回前目标实例已退出/换代（真 store + 真 controlGrants）：
      //    立即收敛 failed(sensing_failed)，且绝不在 store.messages 中留下悬挂 pending 授权卡
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-dead-grant",
        agent_id: "kimi-code",
        generation: "gen-dead-1",
        event_kind: "idle",
        access_mode: "control",
      });
      const idDeadGrant = (await useStore.getState().addAgentTodo({
        title: "need_grant 返回前已退出任务",
        brief: "b-dead",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t-dead-grant" },
      }))!;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "coordination_scheduling_authority") {
          return { authority: "coordination", writer_epoch: 1, tombstone: true };
        }
        if (cmd === "peer_agent_write") {
          emitPeerFrame("dev-b", {
            type: "agent_event",
            pane_id: "t-dead-grant",
            agent_id: "kimi-code",
            generation: "gen-dead-1",
            event_kind: "agent_exited",
            access_mode: "control",
          });
          return {
            status: "need_grant",
            grant_id: "g-dead-no-card",
            preview: "should not push card",
          };
        }
        return undefined;
      });
      await dispatchAgentTodoNow(idDeadGrant);
      const deadTodo = useStore.getState().todoList.find((t) => t.id === idDeadGrant)!;
      expect(deadTodo.state).toBe("failed");
      expect(deadTodo.failCause).toBe("sensing_failed");
      expect(deadTodo.remoteAttempt).toBeUndefined();
      expect(cardByGrantId("g-dead-no-card")).toBeUndefined();
    } finally {
      __resetHandoffDispatchForTests();
    }
  });
});
