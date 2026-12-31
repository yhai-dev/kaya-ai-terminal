// chat slash 命令层(2026-08-18):/ 收归 kaya 自身命令空间;/agents
// 卡片绑定;未知 /命令 已绑定时原文转发 agent_command。IPC 用
// spyOn 模块命名空间的写法(先例 interactionNotices.test.ts)。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as tauri from "../tauri";
import * as toastModule from "../toast";
import * as audit from "../audit";
import { useStore } from "../store";
import {
  getAgentActivity,
  recordAgentActivity,
  __resetAgentActivityForTests,
} from "../agentActivity";
import {
  bindAgentTargetFromCard,
  executeAgentCommand,
  paneLabel,
  sendImageToAgent,
  tryChatCommand,
  unbindAgentTarget,
  viewSessionFromCard,
} from "../chatCommands";
import {
  applyAgentStatusSnapshot,
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../runningAgents";
import * as llmClient from "../llmClient";
import * as peer from "../peer";
import { newChatSession } from "../newChatSession";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../peerSync";
import {
  __resetGrantsForTests,
  handleControlGrantRequest,
  handlePeerGrantResolvedEvent,
} from "../controlGrants";
import { applyUserInputGuard } from "../userInputGuard";
import * as llm from "../llm";

// 单 pane tab 构造器(照 store.test.ts 的 makeTab 最小集)
function tabWithPane(tabId: string, paneId: string, title: string) {
  return {
    id: tabId,
    layout: { kind: "leaf" as const, paneId },
    panes: {
      [paneId]: {
        id: paneId,
        sessionId: "",
        title,
        cwd: "~",
        hasForeground: false,
        status: "alive" as const,
        createdAt: 1,
      },
    },
    activePaneId: paneId,
    createdAt: 1,
  };
}

function setTerminal(paneId: string, title: string) {
  useStore.setState({
    terminal: { tabs: [tabWithPane("t1", paneId, title)], activeTabId: "t1" },
  });
}

beforeEach(() => {
  localStorage.clear();
  useStore.setState(useStore.getInitialState());
  useStore.setState({ messages: [] });
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  __resetGrantsForTests();
});
afterEach(() => vi.restoreAllMocks());

describe("chatCommands: tryChatCommand 分发", () => {
  it("非 / 开头不拦截", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    expect(tryChatCommand("你好")).toBe(false);
    expect(cmd).not.toHaveBeenCalled();
  });

  it("裸 / :未绑定 → toast 指引,不调 IPC,消费输入", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    expect(tryChatCommand("/")).toBe(true);
    expect(cmd).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalled();
  });

  it("裸 / :已绑定 → toast 可行动指引,不转发(不落 Rust 长度校验)", () => {
    // 2026-08-18 终审 minor fix:已绑定目标时裸 "/" 原先会走到
    // forwardAgentCommand → agentCommand("/") → Rust 报「命令长度须在
    // 2 到 200 字节之间」,不可行动。现在本地拦截,给可行动文案。
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    expect(tryChatCommand("/")).toBe(true);
    expect(cmd).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("/agents"));
  });

  it("/agents:查询并推 agentsNotice 卡片(label 解析 pane 标题)", async () => {
    vi.spyOn(tauri, "codingTargets").mockResolvedValue([
      { tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", waiting: true },
    ]);
    setTerminal("p1", "kimi pane");
    expect(tryChatCommand("/agents")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.agentsNotice)).toBe(true);
    });
    const notice = useStore.getState().messages.find((m) => m.agentsNotice)!.agentsNotice!;
    expect(notice.items[0]!.label).toBe("kimi pane");
    expect(notice.items[0]!.waiting).toBe(true);
  });

  it("/agents:卡片 pane 标题过 input guard(PII 不裸进 store),redactions 合并进消息", async () => {
    // Round3 M-2:pane 标题是用户/程序可控内容(OSC 0),与转发 host 卡片
    // 同一纪律 —— 入 store(含 localStorage 持久化)前过 aggressive guard。
    // 断言同 forwarded 卡片 PII 测试:「原始号码不出现」是硬底线。
    vi.spyOn(tauri, "codingTargets").mockResolvedValue([
      { tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", waiting: true },
    ]);
    setTerminal("p1", "我的号码 13800138000");
    expect(tryChatCommand("/agents")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.agentsNotice)).toBe(true);
    });
    const m = useStore.getState().messages.find((x) => x.agentsNotice)!;
    expect(m.agentsNotice!.items[0]!.label).not.toContain("13800138000");
    expect(m.agentsNotice!.items[0]!.label).toContain("[REDACTED:phone-cn]");
    // label 的 redactions 聚合进消息级 redactions —— 持久化元数据(同 chatCommands.ts 意图注释)
    expect((m.redactions ?? []).length).toBeGreaterThan(0);
    expect(m.redactions!.find((r) => r.category === "phone-cn")?.count).toBe(1);
  });

  it("/help:推说明消息,不调任何 IPC", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    expect(tryChatCommand("/help")).toBe(true);
    expect(useStore.getState().messages).toHaveLength(1);
    expect(cmd).not.toHaveBeenCalled();
  });

  it("命令名大小写不敏感:/HELP 与 /help 等效(菜单 filter 同为不敏感)", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    expect(tryChatCommand("/HELP")).toBe(true);
    expect(useStore.getState().messages).toHaveLength(1);
    expect(cmd).not.toHaveBeenCalled();
    // 未知命令转发仍用原文(text 小写化只影响 kaya 自身命令匹配)
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    expect(tryChatCommand("/Auto foo")).toBe(true);
    expect(cmd).toHaveBeenCalledWith("p1", "/Auto foo", "kimi-code");
  });

  it("未知命令未绑定:报错指引,不转发", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({ agentTarget: null });
    expect(tryChatCommand("/auto")).toBe(true);
    expect(cmd).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalled();
  });

  it("未知命令已绑定:原文转发(含参数 + 绑定 agentId)并推 host 卡片,PII 过 guard", async () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    setTerminal("p1", "kimi pane");
    expect(tryChatCommand("/call 13800138000")).toBe(true);
    // Round2 I-1:IPC 带绑定 agentId,供 Rust 侧身份比对
    expect(cmd).toHaveBeenCalledWith("p1", "/call 13800138000", "kimi-code");
    await vi.waitFor(() => {
      expect(useStore.getState().messages).toHaveLength(1);
    });
    const m = useStore.getState().messages[0]!;
    expect(m.role).toBe("user");
    expect(m.kind).toBe("host");
    expect(m.content).toContain("kimi pane");
    expect(m.content).toContain("/call");
    // 隐私硬底线:CN 手机号(Tier 2 PII)不裸进上下文
    expect(m.content).not.toContain("13800138000");
  });

  it("绑定失效错误(unknown tab_id)自动清绑定", async () => {
    vi.spyOn(tauri, "agentCommand").mockRejectedValue(new Error('unknown tab_id "p1"'));
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
      pendingAgentTargetNote: "残留便签",
    });
    tryChatCommand("/auto");
    await vi.waitFor(() => {
      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    });
    expect(toast).toHaveBeenCalled();
  });

  it("等待菜单错误不清绑定,toast 原文", async () => {
    vi.spyOn(tauri, "agentCommand").mockRejectedValue(
      new Error("该 agent 正在等待决策菜单,先应答当前菜单再发命令"),
    );
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    tryChatCommand("/auto");
    await vi.waitFor(() => {
      expect(toast).toHaveBeenCalled();
    });
    expect(useStore.getState().agentTarget?.tabId).toBe("p1");
  });

  it("Round2 I-1:前台 agent 身份切换错误自动清绑定(防同 pane 换 agent 错发)", async () => {
    // Rust 侧身份比对失败的真实文案 —— 绑定 kimi-code 但同 pane 前台
    // 已切到 claude-code。属绑定失效类 → 自动清绑定并提示重新 /agents。
    vi.spyOn(tauri, "agentCommand").mockRejectedValue(
      new Error("该 tab 前台已切换为 claude-code,请重新 /agents 绑定"),
    );
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    tryChatCommand("/auto");
    await vi.waitFor(() => {
      expect(useStore.getState().agentTarget).toBeNull();
    });
    expect(toast).toHaveBeenCalled();
  });

  it("Round2 M-7.2:绑定目标时超长命令(>200 字节)前端拦截,不调 IPC", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    // 201 字节 > 200(Rust 上限) —— 前端 TextEncoder 字节预检拦截
    const longText = "/" + "a".repeat(200);
    expect(tryChatCommand(longText)).toBe(true);
    expect(cmd).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalledWith(
      "error",
      expect.stringContaining("命令过长"),
    );
  });

  it("Round2 M-2:转发成功记 user-input 审计事件,文本为 guard 后结果", async () => {
    vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    const auditRecord = vi.spyOn(audit, "recordEvent").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    setTerminal("p1", "kimi pane");
    tryChatCommand("/call 13800138000");
    await vi.waitFor(() => {
      expect(auditRecord).toHaveBeenCalled();
    });
    const evt = auditRecord.mock.calls[0]![0]!;
    // AuditEvent 是 kind 判别联合,先窄化到 user-input 再取 text/redactions
    if (evt.kind !== "user-input") {
      throw new Error(`expected user-input event, got ${evt.kind}`);
    }
    expect(evt.sessionId).toBe(useStore.getState().chatSessionId);
    expect(evt.text).toContain("/call");
    // 同一份脱敏文本进审计:CN 手机号不裸落盘
    expect(evt.text).not.toContain("13800138000");
    expect((evt.redactions ?? []).length).toBeGreaterThan(0);
  });
});

