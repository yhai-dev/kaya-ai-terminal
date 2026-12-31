import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, fireEvent, waitFor } from "@testing-library/react";
import { MessageItem } from "../MessageItem";
import {
  dismissInteraction,
  handleInteractionEvent,
  __resetInteractionsForTests,
} from "../../lib/interactionNotices";
import * as tauri from "../../lib/tauri";
import { invokeMock } from "../../test/setup";
import { tryChatCommand } from "../../lib/chatCommands";
import { runAgent } from "../../lib/llm";
import { switchActiveModel } from "../../lib/modelProfiles";
import { useStore, type InteractionNotice, type Message } from "../../lib/store";
import { applyInteractionEvent, __resetRunningAgentsForTests } from "../../lib/runningAgents";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../../lib/peerSync";

// 未捕获实例身份的历史卡片只读；保留真实身份校验。
vi.mock("../../lib/interactionNotices", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../lib/interactionNotices")>(),
  dismissInteraction: vi.fn(),
}));

function noticeMsg(
  status: InteractionNotice["status"],
  options?: { key: string; label: string }[],
  answerLabel?: string,
) {
  return {
    id: "m1",
    role: "assistant" as const,
    content: "",
    createdAt: 1,
    interactionNotice: {
      tab_id: "t1",
      tab_label: "测试tab",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
      options,
      answer_label: answerLabel,
      status,
    },
  };
}

describe("MessageItem interactionNotice (InteractionCard)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("pending:文案含 agent_id 与 excerpt,只有 [忽略] 一个动作", () => {
    const { container } = render(<MessageItem m={noticeMsg("pending")} />);
    const card = screen.getByTestId("interaction-card");
    expect(card).toHaveTextContent("kimi-code");
    expect(card).toHaveTextContent("Allow write? [y/n]");
    expect(screen.getByTestId("interaction-dismiss")).toBeEnabled();
    // 历史卡片不能凭 tab 名猜测当前可操作实例。
    expect(container.querySelector('button[data-decision-key="1"]')).toBeNull();
    expect(screen.queryByTestId("interaction-focus")).toBeNull();
  });

  it("pending + 菜单选项但无原实例身份:卡片仍只有 [忽略]", () => {
    const opts = [
      { key: "1", label: "Approve once" },
      { key: "2", label: "Approve for this session" },
    ];
    const { container } = render(<MessageItem m={noticeMsg("pending", opts)} />);
    expect(container.querySelector('button[data-decision-key="1"]')).toBeNull();
    expect(screen.queryByTestId("interaction-focus")).toBeNull();
    expect(screen.getByTestId("interaction-dismiss")).toBeEnabled();
  });

  it("点忽略 → dismissInteraction(m.id) 被调", () => {
    render(<MessageItem m={noticeMsg("pending")} />);
    fireEvent.click(screen.getByTestId("interaction-dismiss"));
    expect(dismissInteraction).toHaveBeenCalledWith("m1");
  });

  it("终态渲染摘要行(focused / dismissed / resolved)+ data-status", () => {
    for (const status of ["focused", "dismissed", "resolved"] as const) {
      const { unmount } = render(<MessageItem m={noticeMsg(status)} />);
      const summary = screen.getByTestId("interaction-summary");
      expect(summary).toHaveAttribute("data-status", status);
      // focused 摘要仅为兼容旧持久化卡片保留(新卡片不再产生该态);
      // dismissed/resolved 是 agent 维度。
      expect(summary).toHaveTextContent(status === "focused" ? "测试tab" : "kimi-code");
      // 终态不再出按钮
      expect(screen.queryByTestId("interaction-dismiss")).toBeNull();
      unmount();
    }
  });

  it("answered 终态:摘要行带所选 label,不出按钮", () => {
    render(<MessageItem m={noticeMsg("answered", undefined, "Approve once")} />);
    const summary = screen.getByTestId("interaction-summary");
    expect(summary).toHaveAttribute("data-status", "answered");
    expect(summary).toHaveTextContent("Approve once");
    expect(screen.queryByTestId("interaction-dismiss")).toBeNull();
  });

  it("远程 pending 卡片：合法 waiting ticket 下 control 可应答、observe 模式阻塞并展示原因", async () => {
    const setupRemote = (accessMode: "control" | "observe", waitingToken: string): Message => {
      __resetRunningAgentsForTests();
      __resetPeerSyncForTests();
      __resetInteractionsForTests();
      invokeMock.mockReset();
      useStore.setState({ messages: [] });
      __seedPeerDeviceForTest({
        device_id: "dev-b",
        device_name: "公司 PC",
        online: true,
        protocol_v: 2,
        incompatible_version: false,
        last_seen_ms: 1,
      });
      const evt = {
        kind: "waiting" as const,
        tab_id: "remote:dev-b:t1",
        agent_id: "kimi-code",
        excerpt: "Confirm?",
        options: [{ key: "1", label: "Yes" }],
      };
      applyInteractionEvent(
        evt,
        { deviceId: "dev-b", deviceName: "公司 PC" },
        { generation: "g1", waitingToken, accessMode },
      );
      handleInteractionEvent(evt);
      return useStore.getState().messages.at(-1)!;
    };

    // 正向基线：持有合法 waitingToken + 捕获实例身份时，control 模式按钮可渲染且可点击应答。
    const controlMsg = setupRemote("control", "ticket-ctrl");
    invokeMock.mockResolvedValueOnce(undefined);
    const controlView = render(<MessageItem m={controlMsg} />);
    expect(screen.getByTestId("interaction-card-origin")).toHaveTextContent("公司 PC");
    expect(screen.queryByTestId("interaction-unavailable-reason")).toBeNull();
    const optionBtn = controlView.container.querySelector(
      'button[data-decision-key="1"]',
    ) as HTMLButtonElement | null;
    expect(optionBtn).not.toBeNull();
    expect(optionBtn).toBeEnabled();
    fireEvent.click(optionBtn!);
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("peer_interaction_answer", {
        deviceId: "dev-b",
        paneId: "t1",
        agentId: "kimi-code",
        generation: "g1",
        waitingToken: "ticket-ctrl",
        key: "1",
      }),
    );
    controlView.unmount();

    // 负向边界：同样具备合法 waitingToken 与实例身份，observe 模式必须隐藏/禁用应答按钮并给出只读原因。
    const observeMsg = setupRemote("observe", "ticket-obs");
    const observeView = render(<MessageItem m={observeMsg} />);
    expect(screen.getByTestId("interaction-card-origin")).toHaveTextContent("公司 PC");
    expect(screen.getByTestId("interaction-unavailable-reason")).toHaveTextContent(/只读观测/);
    expect(observeView.container.querySelector('button[data-decision-key="1"]')).toBeNull();
    expect(screen.queryByRole("button", { name: "1 Yes" })).toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();
  });
});

