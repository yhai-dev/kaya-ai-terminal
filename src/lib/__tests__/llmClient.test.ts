// 验证 llmClient wrapper 的 wire format 是 snake_case (CLAUDE.md "Tauri
// command call shape" 章节的硬约束 —— 历史 bug 是 JS 端 camelCase 导致
// serde 反序列化失败,UI 渲染 "启动失败: undefined")。
import { describe, it, expect } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  llmChat,
  llmAbort,
  llmNewConversation,
  llmCompactConversation,
  searchSetConfig,
  searchTestConnection,
} from "../llmClient";

describe("llmClient — invoke shape (snake_case)", () => {
  it("llmChat wraps under args + converts camelCase options to snake_case", async () => {
    invokeMock.mockResolvedValueOnce("user_msg_id_1");
    await llmChat("conv_1", "hello", {
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-v4-flash",
      thinkingEnabled: true,
      apiKey: "sk-test",
      baseUrl: "https://api.deepseek.com/v1",
      scrubLevel: "aggressive",
      chatSessionId: "s_a1b2c3d4",
      debugCapture: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: {
        conversation_id: "conv_1",
        user_text: "hello",
        options: {
          runtime: "codex",
          model: "deepseek-v4-flash",
          reasoning_model: "deepseek-v4-flash",
          thinking_enabled: true,
          scrub_level: "aggressive",
          // Round-138: use_builtin_chat 默认 false(未传时不出现)
          use_builtin_chat: false,
          // 2026-09-22(Phase 1-d 快速决策层):decision_enabled 恒发,
          // 未传 → false(fail closed,缺省 = 旧版完整回合)。
          decision_enabled: false,
        },
        chat_session_id: "s_a1b2c3d4",
        owner_view_id: expect.any(String),
        debug_capture: true,
        // 2026-08-17: coding 模式总闸恒发(未传 → false)。
        coding_mode: false,
        // 2026-09-06(H1): host 自动回合标记恒发(普通用户回合 → false)。
        host_turn: false,
        // 2026-09-29(复审 #3): must_reply 恒发(缺省 → false)。
        must_reply: false,
      },
    });
  });

  it("llmChat 透传稳定 source_event，不由前端生成 sequence", async () => {
    invokeMock.mockResolvedValueOnce("user_msg_id_source");
    await llmChat("conv_source", "hello", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_source",
      debugCapture: false,
      sourceEvent: {
        event_id: "msg_persisted_1",
        observed_at: "2026-11-02T01:02:03.004Z",
      },
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { source_event?: Record<string, unknown> };
    };
    expect(payload.args.source_event).toEqual({
      event_id: "msg_persisted_1",
      observed_at: "2026-11-02T01:02:03.004Z",
    });
    expect(payload.args.source_event).not.toHaveProperty("sequence");
  });

  it("llmChat omits optional fields when undefined", async () => {
    invokeMock.mockResolvedValueOnce("user_msg_id_2");
    await llmChat("conv_2", "hi", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_x",
      debugCapture: false,
    });
    const call = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown> };
    };
    // The wrapper should pass `undefined` through for optional fields, but
    // Rust ChatOptions uses #[serde(default)] so undefined becomes None on
    // the wire. We just assert the keys exist with undefined values.
    expect(call.args.options).toMatchObject({
      model: "m",
      thinking_enabled: false,
    });
    expect(call.args.options).not.toHaveProperty("api_key");
  });

  // 2026-09-28(model picker):builtin_model 只在显式选择时上 wire;
  // 「跟随默认」(空串/未传)必须是 undefined —— JSON 序列化整键省略,
  // Rust serde default → None,请求体不带 model 字段(验收 §4.1-2/3
  // 的 wire 层锁定;Rust 侧 tripwire:chat_args_builtin_model_*)。
  it("llmChat 携带 builtin_model 显式选择;跟随默认时省略", async () => {
    const base = {
      model: "deepseek-v4-flash",
      thinkingEnabled: false,
      apiKey: "",
      chatSessionId: "s_m",
      debugCapture: false,
      useBuiltinChat: true,
    };
    invokeMock.mockResolvedValueOnce("u1");
    await llmChat("conv_m1", "hi", { ...base, builtinModel: "kimi-k2" });
    let opts = (
      invokeMock.mock.calls[0][1] as {
        args: { options: Record<string, unknown> };
      }
    ).args.options;
    expect(opts.use_builtin_chat).toBe(true);
    expect(opts.builtin_model).toBe("kimi-k2");

    invokeMock.mockResolvedValueOnce("u2");
    await llmChat("conv_m2", "hi", { ...base, builtinModel: "" });
    opts = (
      invokeMock.mock.calls[1][1] as {
        args: { options: Record<string, unknown> };
      }
    ).args.options;
    expect(opts.builtin_model).toBeUndefined();
  });

  it("buildChatOptions: 内置模式带 builtinChatModel 快照;BYOK / 跟随默认恒 undefined", async () => {
    const { buildChatOptions } = await import("../llmClient");
    const { useStore } = await import("../store");
    const base = useStore.getState().llm;
    try {
      useStore.getState().setLLMConfig({ provider: "yunhou" });
      useStore.getState().setBuiltinChatModel("kimi-k2");
      expect(buildChatOptions().builtinModel).toBe("kimi-k2");
      // 跟随默认(空串)→ undefined(不上 wire)
      useStore.getState().setBuiltinChatModel("");
      expect(buildChatOptions().builtinModel).toBeUndefined();
      // BYOK:picker 选择不外泄到自备端点
      useStore.getState().setLLMConfig({ provider: "openai-compatible" });
      useStore.getState().setBuiltinChatModel("kimi-k2");
      expect(buildChatOptions().builtinModel).toBeUndefined();
    } finally {
      useStore.getState().setLLMConfig(base);
      useStore.getState().setBuiltinChatModel("");
    }
  });

  // 2026-09-28(review round-1,E1):thinking 发送侧强制闸 —— 选了静态
  // 清单里不接 thinking 的内置模型时,即使存储值是 on,wire 也必须发
  // false(设置页 checkbox 只是视觉禁用,存储值不动)。清单今天为空,
  // 注入临时条目验证机制本身。
  it("buildChatOptions: 选了不支持 thinking 的内置模型时 thinkingEnabled 强制 false", async () => {
    const { buildChatOptions } = await import("../llmClient");
    const { useStore } = await import("../store");
    const { BUILTIN_MODELS_NO_THINKING } = await import("../chatModels");
    const base = useStore.getState().llm;
    const mutable = BUILTIN_MODELS_NO_THINKING as Set<string>;
    mutable.add("test-no-think");
    try {
      useStore.getState().setLLMConfig({ provider: "yunhou", thinking: true });
      useStore.getState().setBuiltinChatModel("test-no-think");
      expect(buildChatOptions().thinkingEnabled).toBe(false);
      // 支持 thinking 的模型与「跟随默认」不受影响
      useStore.getState().setBuiltinChatModel("kimi-k2");
      expect(buildChatOptions().thinkingEnabled).toBe(true);
      useStore.getState().setBuiltinChatModel("");
      expect(buildChatOptions().thinkingEnabled).toBe(true);
      // BYOK 模式不受内置清单影响
      useStore.getState().setLLMConfig({ provider: "openai-compatible" });
      useStore.getState().setBuiltinChatModel("test-no-think");
      expect(buildChatOptions().thinkingEnabled).toBe(true);
    } finally {
      mutable.delete("test-no-think");
      useStore.getState().setLLMConfig(base);
      useStore.getState().setBuiltinChatModel("");
    }
  });

  it("buildChatOptions: 服务端目录 supports_reasoning=false 时关闭 thinkingEnabled", async () => {
    const { buildChatOptions } = await import("../llmClient");
    const { useStore } = await import("../store");
    const { useChatModels } = await import("../chatModels");
    const base = useStore.getState().llm;
    const prevModels = useChatModels.getState().models;
    try {
      useChatModels.setState({
        models: [
          {
            id: "fast-default",
            display_name: "Fast Default",
            provider: "openai",
            default: true,
            supports_reasoning: false,
          },
          {
            id: "deep-model",
            display_name: "Deep Model",
            provider: "deepseek",
            default: false,
            supports_reasoning: true,
          },
        ],
      });
      useStore.getState().setLLMConfig({ provider: "yunhou", thinking: true });
      useStore.getState().setBuiltinChatModel("");
      expect(buildChatOptions().thinkingEnabled).toBe(false);
      useStore.getState().setBuiltinChatModel("deep-model");
      expect(buildChatOptions().thinkingEnabled).toBe(true);
    } finally {
      useChatModels.setState({ models: prevModels });
      useStore.getState().setLLMConfig(base);
      useStore.getState().setBuiltinChatModel("");
    }
  });

  // ─── Phase 3 Task 5:库 provider 路由(provider_id 上 wire,key 不上)───

  it("llmChat 库 provider:payload 含 provider_id,api_key / base_url 一律省略", async () => {
    invokeMock.mockResolvedValueOnce("u_provider");
    await llmChat("conv_provider", "hi", {
      model: "kimi-for-coding",
      thinkingEnabled: false,
      // 前端即使残留值也不得进 wire(库 provider 的凭据在 Rust keychain)。
      apiKey: "sk-must-not-leave",
      baseUrl: "https://must-not-leave.example/v1",
      providerId: "p_00000001",
      chatSessionId: "s_provider",
      debugCapture: false,
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown> };
    };
    expect(payload.args.options.provider_id).toBe("p_00000001");
    expect(payload.args.options.api_key).toBeUndefined();
    expect(payload.args.options.base_url).toBeUndefined();
    // 明文 key / 伪造端点绝不出现在整个 payload 里(结构断言,不靠字符串)。
    expect(JSON.stringify(payload)).not.toContain("sk-must-not-leave");
    expect(JSON.stringify(payload)).not.toContain("must-not-leave.example");
  });

  it("llmChat 缺少模型库路由仍不得发送旧密钥和端点", async () => {
    invokeMock.mockResolvedValueOnce("u_legacy");
    await llmChat("conv_legacy", "hi", {
      model: "deepseek-v4-flash",
      thinkingEnabled: false,
      apiKey: "sk-legacy",
      baseUrl: "https://api.deepseek.com/v1",
      chatSessionId: "s_legacy",
      debugCapture: false,
    });
    const legacy = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown> };
    };
    expect(legacy.args.options).not.toHaveProperty("api_key");
    expect(legacy.args.options).not.toHaveProperty("base_url");
    expect("provider_id" in legacy.args.options).toBe(false);

    invokeMock.mockResolvedValueOnce("u_builtin");
    await llmChat("conv_builtin", "hi", {
      model: "",
      thinkingEnabled: false,
      apiKey: "",
      useBuiltinChat: true,
      chatSessionId: "s_builtin",
      debugCapture: false,
    });
    const builtin = invokeMock.mock.calls[1][1] as {
      args: { options: Record<string, unknown> };
    };
    expect(builtin.args.options.use_builtin_chat).toBe(true);
    expect("provider_id" in builtin.args.options).toBe(false);
  });

  it("buildChatOptions: active profile 是 v2 compound id → providerId = provider 段;裸 id / 内置 → undefined", async () => {
    const { buildChatOptions } = await import("../llmClient");
    const { useStore } = await import("../store");
    const before = useStore.getState();
    const profilesBefore = before.modelProfiles;
    const activeBefore = before.activeModelId;
    try {
      // v2 profile:`<provider_id>:<model_id>`(模型 id 可含 ":",按第一个冒号切)。
      useStore.setState({
        llm: { ...before.llm, provider: "openai-compatible" },
        modelProfiles: [
          {
            id: "p_00000001:kimi:for-coding",
            kind: "byok",
            name: "Kimi",
            baseUrl: "https://api.kimi.com/coding/v1",
            model: "kimi:for-coding",
            reasoningModel: "",
            thinking: false,
            maxContextMessages: 50,
          },
        ],
        activeModelId: "p_00000001:kimi:for-coding",
      });
      expect(buildChatOptions().providerId).toBe("p_00000001");

      // legacy 裸 id(未上推的旧 profile)→ 不上 wire。
      useStore.setState({
        modelProfiles: [
          {
            id: "m_abc12345",
            kind: "byok",
            name: "Legacy",
            baseUrl: "https://api.deepseek.com/v1",
            model: "deepseek-v4-flash",
            reasoningModel: "",
            thinking: false,
            maxContextMessages: 50,
          },
        ],
        activeModelId: "m_abc12345",
      });
      expect(buildChatOptions().providerId).toBeUndefined();

      // 内置模式 → 恒 undefined(即使镜像里留着 byok profile)。
      useStore.setState({ llm: { ...before.llm, provider: "yunhou" } });
      expect(buildChatOptions().providerId).toBeUndefined();
    } finally {
      useStore.setState({
        llm: before.llm,
        modelProfiles: profilesBefore,
        activeModelId: activeBefore,
      });
    }
  });

  it("llmAbort wraps conversation_id under args", async () => {
    await llmAbort("conv_x");
    expect(invokeMock).toHaveBeenCalledWith("llm_abort", {
      args: { conversation_id: "conv_x" },
    });
  });

  it("llmNewConversation does not wrap (singleton exception)", async () => {
    // Per CLAUDE.md "Tauri command call shape" — llm_new_conversation is one
    // of the commands that does NOT use {args} wrapping. Confirm we don't
    // accidentally add it.
    invokeMock.mockResolvedValueOnce("conv_new");
    const id = await llmNewConversation();
    expect(id).toBe("conv_new");
    // invoke receives (cmd, undefined) when no args object is passed
    expect(invokeMock).toHaveBeenCalledWith("llm_new_conversation", undefined);
  });

  it("searchSetConfig sends snake_case args", async () => {
    await searchSetConfig({
      tavily_api_key: "tvly-x",
      tavily_search_enabled: true,
      tavily_extract_enabled: false,
    });
    expect(invokeMock).toHaveBeenCalledWith("search_set_config", {
      args: {
        tavily_api_key: "tvly-x",
        tavily_search_enabled: true,
        tavily_extract_enabled: false,
      },
    });
  });

  it("searchTestConnection sends snake_case args", async () => {
    await searchTestConnection({ tavily_api_key: "tvly-y" });
    expect(invokeMock).toHaveBeenCalledWith("search_test_connection", {
      args: { tavily_api_key: "tvly-y" },
    });
  });

  it("propagates invoke rejections", async () => {
    // runAgent's .catch depends on receiving a rejected Promise here.
    invokeMock.mockRejectedValueOnce(new Error("wire format mismatch"));
    await expect(
      llmChat("c", "x", {
        model: "m",
        thinkingEnabled: false,
        apiKey: "k",
        chatSessionId: "s_x",
        debugCapture: false,
      }),
    ).rejects.toThrow("wire format mismatch");
  });

  it("passes maxContextMessages as max_context_messages on the wire", async () => {
    invokeMock.mockResolvedValueOnce("msg_1");
    await llmChat("c1", "hi", {
      model: "m",
      reasoningModel: "",
      thinkingEnabled: false,
      apiKey: "k",
      baseUrl: "https://example.com/v1",
      scrubLevel: "aggressive",
      chatSessionId: "s1",
      debugCapture: false,
      maxContextMessages: 50,
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown> };
    };
    expect(payload.args.options.max_context_messages).toBe(50);
  });

  it("passes tasks snapshot as args.tasks (ChatArgs 顶层,与 chat_session_id 同级)", async () => {
    invokeMock.mockResolvedValueOnce("msg_2");
    await llmChat("c2", "有哪些待办", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s2",
      debugCapture: false,
      tasks: [
        { title: "买牛奶", completed: false, in_progress: true },
        { title: "写报告", completed: true, in_progress: false },
      ],
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { tasks?: Array<{ title: string; completed: boolean; in_progress?: boolean }> };
    };
    // v36: in_progress 三态上 wire(snake_case),与 Rust TaskItem 对齐。
    expect(payload.args.tasks).toEqual([
      { title: "买牛奶", completed: false, in_progress: true },
      { title: "写报告", completed: true, in_progress: false },
    ]);
  });

  // 2026-10-02 粘贴图片(Task 4):images 是 ChatArgs 顶层独立字段(与
  // tasks / schedules 同级,不进 options —— providerOptionsWire 是
  // provider 身份字段专用);不进 user_text(防 32KiB guard 截断
  // base64)。Rust 侧 ChatArgs.images 逐张复验(≤4 张 / ≤5MB / mime
  // 白名单),tripwire:chat_args_images_field_deserializes_and_defaults_to_empty。
  it("llmChat 携带 options.images → args.images 为 [{ mime, data_base64 }](dataUrl 前缀已剥,snake_case 锁定)", async () => {
    invokeMock.mockResolvedValueOnce("u_img");
    await llmChat("conv_img", "看看这张图", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_img",
      debugCapture: false,
      images: [
        { mime: "image/png", dataUrl: "data:image/png;base64,QUJD" },
        { mime: "image/jpeg", dataUrl: "data:image/jpeg;base64,REVG" },
      ],
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { images?: Array<Record<string, unknown>> };
    };
    // dataUrl 的 `data:<mime>;base64,` 前缀在映射层剥掉;snake_case。
    expect(payload.args.images).toEqual([
      { mime: "image/png", data_base64: "QUJD" },
      { mime: "image/jpeg", data_base64: "REVG" },
    ]);
    // 前缀确实被剥掉(wire 上不得出现 data: URL 形态)。
    expect(JSON.stringify(payload.args.images)).not.toContain("data:image");
  });

  it("llmChat 不传 images → args.images 为 undefined(不上 wire,与 tasks/schedules 同一惯例)", async () => {
    invokeMock.mockResolvedValueOnce("u_noimg");
    await llmChat("conv_noimg", "纯文本", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_noimg",
      debugCapture: false,
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { images?: unknown };
    };
    expect(payload.args.images).toBeUndefined();
  });
});