describe("chatCommands: v2 远程 /agents 发现与未知 /xxx 斜杠直传", () => {
  const remoteBinding = {
    tabId: "remote:dev-b:t9",
    agentId: "kimi-code",
    displayName: "Kimi Code",
    label: "Kimi Code #3",
    deviceId: "dev-b",
    deviceName: "公司 PC",
    generation: "42:opaque",
  };

  function seedRemotePeer(online = true, incompatible = false) {
    __seedPeerDeviceForTest({
      device_id: "dev-b",
      device_name: "公司 PC",
      online,
      protocol_v: incompatible ? 1 : 2,
      incompatible_version: incompatible,
      last_seen_ms: 1,
    });
  }

  function seedRemoteAgent(
    accessMode: "observe" | "control" = "control",
    generation = "42:opaque",
    agentId = "kimi-code",
  ) {
    applyInteractionEvent(
      {
        kind: "idle",
        tab_id: "remote:dev-b:t9",
        agent_id: agentId,
        excerpt: "",
        options: [],
      },
      { deviceId: "dev-b", deviceName: "公司 PC" },
      { generation, accessMode },
    );
  }

  it("/agents 合并本机与已授权在线远程 Agent，并支持卡片绑定", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    vi.spyOn(tauri, "codingTargets").mockResolvedValue([
      { tab_id: "p1", agent_id: "claude-code", display_name: "Claude Code", waiting: false },
    ]);
    expect(tryChatCommand("/agents")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.agentsNotice)).toBe(true);
    });
    const msg = useStore.getState().messages.find((m) => m.agentsNotice)!;
    const items = msg.agentsNotice!.items;
    expect(items.some((i) => i.tabId === "p1")).toBe(true);
    const remoteItem = items.find((i) => i.tabId === "remote:dev-b:t9");
    expect(remoteItem).toMatchObject({
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "42:opaque",
      accessMode: "control",
    });

    bindAgentTargetFromCard(msg.id, "remote:dev-b:t9");
    expect(useStore.getState().agentTarget).toMatchObject({
      tabId: "remote:dev-b:t9",
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "42:opaque",
    });

    // P2-FE-5 (#9-TS): 卡片项 tabId 为 remote:<dev>:<tab> 但缺失 deviceId 时 fail-closed 拒绝绑定
    useStore.setState({ agentTarget: null });
    const toastSpy = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    try {
      const badMsgId = useStore.getState().pushMessage({
        role: "system",
        content: "",
        agentsNotice: {
          items: [
            {
              tabId: "remote:dev-b:t9",
              agentId: "kimi-code",
              displayName: "Kimi Code",
              label: "Kimi Code #1",
              waiting: false,
              generation: "42:opaque",
            },
          ],
        },
      });
      bindAgentTargetFromCard(badMsgId, "remote:dev-b:t9");
      expect(useStore.getState().agentTarget).toBeNull();
      expect(toastSpy).toHaveBeenCalledWith("error", expect.stringContaining("失效"));
    } finally {
      toastSpy.mockRestore();
    }
  });

  it("绑定远程 Agent 时输入未知 /xxx 斜杠命令走 peerAgentWrite(direct_slash)", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    const writeSpy = vi.spyOn(peer, "peerAgentWrite").mockResolvedValue({ status: "ok" });
    const auditRecord = vi.spyOn(audit, "recordEvent").mockImplementation(() => {});
    useStore.setState({ agentTarget: remoteBinding, currentConversationId: "conv-1" });

    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() =>
      expect(
        useStore.getState().messages.some((m) => m.kind === "host" && m.content.includes("/status")),
      ).toBe(true),
    );
    const forwardedMsg = useStore.getState().messages.find(
      (m) => m.kind === "host" && m.content.includes("/status"),
    )!;
    expect(forwardedMsg.content).toContain("透传斜杠命令");
    expect(forwardedMsg.content).not.toContain("发起跨机对话");
    expect(writeSpy).toHaveBeenCalledTimes(1);
    expect(writeSpy).toHaveBeenCalledWith({
      deviceId: "dev-b",
      paneId: "t9",
      agentId: "kimi-code",
      generation: "42:opaque",
      text: "/status",
      submit: true,
      queueOnGrant: true,
      origin: { kind: "direct_slash", conversation_id: "conv-1" },
    });
    expect(auditRecord).toHaveBeenCalled();
  });

  it("远程未知 /xxx 返回 need_grant 时生成跨机授权卡", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    vi.spyOn(peer, "peerAgentWrite").mockResolvedValue({
      status: "need_grant",
      grant_id: "g-slash-1",
      preview: "/deploy",
    });
    useStore.setState({ agentTarget: remoteBinding, currentConversationId: "conv-1" });

    expect(tryChatCommand("/deploy")).toBe(true);
    await vi.waitFor(() => {
      expect(
        useStore.getState().messages.some((m) => m.grantRequest?.grant_id === "g-slash-1"),
      ).toBe(true);
    });
    const card = useStore.getState().messages.find((m) => m.grantRequest?.grant_id === "g-slash-1")!.grantRequest!;
    expect(card).toMatchObject({
      tab_id: "t9",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "42:opaque",
      preview: "/deploy",
      conversation_id: "conv-1",
      grant_source: "direct_slash",
    });
  });

  it("PR #223 Round-2 #9/#12/#13: >4 KiB 远程斜杠命令本地拦截；迟到 stale_instance/out_of_scope 不误清已切换绑定；direct_slash 不触发桌面续跑", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    const writeSpy = vi.spyOn(peer, "peerAgentWrite");
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    const runAgentSpy = vi.spyOn(llm, "runAgent").mockResolvedValue("started");

    // 1. > 4 KiB (4097 bytes) 被客户端拦截并提示 4 KiB，零 peerAgentWrite
    useStore.setState({ agentTarget: remoteBinding, currentConversationId: "conv-1" });
    const tooLongCmd = "/" + "a".repeat(4096); // 4097 bytes
    expect(new TextEncoder().encode(tooLongCmd).length).toBe(4097);
    expect(tryChatCommand(tooLongCmd)).toBe(true);
    await vi.waitFor(() =>
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("4 KiB")),
    );
    expect(writeSpy).not.toHaveBeenCalled();

    // 2. direct_slash need_grant 后收到 approved 终态也不自动触发桌面 LLM runAgent
    useStore.setState({
      agentTarget: remoteBinding,
      currentConversationId: "conv-1",
      codingMode: true,
      llm: {
        ...useStore.getState().llm,
        provider: "openai-compatible",
        apiKey: "sk-test",
        baseUrl: "https://api.deepseek.com/v1",
      },
    });
    writeSpy.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-slash-no-llm",
      preview: "/deploy",
    });
    expect(tryChatCommand("/deploy")).toBe(true);
    await vi.waitFor(() =>
      expect(useStore.getState().messages.some((m) => m.grantRequest?.grant_id === "g-slash-no-llm")).toBe(true),
    );
    handlePeerGrantResolvedEvent({
      grant_id: "g-slash-no-llm",
      device_id: "dev-b",
      pane_id: "t9",
      agent_id: "kimi-code",
      generation: "42:opaque",
      origin_kind: "direct_slash",
      resolution: { status: "approved" },
    });
    await vi.waitFor(() =>
      expect(
        useStore.getState().messages.find((m) => m.grantRequest?.grant_id === "g-slash-no-llm")
          ?.grantRequest?.status,
      ).toBe("granted"),
    );
    for (let i = 0; i < 6; i += 1) await Promise.resolve();
    expect(runAgentSpy).not.toHaveBeenCalled();

    // 同夹具阳性对照：desktop_llm 卡片收到 approved 后应触发一次 runAgent 续跑
    await handleControlGrantRequest({
      tab_id: "t9",
      agent_id: "kimi-code",
      pid: 0,
      grant_id: "g-desk-baseline",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "42:opaque",
      preview: "ls",
      direction: "incoming",
      conversation_id: "conv-1",
      grant_source: "desktop_llm",
    });
    handlePeerGrantResolvedEvent({
      grant_id: "g-desk-baseline",
      device_id: "dev-b",
      pane_id: "t9",
      agent_id: "kimi-code",
      generation: "42:opaque",
      origin_kind: "desktop_llm",
      resolution: { status: "approved" },
    });
    await vi.waitFor(() => expect(runAgentSpy).toHaveBeenCalledTimes(1));

    // 3. 迟到 stale_instance / out_of_scope 发生在用户切到新绑定之后，不得误清较新的绑定
    const newBinding = {
      tabId: "p-local-new",
      agentId: "claude-code",
      displayName: "Claude Code",
      label: "Claude Code #2",
    };
    let resolveErr!: (v: peer.PeerWriteResult) => void;
    writeSpy.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveErr = resolve;
        }),
    );
    toast.mockClear();
    useStore.setState({ agentTarget: remoteBinding });
    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() => expect(writeSpy).toHaveBeenCalledTimes(2));

    useStore.setState({
      agentTarget: newBinding,
      pendingAgentTargetNote: "keep-new-note",
    });
    resolveErr({ status: "err", code: "stale_instance" });
    await vi.waitFor(() => expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效")));
    expect(useStore.getState().agentTarget).toEqual(newBinding);
    expect(useStore.getState().pendingAgentTargetNote).toBe("keep-new-note");

    // out_of_scope 同理保留新绑定
    let resolveScope!: (v: peer.PeerWriteResult) => void;
    writeSpy.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveScope = resolve;
        }),
    );
    toast.mockClear();
    useStore.setState({ agentTarget: remoteBinding });
    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() => expect(writeSpy).toHaveBeenCalledTimes(3));
    useStore.setState({
      agentTarget: newBinding,
      pendingAgentTargetNote: "keep-new-note-2",
    });
    resolveScope({ status: "err", code: "out_of_scope" });
    await vi.waitFor(() => expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效")));
    expect(useStore.getState().agentTarget).toEqual(newBinding);
    expect(useStore.getState().pendingAgentTargetNote).toBe("keep-new-note-2");
  });

  it("远程目标返回 stale_instance 时清除绑定；observe 模式零写入", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("observe");
    const writeSpy = vi.spyOn(peer, "peerAgentWrite").mockResolvedValue({ status: "err", code: "stale_instance" });
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({ agentTarget: remoteBinding });

    expect(tryChatCommand("/review")).toBe(true);
    await vi.waitFor(() => expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("只读")));
    expect(writeSpy).not.toHaveBeenCalled();

    seedRemoteAgent("control");
    expect(tryChatCommand("/review")).toBe(true);
    await vi.waitFor(() => expect(useStore.getState().agentTarget).toBeNull());
  });

  it("远程未知斜杠命令遇到 entitlement: 付费门错误时 toast 友好文案且不含 entitlement:", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    vi.spyOn(peer, "peerAgentWrite").mockRejectedValueOnce(
      new Error("entitlement: subscription required (feature=remote, plan=free, status=none)"),
    );
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({ agentTarget: remoteBinding });

    expect(tryChatCommand("/review")).toBe(true);
    await vi.waitFor(() => expect(toast).toHaveBeenCalledTimes(1));
    const [kind, msg] = toast.mock.calls[0]!;
    expect(kind).toBe("error");
    expect(msg).not.toContain("entitlement:");
    expect(msg).toContain("订阅");
  });

  it("远程绑定 + sendImageToAgent:拒绝(toast),本机绝对路径对远程无意义", async () => {
    seedRemotePeer(true, false);
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({ agentTarget: remoteBinding });
    await sendImageToAgent("/tmp/x.png");
    expect(cmd).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("远程"));
  });

  it("PR #223 #4: 远程斜杠命令出网前过 applyUserInputGuard，密钥在 IPC 调用前即脱敏且不泄露原文", async () => {
    const secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz1234567890ABCDEFG";
    const rawCommand = `/env ${secret}`;
    // 正向基线：确认真实密钥样本会被本地 applyUserInputGuard 命中并替换为占位符。
    const baseline = applyUserInputGuard(rawCommand, "aggressive");
    expect(baseline.text).toBe("/env [REDACTED:anthropic-key]");
    expect(baseline.text).not.toContain(secret);
    expect(baseline.redactions).toEqual([{ category: "anthropic-key", count: 1 }]);

    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    const writeSpy = vi.spyOn(peer, "peerAgentWrite").mockResolvedValue({ status: "ok" });
    const auditRecord = vi.spyOn(audit, "recordEvent").mockImplementation(() => {});
    useStore.setState({ agentTarget: remoteBinding, currentConversationId: "conv-sec" });

    expect(tryChatCommand(rawCommand)).toBe(true);
    await vi.waitFor(() => expect(writeSpy).toHaveBeenCalledTimes(1));

    const sentPayload = writeSpy.mock.calls[0]![0]!;
    expect(sentPayload.text).toBe("/env [REDACTED:anthropic-key]");
    expect(sentPayload.text).not.toContain(secret);

    await vi.waitFor(() =>
      expect(useStore.getState().messages.some((m) => m.kind === "host")).toBe(true),
    );
    const card = useStore.getState().messages.find((m) => m.kind === "host")!;
    expect(card.content).toContain("[REDACTED:anthropic-key]");
    expect(card.content).not.toContain(secret);
    expect(card.redactions).toEqual([{ category: "anthropic-key", count: 1 }]);

    const evt = auditRecord.mock.calls[0]![0]!;
    if (evt.kind !== "user-input") throw new Error("expected user-input audit event");
    expect(evt.text).not.toContain(secret);
    expect(evt.redactions).toEqual([{ category: "anthropic-key", count: 1 }]);
  });

  it("PR #223 #11: 同 pane 换代(gen-1 → gen-2)或身份失配时，陈旧绑定零写入并报失效错误", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control", "gen-2");
    const writeSpy = vi.spyOn(peer, "peerAgentWrite").mockResolvedValue({ status: "ok" });
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { ...remoteBinding, generation: "gen-1" },
      pendingAgentTargetNote: "stale-note",
    });

    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() =>
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效")),
    );
    expect(writeSpy).not.toHaveBeenCalled();
    expect(useStore.getState().agentTarget).toBeNull();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    // 同 pane 换成另一个 agentId 同样拒绝
    toast.mockClear();
    seedRemoteAgent("control", "gen-1", "codex");
    useStore.setState({ agentTarget: { ...remoteBinding, generation: "gen-1" } });
    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() =>
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效")),
    );
    expect(writeSpy).not.toHaveBeenCalled();
    expect(useStore.getState().agentTarget).toBeNull();

    // 活体缺失/已退出同样拒绝
    toast.mockClear();
    __resetRunningAgentsForTests();
    useStore.setState({ agentTarget: { ...remoteBinding, generation: "gen-1" } });
    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() =>
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效")),
    );
    expect(writeSpy).not.toHaveBeenCalled();
    expect(useStore.getState().agentTarget).toBeNull();

    // 绑定快照本身缺 generation 也必须拒绝
    toast.mockClear();
    seedRemoteAgent("control", "gen-2");
    useStore.setState({ agentTarget: { ...remoteBinding, generation: undefined } });
    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() =>
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效")),
    );
    expect(writeSpy).not.toHaveBeenCalled();

    // 旧 /agents 卡片（快照 gen-1）在实例已换代为 gen-2 后被点击绑定，绑定入口即拒绝且不改写现有绑定
    toast.mockClear();
    const existingLocalBinding = {
      tabId: "local-p9",
      agentId: "claude-code",
      displayName: "Claude Code",
      label: "Claude Code #9",
    };
    useStore.setState({ agentTarget: existingLocalBinding });
    const cardMsgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          {
            tabId: remoteBinding.tabId,
            agentId: remoteBinding.agentId,
            displayName: remoteBinding.displayName,
            waiting: false,
            label: remoteBinding.label,
            deviceId: remoteBinding.deviceId,
            deviceName: remoteBinding.deviceName,
            generation: "gen-1",
            accessMode: "control",
          },
        ],
      },
    });
    bindAgentTargetFromCard(cardMsgId, remoteBinding.tabId);
    expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效"));
    expect(useStore.getState().agentTarget).toEqual(existingLocalBinding);
    expect(writeSpy).not.toHaveBeenCalled();

    // 缺 generation 的旧远程 /agents 卡片即使活体存在也必须拒绝绑定（不回退 live.generation）
    toast.mockClear();
    const noGenCardMsgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          {
            tabId: remoteBinding.tabId,
            agentId: remoteBinding.agentId,
            displayName: remoteBinding.displayName,
            waiting: false,
            label: remoteBinding.label,
            deviceId: remoteBinding.deviceId,
            deviceName: remoteBinding.deviceName,
            accessMode: "control",
          },
        ],
      },
    });
    bindAgentTargetFromCard(noGenCardMsgId, remoteBinding.tabId);
    expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效"));
    expect(useStore.getState().agentTarget).toEqual(existingLocalBinding);

    // 对端离线或版本不兼容时即使 generation 匹配也必须拒绝绑定
    toast.mockClear();
    seedRemotePeer(false, false);
    const matchingCardMsgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          {
            tabId: remoteBinding.tabId,
            agentId: remoteBinding.agentId,
            displayName: remoteBinding.displayName,
            waiting: false,
            label: remoteBinding.label,
            deviceId: remoteBinding.deviceId,
            deviceName: remoteBinding.deviceName,
            generation: "gen-2",
            accessMode: "control",
          },
        ],
      },
    });
    bindAgentTargetFromCard(matchingCardMsgId, remoteBinding.tabId);
    expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("失效"));
    expect(useStore.getState().agentTarget).toEqual(existingLocalBinding);
  });

  it("PR #223 #7: 远程斜杠返回 ambiguous 时提示结果未确认、保留绑定且不盲目重发", async () => {
    seedRemotePeer(true, false);
    seedRemoteAgent("control");
    vi.spyOn(peer, "peerAgentWrite").mockResolvedValueOnce({ status: "err", code: "ambiguous" });
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({ agentTarget: remoteBinding });

    expect(tryChatCommand("/status")).toBe(true);
    await vi.waitFor(() =>
      expect(toast).toHaveBeenCalledWith("error", expect.stringMatching(/未确认.*不要盲目重发/)),
    );
    expect(useStore.getState().agentTarget).toEqual(remoteBinding);
  });
});