// ─── /agents 卡片(2026-08-18)─────────────────────────────────────────
describe("MessageItem: /agents 卡片", () => {
  it("渲染 items 与绑定按钮;点击写绑定态;解除按钮清空", () => {
    const msg: Message = {
      id: "m-agents",
      role: "assistant",
      content: "",
      createdAt: 1,
      agentsNotice: {
        items: [
          { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: true, label: "kimi pane" },
        ],
      },
    };
    // bindAgentTargetFromCard 按 messageId 在 store.messages 里查卡片
    // (找不到则 fail-closed 直接 return),所以消息必须先入 store。
    useStore.setState({ messages: [msg], agentTarget: null });
    const { rerender } = render(<MessageItem m={msg} />);
    expect(screen.getByTestId("agents-card")).toBeTruthy();
    fireEvent.click(screen.getByTestId("agents-bind-p1"));
    expect(useStore.getState().agentTarget?.tabId).toBe("p1");
    // Round2 M-1:头部解除按钮由 live agentTarget 驱动(bind 已写 store,
    // narrow selector 即时触发重渲染),卡片不再存绑定快照(Round3 删除
    // boundTabId 死字段,bind/unbind 不回写消息)。rerender 用 store 里
    // 当前 message(无回写时与首帧同一对象,模拟父列表透传)。
    const updated = useStore.getState().messages.find((x) => x.id === "m-agents")!;
    rerender(<MessageItem m={updated} />);
    fireEvent.click(screen.getByTestId("agents-unbind"));
    expect(useStore.getState().agentTarget).toBeNull();
  });

  it("空态:无运行 agent 时显示引导文案", () => {
    const msg: Message = {
      id: "m-agents-empty",
      role: "assistant",
      content: "",
      createdAt: 1,
      agentsNotice: { items: [] },
    };
    render(<MessageItem m={msg} />);
    expect(screen.getByTestId("agents-card")).toBeTruthy();
    // zh-CN 文案子串(测试 locale 为 zh-CN)
    expect(document.body.textContent).toContain("没有运行中的协同 agent");
  });

  it("远程条目展示设备名且 observe 模式渲染只读标记", () => {
    const msg: Message = {
      id: "m-agents-remote",
      role: "assistant",
      content: "",
      createdAt: 1,
      agentsNotice: {
        items: [
          {
            tabId: "remote:dev-b:p1",
            agentId: "kimi-code",
            displayName: "Kimi Code",
            waiting: false,
            label: "Kimi #1",
            deviceId: "dev-b",
            deviceName: "公司 PC",
            accessMode: "observe",
          },
        ],
      },
    };
    render(<MessageItem m={msg} />);
    const card = screen.getByTestId("agents-card");
    expect(card).toHaveTextContent("[公司 PC]");
    expect(card).toHaveTextContent("仅观测");
  });
});