describe("llmCompactConversation — /compact wire 形状(2026-10-02)", () => {
  it("将选择的 Codex runtime 显式发送到压缩入口", async () => {
      invokeMock.mockResolvedValueOnce({ summary: "", dropped_messages: 0 });
      await llmCompactConversation("codex-c");
      expect(invokeMock).toHaveBeenCalledWith("llm_compact_conversation", {
        args: expect.objectContaining({ conversation_id: "codex-c", runtime: "codex" }),
      });
  });

  it("wraps under args,内层 options 全 snake_case", async () => {
    invokeMock.mockResolvedValueOnce({ summary: "摘要", dropped_messages: 7 });
    const res = await llmCompactConversation("c_9");
    expect(res).toEqual({ summary: "摘要", dropped_messages: 7 });
    const payload = invokeMock.mock.calls[0][1] as {
      args: {
        conversation_id: string;
        options: Record<string, unknown>;
      };
    };
    expect(invokeMock.mock.calls[0][0]).toBe("llm_compact_conversation");
    expect(payload.args.conversation_id).toBe("c_9");
    expect(Object.keys(payload.args).sort()).toEqual(["conversation_id", "options", "runtime"]);
    // options 只含精简三字段(单轮无工具调用,不带 thinking/scrub)。
    expect(Object.keys(payload.args.options).sort()).toEqual(
      ["locale", "model", "use_builtin_chat"].sort(),
    );
    // 不得出现 camelCase 键(Rust 侧无 serde rename,camelCase 会静默丢字段)。
    for (const k of Object.keys(payload.args.options)) {
      expect(k).toBe(k.toLowerCase());
    }
  });

  it("内置模型残留仅供 Codex 压缩入口识别不兼容路由", async () => {
    const { useStore } = await import("../store");
    const { llm, builtinChatModel } = useStore.getState();
    try {
      useStore.getState().setLLMConfig({ provider: "yunhou" });
      useStore.getState().setBuiltinChatModel("kimi-k2");
      invokeMock.mockResolvedValueOnce({ summary: "摘要", dropped_messages: 1 });
      await llmCompactConversation("selected-builtin");
      expect(invokeMock.mock.lastCall?.[1]).toMatchObject({
        args: { conversation_id: "selected-builtin", builtin_model: "kimi-k2" },
      });
    } finally {
      useStore.getState().setLLMConfig(llm);
      useStore.getState().setBuiltinChatModel(builtinChatModel);
    }
  });

  it("库 provider 路由:payload 含 provider_id,api_key / base_url 省略(Phase 3 Task 5)", async () => {
    const { useStore } = await import("../store");
    const before = useStore.getState();
    const profilesBefore = before.modelProfiles;
    const activeBefore = before.activeModelId;
    invokeMock.mockResolvedValueOnce({ summary: "摘要", dropped_messages: 1 });
    try {
      useStore.setState({
        llm: {
          ...before.llm,
          provider: "openai-compatible",
          model: "kimi-for-coding",
          apiKey: "sk-must-not-leave",
          baseUrl: "https://must-not-leave.example/v1",
        },
        modelProfiles: [
          {
            id: "p_00000001:kimi-for-coding",
            kind: "byok",
            name: "Kimi",
            baseUrl: "https://api.kimi.com/coding/v1",
            model: "kimi-for-coding",
            reasoningModel: "",
            thinking: false,
            maxContextMessages: 50,
          },
        ],
        activeModelId: "p_00000001:kimi-for-coding",
      });
      await llmCompactConversation("c_provider");
    } finally {
      useStore.setState({
        llm: before.llm,
        modelProfiles: profilesBefore,
        activeModelId: activeBefore,
      });
    }
    const payload = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown> };
    };
    expect(payload.args.options.provider_id).toBe("p_00000001");
    expect(payload.args.options.api_key).toBeUndefined();
    expect(payload.args.options.base_url).toBeUndefined();
    expect(JSON.stringify(payload)).not.toContain("sk-must-not-leave");
  });

});