describe("chatCommands: /new", () => {
  it("/new:走 newChatSession 同一入口 —— 清 messages、换新 chatSessionId、toast 确认", () => {
    vi.spyOn(audit, "recordEvent").mockImplementation(() => {});
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({ chatSessionId: "s_old", messages: [] });
    useStore.getState().pushMessage({ role: "user", content: "旧消息" });
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    expect(tryChatCommand("/new")).toBe(true);
    const st = useStore.getState();
    expect(st.messages).toHaveLength(0);
    expect(st.chatSessionId).not.toBe("s_old");
    expect(st.chatSessionId).toMatch(/^s_[0-9a-f]{8}$/);
    expect(toast).toHaveBeenCalledWith("info", expect.any(String));
    // /new 是 kaya 自身命令,即使绑定了 agent 也不转发
    expect(cmd).not.toHaveBeenCalled();
  });

  it("/NEW 大小写不敏感", () => {
    vi.spyOn(audit, "recordEvent").mockImplementation(() => {});
    vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    expect(tryChatCommand("/NEW")).toBe(true);
  });
});

describe("chatCommands: /sessions", () => {
  const meta = (over: Partial<Record<string, unknown>> = {}) => ({
    session_id: "s_aaa",
    started_at: 1000,
    last_event_at: 2000,
    file_count: 1,
    total_events: 10,
    user_inputs: 3,
    tool_call_decided: 2,
    tool_call_blocked: 0,
    redacted_items: 0,
    is_open: false,
    ...over,
  });

  it("/sessions:查询 audit 投影并推 sessionsNotice 卡片(snake_case → camelCase,按 startedAt 倒序)", async () => {
    useStore.setState({ chatSessionId: "s_cur" });
    const list = vi.spyOn(tauri, "auditListSessions").mockResolvedValue([
      meta({ session_id: "s_old", started_at: 1000 }),
      meta({ session_id: "s_cur", started_at: 3000, is_open: true }),
    ]);
    expect(tryChatCommand("/sessions")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.sessionsNotice)).toBe(true);
    });
    expect(list).toHaveBeenCalledWith("s_cur");
    const notice = useStore.getState().messages.find((m) => m.sessionsNotice)!.sessionsNotice!;
    expect(notice.items.map((i) => i.sessionId)).toEqual(["s_cur", "s_old"]);
    expect(notice.items[0]).toMatchObject({
      sessionId: "s_cur",
      startedAt: 3000,
      userInputs: 3,
      isCurrent: true,
    });
  });

  it("/sessions:查询失败只 toast,不推消息", async () => {
    vi.spyOn(tauri, "auditListSessions").mockRejectedValue(new Error("io 错误"));
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    expect(tryChatCommand("/sessions")).toBe(true);
    await vi.waitFor(() => {
      expect(toast).toHaveBeenCalledWith("error", "io 错误");
    });
    expect(useStore.getState().messages).toHaveLength(0);
  });

  it("viewSessionFromCard:只渲染 user-input / assistant-turn,按 ts 升序", async () => {
    vi.spyOn(tauri, "auditReadSession").mockResolvedValue([
      { kind: "assistant-turn", ts: 2000, sessionId: "s_aaa", text: "回答一", finishReason: "stop", toolCallIds: [], llmCallCount: 1, lastAssistantFinishReason: "stop", systemPromptFingerprint: { version: "v5", lengthBytes: 1, hashShort: "x", hasTerminalBlock: false }, durationMs: 1 },
      { kind: "tool-call-decided", ts: 1500, sessionId: "s_aaa", toolCallId: "t1", name: "run_shell", args: {}, decision: "allow" },
      { kind: "user-input", ts: 1000, sessionId: "s_aaa", text: "问题一" },
    ]);
    await viewSessionFromCard("s_aaa");
    const m = useStore.getState().messages.at(-1)!;
    expect(m.role).toBe("assistant");
    const idxQ = m.content.indexOf("问题一");
    const idxA = m.content.indexOf("回答一");
    expect(idxQ).toBeGreaterThanOrEqual(0);
    expect(idxA).toBeGreaterThan(idxQ);
    // tool-call-decided 不进对话历史
    expect(m.content).not.toContain("run_shell");
  });

  it("viewSessionFromCard:空历史推提示消息", async () => {
    vi.spyOn(tauri, "auditReadSession").mockResolvedValue([
      { kind: "session-start", ts: 1000, sessionId: "s_aaa" },
    ]);
    await viewSessionFromCard("s_aaa");
    const m = useStore.getState().messages.at(-1)!;
    expect(m.content).toContain("s_aaa");
  });

  it("viewSessionFromCard:历史文本过 aggressive guard,PII 不裸进上下文,redactions 聚合", async () => {
    vi.spyOn(tauri, "auditReadSession").mockResolvedValue([
      { kind: "user-input", ts: 1000, sessionId: "s_aaa", text: "打给 13800138000" },
    ]);
    await viewSessionFromCard("s_aaa");
    const m = useStore.getState().messages.at(-1)!;
    expect(m.content).not.toContain("13800138000");
    expect(m.content).toContain("[REDACTED:phone-cn]");
    expect(m.redactions!.find((r) => r.category === "phone-cn")?.count).toBe(1);
  });

  it("viewSessionFromCard:读取失败只 toast,不推消息", async () => {
    vi.spyOn(tauri, "auditReadSession").mockRejectedValue(new Error("unknown session"));
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    await viewSessionFromCard("s_gone");
    await vi.waitFor(() => {
      expect(toast).toHaveBeenCalledWith("error", "unknown session");
    });
    expect(useStore.getState().messages).toHaveLength(0);
  });

  it("viewSessionFromCard:101+ 事件只渲染最近 100 条,省略计数 = 总数 - 渲染数", async () => {
    // review 补测(I1):事件数量上限 —— 105 条 → 只渲染 ts 最大的 100 条
    // (slice(-100)),省略标记计数 5。
    const events = Array.from({ length: 105 }, (_, i) => ({
      kind: "user-input",
      ts: i * 10,
      sessionId: "s_aaa",
      text: `m${String(i).padStart(3, "0")}`,
    }));
    vi.spyOn(tauri, "auditReadSession").mockResolvedValue(events);
    await viewSessionFromCard("s_aaa");
    const m = useStore.getState().messages.at(-1)!;
    expect(m.content).toContain("m104");
    expect(m.content).toContain("m005"); // 渲染窗 [5, 104]
    expect(m.content).not.toContain("m004");
    expect(m.content).toContain("另有 5 条未显示");
  });

  it("viewSessionFromCard:48KiB 字节上限 —— 保留最新,超限的旧块不渲染且其 redactions 不聚合(I2)", async () => {
    // review 补测(I1 + I2 + 复审 Important-2 回归):25 条 ~1986 字节事件,
    // 字节预算从最新往回累计 —— M24..M1 被保留(24 块),M0 在预算耗尽处
    // break 丢弃。M0 带 PII:其 phone-cn 不计入消息级 redactions;M1 带
    // PII:正常渲染并计入(计数 = 1)。
    // 填充词用空格分隔的单词(不触发 high-entropy 正则 [A-Za-z0-9+=]{20,},
    // 也不触发 entropy-string 的 token 判定 —— 重复单字符/纯数字会被
    // looksLikeToken 命中,见 scrubber.ts:526)。
    const FILLER = "lorem ipsum dolor sit amet consectetur ";
    const text = (i: number, phone: boolean) =>
      FILLER.repeat(Math.ceil(1970 / FILLER.length)).slice(0, 1970) +
      `M${i}` +
      (phone ? " 13800138000" : "");
    const events = Array.from({ length: 25 }, (_, i) => ({
      kind: "user-input",
      ts: i * 10,
      sessionId: "s_aaa",
      text: text(i, i === 0 || i === 1),
    }));
    vi.spyOn(tauri, "auditReadSession").mockResolvedValue(events);
    await viewSessionFromCard("s_aaa");
    const m = useStore.getState().messages.at(-1)!;
    // 最新的 M24 被保留,最旧的 M0 在字节预算处被丢
    expect(m.content).toContain("M24");
    expect(m.content).toContain("M1");
    expect(m.content).not.toContain("M0");
    // guard 后 phone 已 redact;I2:只聚合被渲染块的脱敏 —— phone-cn 计数
    // = 1(仅来自 M1;M0 被丢,其 redactions 不聚合)
    expect(m.content).toContain("[REDACTED:phone-cn]");
    expect(m.redactions!.find((r) => r.category === "phone-cn")?.count).toBe(1);
    expect(m.content).toMatch(/另有 \d+ 条未显示/);
  });

  it("viewSessionFromCard:同 session 双击查看只推一条历史消息(复审 Minor-5)", async () => {
    vi.spyOn(tauri, "auditReadSession").mockResolvedValue([
      { kind: "user-input", ts: 1000, sessionId: "s_aaa", text: "双击问题" },
    ]);
    // 不 await 第一次调用,让它停在 in-flight —— 第二次同步命中
    // sessionLoadsInFlight 直接返回。
    const p1 = viewSessionFromCard("s_aaa");
    const p2 = viewSessionFromCard("s_aaa");
    await Promise.all([p1, p2]);
    const history = useStore
      .getState()
      .messages.filter((m) => m.content.includes("双击问题"));
    expect(history).toHaveLength(1);
  });

  it("/sessions:已绑定 agent 时不转发(命令名命中即本地消费)", async () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    vi.spyOn(tauri, "auditListSessions").mockResolvedValue([]);
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    expect(tryChatCommand("/sessions")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.sessionsNotice)).toBe(true);
    });
    expect(cmd).not.toHaveBeenCalled();
  });

  it("showSessionsCard:卡片列表限最近 50 条(review 补测,M3)", async () => {
    const metas = Array.from({ length: 60 }, (_, i) => ({
      session_id: `s_${i}`,
      started_at: i * 1000,
      last_event_at: i * 1000 + 1,
      file_count: 1,
      total_events: 1,
      user_inputs: 1,
      tool_call_decided: 0,
      tool_call_blocked: 0,
      redacted_items: 0,
      is_open: false,
    }));
    vi.spyOn(tauri, "auditListSessions").mockResolvedValue(metas);
    expect(tryChatCommand("/sessions")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.sessionsNotice)).toBe(true);
    });
    const items = useStore.getState().messages.find((m) => m.sessionsNotice)!.sessionsNotice!.items;
    expect(items).toHaveLength(50);
    // 倒序取最近:started_at 最大的 50 个
    expect(items[0]!.sessionId).toBe("s_59");
    expect(items[49]!.sessionId).toBe("s_10");
    expect(items.some((x) => x.sessionId === "s_9")).toBe(false);
  });
});


