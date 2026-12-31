import { selectThreadWorkContext, selectedThreadWorkContext } from "../coordinationThreadContext";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { useAuth } from "../auth";
import { invokeMock, sendLlmEvent, toastWarningMock } from "../../test/setup";
import { runAgent, stopAgent } from "../llm";
import { registerLlmEventListener } from "../llmEventListener";
import { switchActiveModel } from "../modelProfiles";
import { newChatSession } from "../newChatSession";
import { resumeChat } from "../resumeChat";

const previous = {
  conversation_id: "c_previous",
  resume_fingerprint: "ab".repeat(32),
  messages: [{ id: "m_previous", role: "assistant", created_at: 42, content: "earlier answer",
    toolCalls: [{ name: "run_shell", args: {command:"never retry"} }], reasoning:"private",images:[{}] }],
};

beforeEach(() => {
  toastWarningMock.mockClear();
  const initial = useStore.getInitialState();
  useStore.setState({
    ...initial, chatSessionId:"s_current", currentConversationId:"c_current",
    activeModelId:"p_aaa00001:plain",
    modelProfiles:[{...initial.modelProfiles[0]!, id:"p_aaa00001:plain", model:"plain", kind:"byok"}],
    llm:{...initial.llm, model:"plain",provider:"openai-compatible"},
    pendingHandoffSummary:"unrelated",lastSentText:"old retry",
  });
});