// ─── /sessions 卡片(2026-08-18)────────────────────────────────────────
describe("MessageItem: /sessions 卡片", () => {
  beforeEach(() => {
    __resetInteractionsForTests();
    __resetRunningAgentsForTests();
    useStore.setState(useStore.getInitialState());
  });

  it.each(["工作区", "同供应商模型", "跨供应商模型"])("%s A → B → A 后可从当前卡片恢复原线程并直接发送，保留同会话临时图片", async (change) => {
    const a = { project_id: "a", canonical_root: "/tmp/a", revision: "1", grant_revision: "2", directory_id: "1:2" };
    const initial = useStore.getInitialState();
    const model = { ...initial.modelProfiles[0]!, id: "p_aaaa0001:plain", model: "plain", kind: "byok" as const };
    const crossProvider = change === "跨供应商模型";
    const other = { ...model, id: crossProvider ? "p_bbbb0002:other" : "p_aaaa0001:other", model: "other" };
    useStore.setState({
      chatSessionId: "s_a", chatWorkspace: a, currentConversationId: "c_a",
      activeModelId: model.id, modelProfiles: [model, other], llm: { ...initial.llm, provider: "openai-compatible", model: "plain" },
    });
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "audit_list_sessions") return [{ session_id: "s_a", started_at: 123, user_inputs: 1, is_open: true }];
      if (cmd === "codex_runtime_prepare_switch") {
        const { args } = payload as { args: { validate_only?: boolean; old_conversation_id: string | null; target_model: { model_id: string } } };
        if (args.validate_only) return { conversation_id: args.old_conversation_id ?? "", handoff_summary: null, summary_redactions: 0 };
        return { conversation_id: `empty_${args.target_model.model_id}`, handoff_summary: null, summary_redactions: 0 };
      }
      if (cmd === "codex_open_session") return {
        conversation_id: "c_a", resume_fingerprint: "ab".repeat(32),
        messages: [{ id: "m_a", role: "assistant", content: "answer A", created_at: 124 }],
      };
      if (cmd === "llm_chat") return "user_message";
    });
    expect(tryChatCommand("/sessions")).toBe(true);
    await waitFor(() => expect(useStore.getState().messages.at(-1)?.sessionsNotice).toBeDefined());
    const { unmount } = render(<MessageItem m={useStore.getState().messages.at(-1)!} />);
    expect(screen.queryByTestId("sessions-resume-s_a")).toBeNull();
    await act(async () => {
      if (change === "工作区") {
        useStore.getState().setChatWorkspace({ ...a, project_id: "b", canonical_root: "/tmp/b", directory_id: "1:3" });
        useStore.getState().setChatWorkspace(a);
      } else {
        await switchActiveModel(other.id);
        await switchActiveModel(model.id);
      }
    });
    expect(useStore.getState().currentConversationId).toBe(crossProvider ? "empty_plain" : "");
    fireEvent.click(screen.getByTestId("sessions-resume-s_a"));
    await waitFor(() => expect(useStore.getState().currentConversationId).toBe("c_a"));
    expect(screen.queryByTestId("sessions-resume-s_a")).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("codex_open_session", {
      sessionId: "s_a", providerId: "p_aaaa0001", modelId: "plain", workspace: a,
    });
    expect(useStore.getState().messages.map((m) => m.content)).toEqual(["answer A"]);
    unmount();
    expect(await runAgent({ userText: "continue" })).toBe("started");
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({ conversation_id: "c_a", chat_session_id: "s_a", chat_workspace: a,
        resume_fingerprint: "ab".repeat(32) }),
    });
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("llm_new_conversation");
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("image_attachments_cleanup");
  });

  it("渲染 items 与查看按钮;点击查看触发 auditReadSession 并推历史消息", async () => {
    const read = vi.spyOn(tauri, "auditReadSession").mockResolvedValue([
      { kind: "user-input", ts: 1000, sessionId: "s_aaa", text: "问题一" },
    ]);
    const msg: Message = {
      id: "m-sessions",
      role: "assistant",
      content: "",
      createdAt: 1,
      sessionsNotice: {
        items: [
          { sessionId: "s_aaa", startedAt: 1000, userInputs: 1, isCurrent: false },
        ],
      },
    };
    useStore.setState({ messages: [msg] });
    render(<MessageItem m={msg} />);
    expect(screen.getByTestId("sessions-card")).toBeTruthy();
    expect(document.body.textContent).toContain("s_aaa");
    fireEvent.click(screen.getByTestId("sessions-view-s_aaa"));
    expect(read).toHaveBeenCalledWith("s_aaa");
    // 历史消息异步推入 store(viewSessionFromCard 是 async)
    await vi.waitFor(() => {
      expect(useStore.getState().messages.some((m) => m.content.includes("问题一"))).toBe(true);
    });
    read.mockRestore();
  });

  it("空态:无历史 session 时显示引导文案", () => {
    const msg: Message = {
      id: "m-sessions-empty",
      role: "assistant",
      content: "",
      createdAt: 1,
      sessionsNotice: { items: [] },
    };
    render(<MessageItem m={msg} />);
    expect(screen.getByTestId("sessions-card")).toBeTruthy();
    expect(document.body.textContent).toContain("暂无历史 session");
  });
});