describe("chatCommands: 卡片绑定动作", () => {
  it("bindAgentTargetFromCard 写绑定;unbind 清空(卡片无回写,头部由 live 驱动)", () => {
    const st = useStore.getState();
    const msgId = st.pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: false, label: "kimi pane" },
        ],
      },
    });
    bindAgentTargetFromCard(msgId, "p1");
    // Fix wave 3:unbind 清绑定路径的便签断言 —— 先种残留便签,unbind
    // 后应随绑定一起清空。
    useStore.setState({ pendingAgentTargetNote: "残留" });
    expect(useStore.getState().agentTarget).toEqual({
      tabId: "p1",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "kimi pane",
    });
    // Round3:绑定只写 live agentTarget,不 updateMessage 回写卡片
    // (boundTabId 死字段已删 —— 卡片头部由 narrow selector 订阅驱动)。
    expect(
      useStore.getState().messages.find((m) => m.id === msgId)?.agentsNotice,
    ).toEqual({
      items: [
        { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: false, label: "kimi pane" },
      ],
    });
    unbindAgentTarget();
    expect(useStore.getState().agentTarget).toBeNull();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();
  });

  // 2026-08-28(Minor-3):解绑清该 tab 的「最近状态」锚点 —— 否则
  // agent_exited 记录残留,手动重绑同 tab 后绑定前缀仍显示
  // 「最近状态:已退出(N 分钟前)」。
  it("unbindAgentTarget 清该 tab 的最近状态锚点(Minor-3)", () => {
    vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    recordAgentActivity("p1", "agent_exited");
    recordAgentActivity("p-other", "idle"); // 其它 tab 的记录不受影响
    unbindAgentTarget();
    expect(getAgentActivity("p1")).toBeUndefined();
    expect(getAgentActivity("p-other")).toBeDefined();
    __resetAgentActivityForTests();
  });

  it("paneLabel 命中 pane 标题,未命中回落 paneId", () => {
    setTerminal("p1", "kimi pane");
    expect(paneLabel("p1")).toBe("kimi pane");
    expect(paneLabel("nope")).toBe("nope");
  });

  // 2026-09-14 三处统一把手(final review I-2):/agents 卡片绑定的
  // label 优先用 runningAgents 的结构化实例 ID;agent 未登记(boot
  // 盲窗等)时回退 item.label 旧形态,行为零回归。
  it("agent 已登记 runningAgents:绑定 label 是实例 ID(非 item.label)", () => {
    vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    // 复审 round-3 起 snapshot 带 pane 存在性守卫,先种 pane 再登记。
    setTerminal("p1", "kimi pane");
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "waiting",
        excerpt: "",
        options: [],
      },
    ]);
    const msgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: false, label: "kimi pane" },
        ],
      },
    });
    bindAgentTargetFromCard(msgId, "p1");
    expect(useStore.getState().agentTarget).toEqual({
      tabId: "p1",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "Kimi Code #1",
    });
  });

  it("agent 未登记 runningAgents:绑定 label 回退 item.label", () => {
    vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    const msgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: false, label: "kimi pane" },
        ],
      },
    });
    bindAgentTargetFromCard(msgId, "p1");
    expect(useStore.getState().agentTarget?.label).toBe("kimi pane");
  });
});