describe("Codex 历史会话", () => {
  it.each([1, 50])("已有 %i 条历史时，同供应商连续空切 50 次不挤掉最早的 A，可从原卡恢复", async (count) => {
    const a = useStore.getState().modelProfiles[0]!;
    const b = { ...a, id: "p_aaa00001:second", model: "second" };
    const messages = [{ id: "m_a", role: "user" as const, content: "question A", createdAt: 1 }];
    useStore.setState({ modelProfiles: [a, b], messages, currentConversationId: "c_a" });
    // 模拟宿主共用的 50 条插入顺序上限：非校验切换和显式创建都占一个名额。
    const history = Array.from({ length: count }, (_, i) => i === 0 ? "c_a" : `saved_${i}`);
    const original = [...history];
    let creates = 0;
    function create() {
      if (history.length === 50) history.shift();
      const id = `empty_${++creates}`;
      history.push(id);
      return id;
    }
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "llm_new_conversation") return create();
      if (cmd === "codex_runtime_prepare_switch") {
        const { args } = payload as { args: { validate_only?: boolean; old_conversation_id: string | null } };
        return { conversation_id: args.validate_only ? args.old_conversation_id ?? "" : create(),
          handoff_summary: null, summary_redactions: 0 };
      }
      if (cmd === "codex_open_session") {
        if (!history.includes("c_a")) throw "codex_runtime:session_unavailable";
        return { ...previous, conversation_id: "c_a" };
      }
    });
    for (let i = 0; i < 50; i++) {
      const target = i % 2 ? a : b;
      expect((await switchActiveModel(target.id))?.id).toBe(target.id);
      if (i === 0 && count === 50) expect(history).toContain("c_a");
    }
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_prepare_switch")).toHaveLength(50);
    expect(useStore.getState()).toMatchObject({
      currentConversationId: "", chatSessionId: "s_current", messages, pendingHandoffSummary: null, pendingHandoffId: null,
    });
    await resumeChat("s_current", 123);
    expect(useStore.getState().currentConversationId).toBe("c_a");
    expect(history).toEqual(original);
    expect(creates).toBe(0);
  });

  it("跨供应商仍由宿主准备交接，同供应商校验失败不丢原绑定或交接", async () => {
    const a = useStore.getState().modelProfiles[0]!;
    const b = { ...a, id: "p_bbb00002:plain" };
    const c = { ...b, id: "p_bbb00002:second", model: "second" };
    useStore.setState({ modelProfiles: [a, b, c] });
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd !== "codex_runtime_prepare_switch") return;
      const { args } = payload as { args: { validate_only?: boolean } };
      if (args.validate_only) throw "codex_runtime:model_unsupported";
      return { conversation_id: "c_b", handoff_id: "h_b", handoff_summary: "guarded", summary_redactions: 1 };
    });
    await switchActiveModel(b.id);
    expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
      args: expect.objectContaining({ old_conversation_id: "c_current", carry_summary: true }),
    });
    await expect(switchActiveModel(c.id)).rejects.toThrow("codex_runtime:model_unsupported");
    expect(useStore.getState()).toMatchObject({
      activeModelId: b.id, currentConversationId: "c_b", pendingHandoffId: "h_b", pendingHandoffSummary: "guarded",
    });
  });

  it.each(["原会话", "新会话"])("同供应商 A → B 各自完成回合，在%s切回 A 后能按原卡片继续 A，且不交接 B", async (scenario) => {
    const a = useStore.getState().modelProfiles[0]!;
    const b = { ...a, id: "p_aaa00001:second", model: "second", reasoningModel: "second" };
    useStore.setState({ modelProfiles: [a, b], currentConversationId: "", pendingHandoffSummary: null });
    const unlisten = await registerLlmEventListener();
    const freshIds = ["c_a", "c_b"];
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "llm_new_conversation") return freshIds.shift();
      if (cmd === "codex_runtime_prepare_switch") {
        const { args } = payload as { args: { old_conversation_id: string | null } };
        return { conversation_id: args.old_conversation_id ?? "", handoff_summary: null, summary_redactions: 0 };
      }
      if (cmd === "codex_open_session") return { ...previous, conversation_id: "c_a" };
      if (cmd === "llm_chat") return "user_message";
    });
    async function send(text: string) {
      expect(await runAgent({ userText: text })).toBe("started");
      const call = invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_chat").at(-1)!;
      const { args } = call[1] as { args: { conversation_id: string; turn_id: string } };
      const event = { conversation_id: args.conversation_id, turn_id: args.turn_id, turn_origin: "desktop", ts: Date.now() };
      sendLlmEvent({ ...event, kind: "text_delta", message_id: `reply-${text}`, delta: `answer ${text}` });
      sendLlmEvent({ ...event, kind: "chat_finished", finish_reason: "stop", error: null });
      expect(useStore.getState().llmStreaming).toBe(false);
      return args;
    }
    try {
      expect(await send("A")).toMatchObject({ conversation_id: "c_a", options: { model: "plain" } });
      const historyA = useStore.getState().messages;
      await switchActiveModel(b.id);
      expect(useStore.getState()).toMatchObject({ currentConversationId: "", messages: historyA });
      expect(freshIds).toEqual(["c_b"]);
      const second = await send("B");
      expect(second).toMatchObject({ conversation_id: "c_b", chat_session_id: "s_current", options: { model: "second" } });
      expect(second).not.toHaveProperty("handoff_summary");
      expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
        args: expect.objectContaining({ old_conversation_id: "c_a", carry_summary: false, validate_only: true }),
      });
      if (scenario === "新会话") newChatSession();
      await switchActiveModel(a.id);
      expect(useStore.getState().currentConversationId).toBe("");
      await resumeChat("s_current", 123);
      expect(invokeMock).toHaveBeenCalledWith("codex_open_session", {
        sessionId: "s_current", providerId: "p_aaa00001", modelId: "plain", workspace: null,
      });
      if (scenario === "原会话") expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("image_attachments_cleanup");
      expect(useStore.getState().messages.map((m) => m.content)).toEqual(["earlier answer"]);
      expect(await send("continue A")).toMatchObject({
        conversation_id: "c_a", chat_session_id: "s_current", options: { model: "plain" }, user_text: "continue A",
        resume_fingerprint: previous.resume_fingerprint,
      });
      expect(await send("later")).not.toHaveProperty("resume_fingerprint");
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_new_conversation")).toHaveLength(2);
    } finally {
      unlisten();
    }
  });

  it.each([undefined, null, "", "ab", "A".repeat(64), "g".repeat(64), "a".repeat(65)])(
    "拒绝缺失或非法的恢复指纹 %s，不更换原会话", async (resume_fingerprint) => {
      invokeMock.mockResolvedValue({ ...previous, resume_fingerprint });
      await resumeChat("s_previous", 123);
      expect(useStore.getState().chatSessionId).toBe("s_current");
      expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("无法继续"));
      expect(invokeMock.mock.calls.map(([cmd]) => cmd)).toEqual(["codex_open_session"]);
    },
  );

  it("打开后重载保留精确绑定，前置拒绝和协调回执不代替 Chat 提交", async () => {
    const replies = ["codex_runtime:session_unavailable", "coordination:duplicate", "coordination:queued_without_chat", "u_ok"];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_open_session") return previous;
      if (cmd !== "llm_chat") return;
      const reply = replies.shift();
      if (reply?.startsWith("codex_runtime:")) throw reply;
      return reply;
    });
    await resumeChat("s_previous", 123);
    const saved = JSON.parse(localStorage.getItem("kaya")!);
    expect(saved.version).toBe(72);
    useStore.setState(useStore.getInitialState());
    localStorage.setItem("kaya", JSON.stringify(saved));
    await useStore.persist.rehydrate();
    useStore.setState({ modelProfiles: [{ ...useStore.getInitialState().modelProfiles[0]!,
      id: "p_aaa00001:plain", model: "plain", kind: "byok" }] });
    for (const outcome of ["failed", "started", "started", "started"]) {
      expect(await runAgent({ userText: "continue please" })).toBe(outcome);
      const call = invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_chat").at(-1)!;
      expect(call[1]).toMatchObject({ args: {
        conversation_id: "c_previous", chat_session_id: "s_previous", resume_fingerprint: previous.resume_fingerprint,
      } });
      if (outcome === "failed") {
        expect(useStore.getState().messages.at(-1)?.content).toContain("无法继续");
        expect(useStore.getState().messages.some((m) => m.role === "user")).toBe(false);
      }
    }
    expect(JSON.parse(localStorage.getItem("kaya")!).state.pendingChatThread).toBeNull();
  });

  it.each(["宿主回合", "用户首发被拒"])("工作区切回后，%s新分配的 ID 不能挡住同卡片恢复", async (scenario) => {
    useStore.getState().setChatWorkspace({ project_id: "b", canonical_root: "/tmp/b", revision: "1", grant_revision: "2" });
    useStore.getState().setChatWorkspace(null);
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") return "c_empty";
      if (cmd === "codex_open_session") return previous;
      if (cmd === "llm_chat") {
        if (scenario === "用户首发被拒") throw "codex_runtime:gateway_unavailable";
        return "u_auto";
      }
    });
    if (scenario === "宿主回合") {
      expect(await runAgent({ userText: "status", messageKind: "host" })).toBe("started");
      useStore.getState().setLLMStreaming(false);
    } else {
      expect(await runAgent({ userText: "continue" })).toBe("failed");
    }
    expect(useStore.getState().currentConversationId).toBe("c_empty");
    await resumeChat("s_current", 123);
    expect(useStore.getState().currentConversationId).toBe("c_previous");
  });

  it("停止宿主回合不丢失原线程的待发指纹", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_open_session") return previous;
      if (cmd === "llm_chat") return "u";
      if (cmd === "llm_conv_busy") return false;
    });
    await resumeChat("s_previous", 123);
    expect(await runAgent({ userText: "status", messageKind: "host" })).toBe("started");
    stopAgent();
    expect(await runAgent({ userText: "continue" })).toBe("started");
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({ user_text: "continue", conversation_id: "c_previous", resume_fingerprint: previous.resume_fingerprint }),
    });
  });

  it("取消后同一会话重试，迟到的旧提交回执不能清除新首发的指纹", async () => {
    const submissions: Array<{ resolve: (id: string) => void; reject: (error: string) => void }> = [];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_open_session") return previous;
      if (cmd === "llm_chat") return new Promise<string>((resolve, reject) => submissions.push({ resolve, reject }));
    });
    await resumeChat("s_previous", 123);
    const first = runAgent({ userText: "continue" });
    await vi.waitFor(() => expect(submissions).toHaveLength(1));
    stopAgent();
    const retry = runAgent({ userText: "continue" });
    await vi.waitFor(() => expect(submissions).toHaveLength(2));
    submissions[0]!.resolve("u_old");
    await first;
    submissions[1]!.reject("codex_runtime:session_unavailable");
    expect(await retry).toBe("failed");
    expect(JSON.parse(localStorage.getItem("kaya")!).state.pendingChatThread).toMatchObject({
      conversationId: "c_previous", chatSessionId: "s_previous", resumeFingerprint: previous.resume_fingerprint,
    });
    for (const [, payload] of invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_chat")) {
      expect(payload).toMatchObject({ args: { conversation_id: "c_previous", resume_fingerprint: previous.resume_fingerprint } });
    }
  });

  it.each([{ chatSessionId: "wrong" }, { conversationId: "wrong" }, { resumeFingerprint: "bad" }])(
    "v72 重载拒绝错位或损坏的首发绑定 %o，不能按普通新消息发送", async (patch) => {
      invokeMock.mockImplementation(async (cmd) => cmd === "codex_open_session" ? previous : undefined);
      await resumeChat("s_previous", 123);
      const saved = JSON.parse(localStorage.getItem("kaya")!);
      Object.assign(saved.state.pendingChatThread, patch);
      localStorage.setItem("kaya", JSON.stringify(saved));
      await useStore.persist.rehydrate();
      expect(await runAgent({ userText: "continue" })).toBe("failed");
      expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("无法继续"));
      expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("llm_chat");
      await resumeChat("s_previous", 123);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_open_session")).toHaveLength(2);
    },
  );

  it.each([{ messageKind: "host" as const }, { readOnlyReport: true }, { inlineOptimizeAgent: "codex" }])(
    "自动或内联回合不携带或消耗待恢复指纹 %o", async (extra) => {
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "codex_open_session") return previous;
        if (cmd === "llm_chat") return "u_auto";
        if (cmd === "llm_conv_busy") return false;
      });
      await resumeChat("s_previous", 123);
      expect(await runAgent({ userText: "status", ...extra })).toBe("started");
      const request = invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat")![1];
      expect(request).not.toHaveProperty("args.resume_fingerprint");
      useStore.getState().setLLMStreaming(false);
      expect(await runAgent({ userText: "continue" })).toBe("started");
      expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
        args: expect.objectContaining({ user_text: "continue", resume_fingerprint: previous.resume_fingerprint }),
      });
    },
  );

  it("提交事件早于 IPC 回包时立即落盘清除，迟到的错误不恢复指纹", async () => {
    let reject!: (reason: string) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_open_session") return previous;
      if (cmd === "llm_chat") return new Promise((_, fail) => { reject = fail; });
    });
    await resumeChat("s_previous", 123);
    const unlisten = await registerLlmEventListener();
    try {
      const sending = runAgent({ userText: "continue" });
      await vi.waitFor(() => expect(reject).toBeDefined());
      const anchor = useStore.getState().messages.at(-1)!.turnIdentity!;
      const identity = { ...anchor, runtime_turn_id: "runtime", process_epoch: "epoch", turn_origin: "desktop" };
      const commit = { kind: "user_message_committed", conversation_id: "c_previous", message_id: "u_a",
        current_holder: true, event_seq: 1, content: "continue", ts: Date.now() };
      sendLlmEvent({ ...commit, turn_identity: { ...identity, runtime_turn_id: "other", turn_id: "other" } });
      expect(useStore.getState().pendingChatThread).toBeTruthy();
      sendLlmEvent({ ...commit, turn_identity: identity });
      expect(JSON.parse(localStorage.getItem("kaya")!).state.pendingChatThread).toBeNull();
      reject("codex_runtime:session_unavailable");
      expect(await sending).toBe("started");
      expect(useStore.getState().pendingChatThread).toBeNull();
    } finally {
      unlisten();
    }
  });

  it("首发带图在暂存之前被拒，改发纯文字仍携带指纹", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_open_session") return previous;
      if (cmd === "llm_chat") return "u";
    });
    await resumeChat("s_previous", 123);
    const images = [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }];
    expect(await runAgent({ userText: "continue", images })).toBe("failed");
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("文字"));
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("image_attachments_stage");
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("llm_chat");
    expect(await runAgent({ userText: "continue" })).toBe("started");
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({ resume_fingerprint: previous.resume_fingerprint }),
    });
  });

  it.each(["model", "workspace", "login"])("精确恢复后切换 %s，必须重新打开或新建后再发送", async (change) => {
    const account = { user_id: "a", provider: "wechat" as const, nickname: null, email: null,
      plan: "monthly" as const, status: "active" as const, has_access: true, trial_started_at: null,
      trial_expires_at: null, subscription_expires_at: null, verified_at: "2026-12-01T00:00:00Z" };
    useAuth.setState({ snapshot: account });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_open_session") return previous;
      if (cmd === "codex_runtime_prepare_switch") return { conversation_id: "c_empty", handoff_summary: null, summary_redactions: 0 };
      if (cmd === "llm_new_conversation") return "c_new";
      if (cmd === "llm_chat") return "u";
    });
    await resumeChat("s_previous", 123);
    if (change === "model") {
      const other = { ...useStore.getState().modelProfiles[0]!, id: "p_aaa00001:second", model: "second" };
      useStore.getState().upsertModelProfile(other);
      await switchActiveModel(other.id);
    }
    if (change === "workspace") useStore.getState().setChatWorkspace({
      project_id: "b", canonical_root: "/tmp/b", revision: "1", grant_revision: "2",
    });
    if (change === "login") {
      useAuth.setState({ snapshot: null });
      useAuth.setState({ snapshot: account });
    }
    expect(await runAgent({ userText: "continue" })).toBe("failed");
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("无法继续"));
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("llm_new_conversation");
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("llm_chat");
    newChatSession();
    expect(await runAgent({ userText: "start over" })).toBe("started");
    expect(invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat")![1]).not.toHaveProperty("args.resume_fingerprint");
  });

  it("恢复仅限显示文本，不重放请求、工具、内部推理或旧重试内容", async () => {
    invokeMock.mockResolvedValue(previous);
    selectThreadWorkContext("s_current", {work_item_id: "a", expected_work_revision: 1, project_scope: ["a"], action_scope: ["edit"]});
    await resumeChat("s_previous",123);
    expect(selectedThreadWorkContext("s_current")).toBeUndefined();
    expect(invokeMock.mock.calls.map(([cmd])=>cmd)).toEqual(["codex_open_session", "image_attachments_cleanup"]);
    expect(invokeMock).toHaveBeenCalledWith("image_attachments_cleanup", { chatSessionId: "s_current" });
    expect(useStore.getState()).toMatchObject({
      currentConversationId:"c_previous", chatSessionId:"s_previous",
      pendingHandoffSummary:null,lastSentText:null,
    });
    expect(useStore.getState().messages).toEqual([
      {id:"m_previous",rustMessageId:"m_previous",role:"assistant",createdAt:42,content:"earlier answer"},
    ]);
  });

  it("历史内容无效时保留原会话和临时图片", async () => {
    invokeMock.mockResolvedValue({ ...previous, messages: [{ role: "system" }] });
    await resumeChat("s_previous", 123);
    expect(useStore.getState().chatSessionId).toBe("s_current");
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).toEqual(["codex_open_session"]);
  });

  it.each(["turn","session","model","workspace","login"])("加载期间 %s 变化后不覆盖用户选择", async (reason) => {
    let finish!:()=>void;
    invokeMock.mockImplementationOnce(()=>new Promise((resolve)=>{finish=()=>resolve(previous);}));
    const waiting=resumeChat("s_previous",123);
    if(reason==="session") useStore.getState().startNewChatSession();
    if(reason==="turn") useStore.getState().setLLMStreaming(true);
    if(reason==="model") useStore.setState({activeModelId:"builtin"});
    if(reason==="login") useAuth.setState({snapshot: {
      user_id: "account-b", provider: "wechat", nickname: null, email: null,
      plan: "monthly", status: "active", has_access: true, trial_started_at: null,
      trial_expires_at: null, subscription_expires_at: null, verified_at: "2026-12-01T00:00:00Z",
    }});
    if(reason==="workspace") useStore.getState().setChatWorkspace({project_id:"x",revision:"2",grant_revision:"1",canonical_root:"/tmp/x"});
    await resumeChat("s_racing",124);
    finish();
    await waiting;
    expect(useStore.getState().currentConversationId).not.toBe("c_previous");
    expect(invokeMock.mock.calls.filter(([cmd])=>cmd==="codex_open_session")).toHaveLength(1);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "image_attachments_cleanup")).toBe(false);
  });

  it("内置模型会话恢复携带 providerId='builtin' 与当前 builtinChatModel 并恢复历史", async () => {
    const initial = useStore.getInitialState();
    useStore.setState({
      ...initial,
      chatSessionId: "s_current",
      currentConversationId: "c_current",
      activeModelId: "builtin",
      builtinChatModel: "kimi-k2",
      modelProfiles: [initial.modelProfiles[0]!],
      llm: { ...initial.llm, provider: "yunhou", model: "" },
      chatWorkspace: null,
    });
    invokeMock.mockResolvedValue(previous);
    await resumeChat("s_builtin_prev", 456);
    expect(invokeMock).toHaveBeenCalledWith("codex_open_session", {
      sessionId: "s_builtin_prev",
      providerId: "builtin",
      modelId: "kimi-k2",
      workspace: null,
    });
    expect(useStore.getState()).toMatchObject({
      chatSessionId: "s_builtin_prev",
      currentConversationId: "c_previous",
    });
    expect(useStore.getState().messages.map((m) => m.content)).toEqual(["earlier answer"]);
  });
});