describe("chatCommands: 跨 tab 换绑上下文便签", () => {
  // 双 item 卡片:p1 = 旧目标,p2 = 切换目标
  function pushAgentsCard(): string {
    return useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: false, label: "kimi pane" },
          { tabId: "p2", agentId: "claude-code", displayName: "Claude Code", waiting: false, label: "claude pane" },
        ],
      },
    });
  }

  it("跨 tab 换绑:写一次性便签(含新旧目标),只发切换 toast(不发 bound toast)", () => {
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    const msgId = pushAgentsCard();
    bindAgentTargetFromCard(msgId, "p2");
    const note = useStore.getState().pendingAgentTargetNote;
    expect(note).toContain("kimi pane");
    expect(note).toContain("Kimi Code");
    expect(note).toContain("claude pane");
    expect(note).toContain("Claude Code");
    expect(useStore.getState().agentTarget?.tabId).toBe("p2");
    expect(toast).toHaveBeenCalledTimes(1);
    expect(toast).toHaveBeenCalledWith("info", expect.stringContaining("已切换"));
    // Fix wave 3:切换 toast 带 tab label,同 agent 多 tab 可区分
    expect(toast).toHaveBeenCalledWith("info", expect.stringContaining("claude pane"));
  });

  it("首次绑定(旧绑定为 null):不写便签,toast 仍是 bound 文案", () => {
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    const msgId = pushAgentsCard();
    bindAgentTargetFromCard(msgId, "p1");
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    expect(toast).toHaveBeenCalledWith("info", expect.stringContaining("kimi pane"));
  });

  it("同 tab 换 agent(大概率同项目):不写便签", () => {
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    const msgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: {
        items: [
          { tabId: "p1", agentId: "claude-code", displayName: "Claude Code", waiting: false, label: "kimi pane" },
        ],
      },
    });
    bindAgentTargetFromCard(msgId, "p1");
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    expect(useStore.getState().agentTarget?.agentId).toBe("claude-code");
  });

  it("连续两次切换:便签只保留最后一次(覆盖写)", () => {
    useStore.setState({
      agentTarget: { tabId: "p9", agentId: "a", displayName: "A", label: "old pane" },
    });
    const msgId = pushAgentsCard();
    bindAgentTargetFromCard(msgId, "p1");
    bindAgentTargetFromCard(msgId, "p2");
    const note = useStore.getState().pendingAgentTargetNote!;
    expect(note).toContain("kimi pane"); // from = p1
    expect(note).toContain("claude pane"); // to = p2
    expect(note).not.toContain("old pane");
  });
});

describe("chatCommands: /memory", () => {
  it("/memory(无参)与未知子命令:输出用法帮助,只提 /memory stats,本地消费不转发", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    useStore.setState({
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    expect(tryChatCommand("/memory")).toBe(true);
    const usage = useStore.getState().messages.at(-1)!.content;
    expect(usage).toContain("/memory stats");
    expect(usage).not.toContain("review");
    expect(tryChatCommand("/memory frobnicate")).toBe(true);
    expect(useStore.getState().messages.at(-1)!.content).toContain("/memory stats");
    // 命中 kaya 自身命令族,即使已绑定 agent 也不转发
    expect(cmd).not.toHaveBeenCalled();
  });

  it("/memory stats 返回前切换会话，统计不会写入新会话", async () => {
    const { invokeMock } = await import("../../test/setup");
    invokeMock.mockResolvedValueOnce({ enabled: false, cleanup_pending: false, read_error: null, live: null });
    useStore.setState({ currentConversationId: "first" });
    expect(tryChatCommand("/memory stats")).toBe(true);
    useStore.setState({ currentConversationId: "next" });
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(useStore.getState().messages).toEqual([]);
  });

  it("/memory stats 仅展示 Codex 原生计数，不泄漏跨项目摘要", async () => {
    const { invokeMock } = await import("../../test/setup");
    invokeMock.mockResolvedValueOnce({ enabled:true, cleanup_pending:false,read_error:null,live:{summary:"private marker",ready:true,consolidated_threads:2} });
    expect(tryChatCommand("/memory stats")).toBe(true);
    await vi.waitFor(() => expect(useStore.getState().messages.at(-1)?.content).toContain("2"));
    expect(useStore.getState().messages.at(-1)?.content).not.toContain("private marker");
    expect(invokeMock).toHaveBeenCalledWith("codex_shared_memory",{includeSummary:true});
  });
});

describe("newChatSession", () => {
  it("/new 同步新建会话并清空当前消息", () => {
    useStore.getState().pushMessage({ role: "user", content: "旧会话消息" });
    const prevSession = useStore.getState().chatSessionId;
    newChatSession();
    expect(useStore.getState().chatSessionId).not.toBe(prevSession);
    expect(useStore.getState().messages).toHaveLength(0);
  });
});

describe("chatCommands: /compact(2026-10-02,会话压缩)", () => {
  function seedConversation() {
    useStore.getState().pushMessage({ role: "user", content: "旧消息" });
    useStore.setState({ currentConversationId: "c_1" });
  }

  it.each(["conversation", "workspace", "model configuration"] as const)("压缩提交前原 %s 失效，取消压缩", async (invalidated) => {
    seedConversation();
    const compact = vi.spyOn(llmClient, "llmCompactConversation").mockResolvedValue({ summary: "", dropped_messages: 0 });

    expect(tryChatCommand("/compact")).toBe(true);
    if (invalidated === "workspace") {
      useStore.setState({ chatWorkspace: {project_id:"x",canonical_root:"/tmp/a",revision:"1",grant_revision:"1"} });
    } else if (invalidated === "model configuration") {
      useStore.setState((state) => ({ llm: { ...state.llm, model: "changed-in-place" } }));
    } else {
      useStore.getState().setCurrentConversationId("next");
    }

    await vi.waitFor(() => expect(useStore.getState().compactInProgress).toBe(false));
    expect(compact).not.toHaveBeenCalled();
  });

  it("Codex 只压缩当前线程，不触发旧记忆巩固", async () => {
    seedConversation();
    const compact = vi.spyOn(llmClient, "llmCompactConversation").mockResolvedValue({ summary: "", dropped_messages: 0 });
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => expect(compact).toHaveBeenCalledTimes(1));
    expect(compact).toHaveBeenCalledWith("c_1", expect.objectContaining({runtime:"codex"}));
  });

  it("空会话 → 提示无可压缩内容,不调 IPC", async () => {
    const compact = vi.spyOn(llmClient, "llmCompactConversation");
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      expect(
        useStore.getState().messages.some((m) => m.content.includes("还没有可压缩")),
      ).toBe(true);
    });
    expect(compact).not.toHaveBeenCalled();
  });

  it("在途回合 → toast 忙,不调 IPC", async () => {
    seedConversation();
    useStore.setState({ llmStreaming: true });
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    const compact = vi.spyOn(llmClient, "llmCompactConversation");
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("停止后再压缩"));
    });
    expect(compact).not.toHaveBeenCalled();
  });

  it("成功:只执行线程压缩,摘要确认消息入 store", async () => {
    seedConversation();
    const compact = vi
      .spyOn(llmClient, "llmCompactConversation")
      .mockImplementation(async (convId) => {
        expect(convId).toBe("c_1");
        return { summary: "摘要正文", dropped_messages: 5 };
      });
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      const m = useStore.getState().messages.at(-1)!;
      expect(m.role).toBe("assistant");
      expect(m.content).toContain("摘要正文");
      expect(m.content).toContain("5");
    });
    expect(compact).toHaveBeenCalledTimes(1);
    // 可见历史保留(只压 LLM 上下文):原用户消息仍在。
    expect(useStore.getState().messages.some((m) => m.content === "旧消息")).toBe(true);
  });

  it("compactInProgress 闸:进行中置位 + 禁重入,落定后复位(2026-10-04 range I2)", async () => {
    seedConversation();
    let releaseCompact!: (v: { summary: string; dropped_messages: number }) => void;
    const compact = vi
      .spyOn(llmClient, "llmCompactConversation")
      .mockImplementation(
        () =>
          new Promise((resolve) => {
            releaseCompact = resolve;
          }),
      );
    const toast = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    expect(tryChatCommand("/compact")).toBe(true);
    // 压缩在飞:标志置位(Composer 发送闸读它禁发)。
    await vi.waitFor(() => {
      expect(useStore.getState().compactInProgress).toBe(true);
    });
    // 重入被拦(busy toast,不产生第二条压缩)。
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      expect(toast).toHaveBeenCalledWith("error", expect.stringContaining("停止后再压缩"));
    });
    expect(compact).toHaveBeenCalledTimes(1);
    // 落定后标志复位(成功与失败路径都走 finally)。
    releaseCompact({ summary: "摘要正文", dropped_messages: 1 });
    await vi.waitFor(() => {
      expect(useStore.getState().compactInProgress).toBe(false);
    });
  });

  it("nothing_to_compact → 空提示消息(不 toast 错误)", async () => {
    seedConversation();
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
      new Error("nothing_to_compact"),
    );
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      expect(
        useStore.getState().messages.some((m) => m.content.includes("还没有可压缩")),
      ).toBe(true);
    });
  });

  it("entitlement 前缀错误 → 状态消息变登录/订阅引导(不裸透英文前缀)", async () => {
    seedConversation();
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
      new Error("entitlement: not logged in"),
    );
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      const m = useStore.getState().messages.at(-1)!;
      expect(m.content).toContain("请先登录");
      expect(m.content).not.toContain("entitlement:");
    });
  });

  it("entitlement: subscription expired → 状态消息变订阅续费引导（不裸透哨兵）", async () => {
    seedConversation();
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
      new Error("entitlement: subscription expired"),
    );
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      const m = useStore.getState().messages.at(-1)!;
      expect(m.content).toContain("订阅已过期");
      expect(m.content).not.toContain("entitlement:");
    });
  });

  it("builtin_model_rejected:unknown_model → 重置内置模型为跟随默认并展示友好文案", async () => {
    seedConversation();
    useStore.setState({ builtinChatModel: "removed-model" });
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
      new Error("builtin_model_rejected:unknown_model"),
    );
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      const m = useStore.getState().messages.at(-1)!;
      expect(useStore.getState().builtinChatModel).toBe("");
      expect(m.content).not.toContain("builtin_model_rejected:");
      expect(m.content).toContain("默认");
    });
  });

  it("conversation_busy(Rust 在途互斥兜底)→ 状态消息变忙提示", async () => {
    seedConversation();
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
      new Error("conversation_busy"),
    );
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      expect(useStore.getState().messages.at(-1)!.content).toContain("停止后再压缩");
    });
  });

  it("其他失败 → 状态消息变 compactFailed 带错误文本", async () => {
    seedConversation();
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(new Error("网络超时"));
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      const m = useStore.getState().messages.at(-1)!;
      expect(m.content).toContain("压缩失败");
      expect(m.content).toContain("网络超时");
    });
  });

  it("codex_runtime: 错误 → 状态消息走 formatCodexRuntimeError 本地化，不暴露原始前缀", async () => {
    seedConversation();
    vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
      new Error("codex_runtime:route_revoked"),
    );
    expect(tryChatCommand("/compact")).toBe(true);
    await vi.waitFor(() => {
      const m = useStore.getState().messages.at(-1)!;
      expect(m.content).toContain("压缩失败");
      expect(m.content).toContain("网关路由");
      expect(m.content).not.toContain("codex_runtime:");
    });
  });

  it("网关错误哨兵 → 状态消息经 localizeChatError 本地化，不暴露裸哨兵", async () => {
    const cases = [
      { raw: "gateway_unavailable", hint: "本地模型网关已停止或不可用" },
      { raw: "gateway_owner_blocked:com.kaya.dev", hint: "com.kaya.dev" },
      { raw: "API error: gateway_route_revoked", hint: "网关路由或凭据已变更或失效" },
      { raw: "chatgpt_subscription_unqualified", hint: "ChatGPT 订阅模型" },
    ];
    for (const c of cases) {
      useStore.setState({ messages: [], compactInProgress: false });
      seedConversation();
      vi.spyOn(llmClient, "llmCompactConversation").mockRejectedValue(
        new Error(c.raw),
      );
      expect(tryChatCommand("/compact")).toBe(true);
      await vi.waitFor(() => {
        const m = useStore.getState().messages.at(-1)!;
        expect(m.content).toContain("压缩失败");
        expect(m.content).toContain(c.hint);
        expect(m.content).not.toContain("gateway_unavailable");
        expect(m.content).not.toContain("gateway_owner_blocked");
        expect(m.content).not.toContain("gateway_route_revoked");
        expect(m.content).not.toContain("chatgpt_subscription_unqualified");
      });
    }
  });

});

describe("executeAgentCommand", () => {
  const target = { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "Kimi Code #1" };

  it("按显式 target 发送原文和 agentId", async () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    await executeAgentCommand(target, "/compact");
    expect(cmd).toHaveBeenCalledWith("p1", "/compact", "kimi-code");
  });

  it("remote target 在本地 IPC 前同步拒绝", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    expect(() => executeAgentCommand({ ...target, deviceId: "dev-b" }, "/compact")).toThrow();
    expect(cmd).not.toHaveBeenCalled();
  });

  it("超过 200 字节时在本地 IPC 前同步拒绝", () => {
    const cmd = vi.spyOn(tauri, "agentCommand").mockResolvedValue(undefined);
    expect(() => executeAgentCommand(target, "x".repeat(201))).toThrow();
    expect(cmd).not.toHaveBeenCalled();
  });
});
